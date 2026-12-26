//! The staged Manager runs this transaction outside the service it replaces. It can finish even if SSH disconnects.
use crate::{api, autostart, server, settings::Paths};
use axum::{extract::State, http::StatusCode, Json};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Seek, SeekFrom},
    path::Path,
    process::Command,
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};

/// A writer excludes API mutations while deciding if the machine can be restarted. If the installer
/// disappears before stopping this process, the reservation expires by itself.
#[derive(Default)]
pub struct Maintenance {
    pub until: tokio::sync::RwLock<Option<Instant>>,
    pub installing: std::sync::atomic::AtomicUsize,
}

/// Why an upgrade did not start: the machine is in use. The process exits with [`BUSY_EXIT`] and the caller retries.
pub const BUSY: &str = "The Manager is in use. It updates when the engine stops.";
pub const BUSY_EXIT: i32 = 75;

/// Holds one unit of [`Maintenance::installing`] until dropped, even if the work panics.
pub struct Installing(Arc<api::App>);
impl Installing {
    pub fn new(app: Arc<api::App>) -> Self {
        app.maintenance.installing.fetch_add(1, Ordering::SeqCst);
        Self(app)
    }
}
impl Drop for Installing {
    fn drop(&mut self) {
        self.0.maintenance.installing.fetch_sub(1, Ordering::SeqCst);
    }
}

pub async fn reserve(State(app): State<Arc<api::App>>) -> Result<Json<Value>, api::ApiError> {
    let busy = || api::ApiError(StatusCode::CONFLICT, BUSY.into());
    let mut slot = app.maintenance.until.try_write().map_err(|_| busy())?;
    let engine = app.sup.status();
    if slot.is_some_and(|t| t > Instant::now())
        || engine.pid.is_some()
        || !matches!(engine.state, server::State::Stopped | server::State::Failed)
        || app.switching.load(Ordering::SeqCst)
        || app.maintenance.installing.load(Ordering::SeqCst) != 0
        || app.setup.get()["state"] == "running"
        || !app.downloads.running().is_empty()
        || app.removal.started()
    {
        return Err(busy());
    }
    *slot = Some(Instant::now() + Duration::from_secs(60));
    Ok(Json(json!({"version": env!("CARGO_PKG_VERSION")})))
}

fn service(start: bool) -> Result<(), String> {
    let action = if start { "start" } else { "stop" };
    let ok = if cfg!(windows) {
        let verb = if start { "Start" } else { "Stop" };
        let script = format!("$ErrorActionPreference='Stop'; {verb}-ScheduledTask -TaskName 'Basalt Manager'");
        Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .status()
            .is_ok_and(|s| s.success())
    } else {
        autostart::systemctl(&[action, "basalt-manager.service"])
    };
    ok.then_some(()).ok_or_else(|| format!("Could not {action} the Manager service."))
}

struct Local {
    http: reqwest::Client,
    url: String,
}

impl Local {
    fn new(paths: &Paths) -> Result<Self, String> {
        let port = crate::load_settings(paths, None)?.port;
        let cert = fs::read(paths.cert()).map_err(|e| e.to_string())?;
        let http = reqwest::Client::builder()
            .tls_certs_only([reqwest::Certificate::from_der(&cert).map_err(|e| e.to_string())?])
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { http, url: format!("https://localhost:{port}/m/v1") })
    }
    async fn call(&self, paths: &Paths, route: &str, post: bool) -> Result<Value, String> {
        let file = paths.owner_token();
        let owner = basalt_common::util::read_private_text(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        let url = format!("{}/{}", self.url, route);
        let request = if post { self.http.post(url) } else { self.http.get(url) };
        let reply =
            request.bearer_auth(owner.trim()).send().await.map_err(|_| "The Manager did not answer.".to_string())?;
        match reply.status() {
            StatusCode::CONFLICT => return Err(BUSY.into()),
            s if !s.is_success() => return Err(format!("The Manager refused the update ({}).", s.as_u16())),
            _ => {}
        }
        reply.json().await.map_err(|_| "The Manager sent an unreadable reply.".to_string())
    }
    /// Start the service and wait until it answers as `expected` with `protocol`, the same certificate and owner token.
    async fn start(&self, paths: &Paths, expected: &str, protocol: &Value) -> Result<(), String> {
        service(true)?;
        let until = Instant::now() + Duration::from_secs(20);
        while Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if let Ok(reply) = self.call(paths, "hello", false).await {
                if reply["product"] == "basalt-manager"
                    && reply["protocol"] == *protocol
                    && reply["version"] == expected
                    && self.call(paths, "server", false).await.is_ok()
                {
                    return Ok(());
                }
            }
        }
        Err(format!("Manager {expected} did not become healthy."))
    }
}

/// Keep the original executable available for rollback even during replacement.
fn replace(from: &Path, to: &Path) -> Result<(), String> {
    copy(&fs::File::open(from).map_err(|e| e.to_string())?, to)
}

/// Write `source` from its start to `to` through a synced temporary file and an atomic rename.
fn copy(mut source: &fs::File, to: &Path) -> Result<(), String> {
    let mut temp = tempfile::NamedTempFile::new_in(to.parent().unwrap()).map_err(|e| e.to_string())?;
    source.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    std::io::copy(&mut source, &mut temp).map_err(|e| e.to_string())?;
    temp.as_file()
        .set_permissions(source.metadata().map_err(|e| e.to_string())?.permissions())
        .map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    temp.persist(to).map_err(|e| e.to_string())?;
    Ok(())
}

async fn replace_stopped(source: &fs::File, target: &Path) -> Result<(), String> {
    // Windows can take a moment to release the running image after Stop-ScheduledTask.
    let until = Instant::now() + Duration::from_secs(8);
    while let Err(reason) = copy(source, target) {
        if !cfg!(windows) || Instant::now() >= until {
            return Err(reason);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(())
}

/// This process's own executable, opened before anything else: the installer may delete the staged file once it
/// started, for example when its SSH session ends.
fn own_executable() -> Result<fs::File, String> {
    let path = if cfg!(target_os = "linux") {
        std::path::PathBuf::from("/proc/self/exe")
    } else {
        std::env::current_exe().map_err(|e| e.to_string())?
    };
    fs::File::open(path).map_err(|e| e.to_string())
}

/// The error of a failed attempt, with the restore's error when the previous version did not come back either.
fn rolled_back(attempt: String, restore: Result<(), String>, from: &str) -> String {
    match restore {
        Ok(()) => format!("{attempt} Restored Manager {from}."),
        Err(e) => format!("{attempt} Restoring Manager {from} failed too: {e}"),
    }
}

pub async fn run(paths: Paths, from: String) -> Result<(), String> {
    let candidate = own_executable()?;
    let version = env!("CARGO_PKG_VERSION");
    let parse = |v: &str| semver::Version::parse(v).map_err(|e| e.to_string());
    if parse(&from)? >= parse(version)? {
        return Err("Refusing to downgrade the Manager.".into());
    }
    let target = match autostart::find(&paths.root) {
        Some(autostart::Autostart::Task) => paths.root.join("basalt-manager.exe"),
        Some(autostart::Autostart::Unit(_)) => paths.root.join("bin/basalt-manager"),
        None => return Err("The Manager is not installed as a Basalt service.".into()),
    };
    let lock = fs::File::create(paths.root.join("upgrade.lock")).map_err(|e| e.to_string())?;
    lock.try_lock().map_err(|_| "Another Manager upgrade is running.".to_string())?;
    let backup = target.with_extension("previous");
    let local = Local::new(&paths)?;
    let hello = local.call(&paths, "hello", false).await?;
    // Only the hello, server and reserve routes are needed from the running Manager, so any older protocol upgrades.
    let protocol = hello["protocol"].clone();
    if hello["version"] != from
        || protocol.as_u64().is_none_or(|p| p > u64::from(api::PROTOCOL))
        || hello["product"] != "basalt-manager"
    {
        return Err("The running Manager has changed.".into());
    }
    replace(&target, &backup)?;
    if local.call(&paths, "upgrade/reserve", true).await?["version"] != from {
        return Err("The running Manager has changed.".into());
    }
    service(false)?;
    let attempt = async {
        replace_stopped(&candidate, &target).await?;
        local.start(&paths, version, &json!(api::PROTOCOL)).await
    }
    .await;
    if let Err(e) = attempt {
        let _ = service(false);
        let restore = async {
            let saved = fs::File::open(&backup).map_err(|e| e.to_string())?;
            replace_stopped(&saved, &target).await?;
            local.start(&paths, &from, &protocol).await
        }
        .await;
        return Err(rolled_back(e, restore, &from));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replacement_keeps_a_runnable_backup() {
        let d = tempfile::tempdir().unwrap();
        let old = d.path().join("installed");
        let saved = d.path().join("previous");
        let new = d.path().join("staged");
        fs::write(&old, b"old").unwrap();
        fs::write(&new, b"new").unwrap();
        replace(&old, &saved).unwrap();
        replace(&new, &old).unwrap();
        assert_eq!(fs::read(&old).unwrap(), b"new");
        replace(&saved, &old).unwrap();
        assert_eq!(fs::read(&old).unwrap(), b"old");
    }

    #[test]
    fn an_open_candidate_survives_deletion() {
        let d = tempfile::tempdir().unwrap();
        let staged = d.path().join("staged");
        let target = d.path().join("installed");
        fs::write(&staged, b"new").unwrap();
        let file = fs::File::open(&staged).unwrap();
        fs::remove_file(&staged).unwrap();
        copy(&file, &target).unwrap();
        // A retry copies from the start again.
        copy(&file, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
    }

    #[test]
    fn a_failed_restore_keeps_the_original_error() {
        let failed = "Manager 0.2.0 did not become healthy.".to_string();
        assert_eq!(rolled_back(failed.clone(), Ok(()), "0.1.0"), format!("{failed} Restored Manager 0.1.0."));
        let both = rolled_back(failed.clone(), Err("Could not start the Manager service.".into()), "0.1.0");
        assert!(both.starts_with(&failed) && both.ends_with("Could not start the Manager service."), "{both}");
    }

    #[tokio::test]
    async fn only_owner_can_reserve_and_reservation_prevents_new_work() {
        let d = tempfile::tempdir().unwrap();
        let (url, owner, device) = api::tests::serve_for_test(d.path()).await;
        let client = basalt_common::fetch::client();
        let post = |path: &str, token: &str| client.post(format!("{url}/m/v1/{path}")).bearer_auth(token).send();
        let route = "upgrade/reserve";
        assert_eq!(post(route, &device).await.unwrap().status(), 401);
        assert_eq!(post(route, &owner).await.unwrap().status(), 200);
        assert_eq!(post(route, &owner).await.unwrap().status(), 409);
        assert_eq!(post("server/start", &device).await.unwrap().status(), 409);
    }
}
