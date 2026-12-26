// The renderer owns presentation state. Only the service host can resolve a machine endpoint.
pub use crate::navigation::ServerTab;
use crate::{chat::Conversation, onboarding::Setup};
use serde_json::{Value as V, json};
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    rc::Rc,
};

pub fn text(v: &V) -> &str {
    v.as_str().unwrap_or_default()
}
pub fn list(v: &V) -> &[V] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
pub fn number(v: &V) -> f64 {
    v.as_f64().unwrap_or_default()
}
pub fn encode(s: &str) -> String {
    urlencoding::encode(s).into_owned()
}
pub fn bytes(n: f64) -> String {
    if n >= 1e12 {
        format!("{:.2} TB", n / 1e12)
    } else if n >= 1e9 {
        format!("{:.1} GB", n / 1e9)
    } else if n >= 1e6 {
        format!("{:.0} MB", n / 1e6)
    } else {
        format!("{:.0} KB", n / 1e3)
    }
}
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    #[default]
    Machines,
    Address,
    Ssh,
    Pair,
    Paired,
    Install,
    Checking,
    /// The current machine's token is gone from the OS keychain: pair it again or remove it.
    Repair,
    Welcome,
    Choose,
    Progress,
    Ready,
    Chat,
    Models,
    Engine,
    Settings,
}
impl Page {
    pub fn shell(self) -> bool {
        matches!(self, Self::Chat | Self::Engine | Self::Models | Self::Settings)
    }
}
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Panel {
    #[default]
    Closed,
    Files,
    Changes,
    Salty,
}

type Reply = Box<dyn FnOnce(&mut State, Result<V, String>)>;
#[derive(Default)]
pub struct State {
    pub server_tab: ServerTab,
    pub page: Page,
    pub panel: Panel,
    pub parked: Panel,
    pub buddy: crate::buddy::Setup,
    pub side_off: bool,
    pub menu: bool,
    selecting: bool,
    pub machines: V,
    pub machine: V,
    pub gpu_here: bool,
    pub connected: bool,
    pub(crate) stream_failed: bool,
    pub server: V,
    pub frame: V,
    pub history: crate::engine::History,
    pub hardware: V,
    pub engine: V,
    pub config: V,
    /// The config's text and what it says, read again when the text changes (`parsed_config`).
    parsed: RefCell<Option<(String, Option<Rc<V>>)>>,
    pub(crate) config_read_generation: u64,
    pub models: V,
    pub logs: VecDeque<V>,
    pub removal: Option<crate::preferences::Removal>,
    pub uninstall: crate::uninstall::Uninstall,
    pub update: V,
    /// Updates keep running when the user selects another machine.
    pub(crate) manager_updates: HashMap<String, V>,
    pub manual_updates: bool,
    /// The app should end after removal or handing off a verified update.
    pub quit: bool,
    pub editor: crate::model_settings::Editor,
    pub plans: crate::fit::Plans,
    pub transfers: crate::downloads::Transfers,
    pub versions: crate::versions::Versions,
    pub setup: Setup,
    pub bench: crate::benchmark::Benchmark,
    pub composer: crate::composer::Composer,
    pub chat: Conversation,
    /// Every chat the Agent has told this app about, as of the last event seen.
    pub(crate) live: HashMap<String, crate::groups::Live>,
    /// What was typed in chats that are no longer open.
    pub(crate) deferred: HashMap<String, crate::chat::Deferred>,
    /// The chat being read from the Agent.
    pub(crate) opening: Option<crate::chat::Opening>,
    pub(crate) opened: u64,
    pub picks: crate::picker::Picker,
    pub project: crate::tree::Project,
    pub search: crate::search::Search,
    pub salty: Conversation,
    pub greeting: crate::salty::Greeting,
    /// The chats and the projects as the Agent lists them; `set_chats` and `set_folders` change them.
    pub chats: V,
    pub folders: V,
    pub groups: crate::groups::Groups,
    pub error: String,
    pub notice: String,
    pub fields: HashMap<&'static str, String>,
    pub cache: HashMap<String, V>,
    pub modal: Option<String>,
    pub focus: Option<&'static str>,
    pub outbox: Vec<V>,
    next: u64,
    pending: HashMap<u64, Reply>,
    connecting: usize,
    started: bool,
}
impl State {
    pub fn field(&self, key: &str) -> &str {
        self.fields.get(key).map(String::as_str).unwrap_or_default()
    }
    /// The config as JSON; None when it cannot be read. Kept for its text: pages ask on every frame.
    pub(crate) fn parsed_config(&self) -> Option<Rc<V>> {
        let source = text(&self.config["text"]);
        let mut parsed = self.parsed.borrow_mut();
        if let Some((_, cfg)) = parsed.as_ref().filter(|(of, _)| of == source) {
            return cfg.clone();
        }
        let cfg = crate::entry::config(source).ok().map(Rc::new);
        *parsed = Some((source.to_owned(), cfg.clone()));
        cfg
    }
    pub fn data(&self, key: &str) -> &V {
        self.cache.get(key).unwrap_or(&V::Null)
    }
    pub fn name(&self) -> &str {
        text(&self.machine["name"])
    }
    pub fn model(&self) -> &str {
        if self.server["state"] != "running" {
            return "";
        }
        if let Some(m) = list(&self.frame["models"]).iter().find(|m| m["status"]["value"] == "loaded") {
            return text(&m["id"]);
        }
        if matches!(text(&self.frame["live"]["state"]), "starting" | "loading") {
            return "";
        }
        text(&self.frame["engine"]["model"])
    }
    pub fn configured(&self) -> bool {
        text(&self.config["text"]).split("\"model\"").skip(1).any(|s| s.trim_start().starts_with(':'))
    }
    pub fn request(
        &mut self,
        channel: &str,
        args: V,
        reply: impl FnOnce(&mut State, Result<V, String>) + 'static,
    ) -> u64 {
        if self.uninstall.locked() && !channel.starts_with("remove:") {
            return 0;
        }
        self.next += 1;
        self.pending.insert(self.next, Box::new(reply));
        self.outbox.push(json!({"id":self.next,"channel":channel,"args":args}));
        self.next
    }
    pub fn call(&mut self, channel: &str, args: V, ok: impl FnOnce(&mut State, V) + 'static) {
        self.request(channel, args, move |s, r| match r {
            Ok(v) => ok(s, v),
            Err(e) => s.error = e,
        });
    }
    pub fn get(&mut self, route: &str, ok: impl FnOnce(&mut State, V) + 'static) {
        let channel = if route.starts_with("/a/") { "agent:request" } else { "manager:request" };
        self.call(channel, json!(["GET", route]), ok);
    }
    pub fn fetch(&mut self, route: &str) {
        let key = route.to_owned();
        self.get(route, move |s, v| {
            s.cache.insert(key, v);
        });
    }
    pub fn post(&mut self, path: &str, body: V, ok: impl FnOnce(&mut State, V) + 'static) {
        let channel = if path.starts_with("/a/") { "agent:request" } else { "manager:request" };
        self.call(channel, json!(["POST", path, body]), ok);
    }
    pub fn receive(&mut self, packet: V) {
        if let Some(id) = packet["id"].as_u64() {
            if let Some(cb) = self.pending.remove(&id) {
                let r = &packet["reply"];
                let error = (r["ok"] != true).then(|| text(&r["error"]).to_owned());
                cb(self, error.clone().map_or_else(|| Ok(r["value"].clone()), Err));
                if error.is_some_and(|e| e.contains(crate::host::PAIR_AGAIN)) {
                    self.unpaired();
                }
            }
            return;
        }
        let v = &packet["data"];
        if self.uninstall.locked() && packet["event"] != "remove:progress" {
            return;
        }
        match text(&packet["event"]) {
            "stream:status" => {
                self.connected = v["state"] == "open";
                self.stream_failed = !self.connected && !text(&v["error"]).is_empty();
                if self.connected && self.plans.waiting_frame && self.page == Page::Models {
                    self.refresh_models();
                }
                if !self.connected {
                    self.plans.waiting_frame = true;
                    self.invalidate_fit(false);
                    self.clear_engine_models();
                    self.error = text(&v["error"]).into();
                    if self.error.contains(crate::host::PAIR_AGAIN) {
                        self.unpaired();
                    }
                }
            }
            "stream:message" => self.stream(v),
            "agent:event" => self.agent_event(v),
            "manager:update" => self.manager_update(v),
            "update" => self.update = v.clone(),
            "pair:progress" => self.setup.report(v),
            "remove:progress" => self.uninstall_progress(v),
            _ => self.error = "Unknown service message.".into(),
        }
    }
    fn stream(&mut self, v: &V) {
        match text(&v["type"]) {
            "state" => {
                let model = self.model().to_owned();
                let file_changed = self.frame["engine"]["model"] != v["data"]["engine"]["model"];
                self.frame = v["data"].clone();
                if std::mem::take(&mut self.plans.waiting_frame) || file_changed || model != self.model() {
                    self.invalidate_fit(true);
                }
                self.history.record(&self.frame, chrono::Local::now().timestamp());
                self.drive_model();
            }
            "hardware" => self.fit_hardware(v["data"].clone()),
            "server" => {
                let changed = self.server["state"] != v["state"] || self.server["pid"] != v["pid"];
                self.server = v.clone();
                if v["state"] != "running" || changed {
                    if self.modal.as_deref() == Some("engine-model-menu") {
                        self.modal = None;
                    }
                    self.frame = V::Null;
                    self.history = Default::default();
                }
                if changed || (self.plans.waiting_frame && v["state"] != "running") {
                    self.plans.waiting_frame = v["state"] == "running";
                    self.invalidate_fit(!self.plans.waiting_frame);
                }
                self.send_queued();
                self.drive_model();
            }
            "setup" => self.setup_update(v.clone()),
            "config" => {
                self.invalidate_fit(false);
                if self.page == Page::Models { self.refresh_models() } else { self.refresh_config() }
            }
            "log" => {
                for l in list(&v["lines"]) {
                    self.logs.push_back(l.clone());
                    if self.logs.len() > 2000 {
                        self.logs.pop_front();
                    }
                }
            }
            "download" => self.transfer_event(v),
            "job" => self.job_event(v),
            _ => {}
        }
        if v["type"] == "state" {
            self.send_queued()
        }
        if matches!(text(&v["type"]), "state" | "server") {
            self.sync_engine_models();
            self.prefetch_salty();
        }
    }
    pub fn begin(&mut self) {
        self.call("agent:subscribe", json!([]), |_, _| {});
        self.call("pair:gpu", json!([]), |s, v| {
            s.gpu_here = v == true;
            s.call("machines:list", json!([]), |s, v| {
                s.machines = v;
                s.call("machines:current", json!([]), |s, m| {
                    if !m.is_null() {
                        s.connect(m)
                    } else if s.gpu_here && list(&s.machines).is_empty() {
                        s.local()
                    } else {
                        s.discover()
                    }
                });
            });
        });
    }
    pub fn local(&mut self) {
        self.menu = false;
        if !self.can_switch() {
            return;
        }
        self.page = Page::Checking;
        self.error.clear();
        self.cache.insert("pairing-here".into(), json!(true));
        self.request("pair:local", json!([]), |s, r| match r {
            Ok(m) => {
                s.cache.remove("pairing-here");
                s.connect(m)
            }
            Err(e) => s.error = e,
        });
    }
    pub fn select(&mut self, m: V) {
        self.menu = false;
        if self.selecting || self.machine["id"] == m["id"] && self.page.shell() {
            return;
        }
        if !self.can_switch() {
            return;
        }
        self.selecting = true;
        self.request("machines:select", json!([m["id"]]), move |s, r| {
            s.selecting = false;
            match r {
                Ok(_) => s.connect(m),
                Err(e) => s.error = e,
            }
        });
    }
    pub fn forget_machine(&mut self, id: &str) {
        if self.selecting || !self.can_switch() {
            return;
        }
        self.selecting = true;
        self.request("machines:remove", json!([id]), |s, r| {
            if let Err(e) = r {
                s.selecting = false;
                s.error = e;
                s.call("stream:subscribe", json!([]), |_, _| {});
                return;
            }
            s.request("machines:current", json!([]), |s, r| {
                s.selecting = false;
                match r {
                    Ok(m) => s.connect(m),
                    Err(e) => {
                        s.connect(V::Null);
                        s.error = e
                    }
                }
            });
        });
    }
    fn connect(&mut self, m: V) {
        // Late replies from the previous server cannot populate the new view.
        self.bench.reset_run();
        self.pending.clear();
        self.clear_engine_models();
        self.machine = m;
        self.page = Page::Checking;
        self.connected = false;
        self.stream_failed = false;
        self.started = false;
        self.setup = Setup::default();
        let old_salty = std::mem::take(&mut self.salty.id);
        self.discard_salty(&old_salty);
        self.reset_project();
        self.opening = None;
        self.leave();
        self.chat = Conversation { generation: self.chat.generation + 1, ..Default::default() };
        self.set_chats(V::Null);
        self.set_folders(V::Null);
        for key in ["message", "edit-message", "edit-salty", "salty-prefix", "salty-reason"] {
            self.fields.remove(key);
        }
        self.salty = Conversation::default();
        self.greeting = Default::default();
        self.fields.remove("salty");
        self.fields.remove("config");
        self.parked = Panel::Closed;
        self.menu = false;
        self.frame = V::Null;
        self.history = Default::default();
        self.hardware = V::Null;
        self.server = V::Null;
        self.engine = V::Null;
        self.config = V::Null;
        self.models = V::Null;
        self.cache.clear();
        self.server_tab = ServerTab::default();
        self.fields.remove("settings-draft");
        self.fields.remove("log-search");
        self.logs.clear();
        self.transfers = Default::default();
        self.plans = Default::default();
        self.editor = Default::default();
        self.removal = None;
        self.error.clear();
        self.modal = None;
        self.panel = Panel::Closed;
        self.call("machines:list", json!([]), |s, v| s.machines = v);
        if self.machine.is_null() {
            self.discover();
            return;
        }
        if self.machine["needsPairing"] == true {
            self.page = Page::Repair;
            return;
        }
        self.call("stream:subscribe", json!([]), |_, _| {});
        self.load_chats();
        self.fetch("/a/v1/hello");
        self.connecting = 4;
        for key in ["engine", "server", "config", "setup"] {
            self.request("manager:startup", json!([format!("/m/v1/{key}")]), move |s, r| {
                if s.page != Page::Checking {
                    return;
                }
                match r {
                    Ok(v) => match key {
                        "engine" => s.engine = v,
                        "server" => {
                            s.server = v;
                            s.sync_engine_models();
                        }
                        "config" => s.config = v,
                        _ => s.setup.progress = v,
                    },
                    Err(e) => s.error = e,
                }
                s.connecting -= 1;
                if s.connecting == 0 && !s.started {
                    s.started = true;
                    if !s.error.is_empty() {
                        s.page = Page::Checking;
                        return;
                    }
                    let start = s.start_page();
                    if start == Page::Checking { s.inspect_machine() } else { s.go(start) }
                }
            });
        }
    }
    /// The OS keychain is locked, was denied or could not be read (on Linux, a keyring prompt was closed), so the
    /// error is shown with Try again.
    pub fn keyring_locked(&self) -> bool {
        self.error.contains(crate::host::KEYRING_LOCKED) || self.error.contains(crate::host::KEYRING_UNAVAILABLE)
    }
    /// The current machine's token is gone from the OS keychain: show the pairing it needs. A pairing already under
    /// way keeps its page.
    fn unpaired(&mut self) {
        if self.machine.is_null() {
            return;
        }
        self.machine["needsPairing"] = json!(true);
        self.connected = false;
        if self.page == Page::Checking || self.page == Page::Repair || self.page.shell() {
            self.error.clear();
            self.modal = None;
            self.panel = Panel::Closed;
            self.page = Page::Repair;
        } else if self.error.contains(crate::host::PAIR_AGAIN) {
            self.error.clear();
        }
        self.call("machines:list", json!([]), |s, v| s.machines = v);
    }
    /// Pair a machine again the way it was paired: over SSH, with a code from its Manager, or here on this PC.
    pub fn repair(&mut self, m: &V) {
        self.error.clear();
        match text(&m["kind"]) {
            "ssh" => {
                self.fields.insert("target", text(&m["sshTarget"]).to_owned());
                self.fields.insert("options", list(&m["sshArgs"]).iter().map(text).collect::<Vec<_>>().join(" "));
                self.go(Page::Ssh);
            }
            "local" => self.local(),
            _ => self.found(m),
        }
    }
    /// Try again after a locked keychain: allow one more keyring prompt (Linux), then repeat what needed the keychain
    /// on this page (pairing here, over SSH or with a code, or connecting to the paired machine).
    pub fn retry_keyring(&mut self) {
        self.error.clear();
        self.request("keyring:retry", json!([]), |s, r| match r {
            Err(e) => s.error = e,
            Ok(_) => match s.page {
                Page::Install => s.install(),
                Page::Pair => s.pair(),
                Page::Checking if s.data("pairing-here") == true => s.local(),
                Page::Machines if s.gpu_here => s.local(),
                _ if !s.machine.is_null() => s.connect(s.machine.clone()),
                _ => {}
            },
        });
    }
    pub fn start_page(&self) -> Page {
        if text(&self.engine["active"]).is_empty() {
            return Page::Checking;
        }
        if self.configured() {
            return if self.server["state"] == "running" { Page::Chat } else { Page::Engine };
        }
        let p = &self.setup.progress;
        if matches!(text(&p["state"]), "idle" | "") || p["state"] == "done" && p["engine_only"] == true {
            Page::Models
        } else {
            Page::Checking
        }
    }
    pub fn go(&mut self, page: Page) {
        self.cache.remove("pairing-here");
        self.close_benchmark();
        if self.page == Page::Settings {
            self.reset_share_view();
        }
        self.menu = false;
        self.modal = None;
        self.error.clear();
        self.notice.clear();
        if page != Page::Chat && matches!(self.panel, Panel::Files | Panel::Changes) {
            self.parked = self.panel;
            self.panel = Panel::Closed;
        } else if page == Page::Chat && self.panel == Panel::Closed {
            self.panel = std::mem::take(&mut self.parked)
        }
        let previous = self.page;
        if page == Page::Machines {
            if previous.shell() {
                self.setup.return_page = Some(Page::Chat)
            } else if matches!(previous, Page::Welcome | Page::Choose | Page::Progress) {
                self.setup.return_page = Some(previous)
            }
        }
        if previous == Page::Models {
            self.stop_plans();
        }
        self.page = page;
        self.server_tab = ServerTab::for_page(page).first().copied().unwrap_or_default();
        self.prefetch_salty();
        match page {
            Page::Models => self.enter_models(),
            Page::Engine => self.refresh_engine(),
            Page::Settings => self.refresh_settings(),
            Page::Machines => self.discover(),
            Page::Chat => self.load_chats(),
            Page::Address => {
                if previous != Page::Pair {
                    self.fields.remove("address");
                }
                self.focus = Some("address")
            }
            Page::Ssh => self.focus = Some("target"),
            Page::Pair => {
                self.setup.paired = V::Null;
                for key in ["code0", "code1", "code2"] {
                    self.fields.remove(key);
                }
                self.focus = Some("code0")
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sizes_below_a_megabyte_are_kilobytes() {
        assert_eq!(bytes(1000.), "1 KB");
        assert_eq!(bytes(0.), "0 KB");
        assert_eq!(bytes(412_000.), "412 KB");
        assert_eq!(bytes(84e6), "84 MB");
        assert_eq!(bytes(87.3e9), "87.3 GB");
    }
    #[test]
    fn local_pairing_stays_here_after_cancel_and_retries_only_on_request() {
        let mut s = State { gpu_here: true, ..Default::default() };
        s.local();
        let id = s.outbox.pop().unwrap()["id"].clone();
        s.receive(json!({"id":id,"reply":{"ok":false,"error":crate::host::KEYRING_LOCKED}}));
        assert!(s.outbox.is_empty());
        assert_eq!(s.page, Page::Checking);
        assert!(s.keyring_locked());
        s.retry_keyring();
        let retry = s.outbox.pop().unwrap();
        assert_eq!(retry["channel"], "keyring:retry");
        s.receive(json!({"id":retry["id"],"reply":{"ok":true,"value":null}}));
        assert_eq!(s.outbox.last().unwrap()["channel"], "pair:local");
    }
    #[test]
    fn try_again_reopens_the_keyring_prompt_then_repeats_the_connection() {
        let locked = crate::host::KEYRING_LOCKED.to_owned();
        let mut s = State { page: Page::Checking, machine: json!({"id":"m","name":"box"}), ..Default::default() };
        assert!(!s.keyring_locked());
        s.error = locked.clone();
        assert!(s.keyring_locked());
        s.retry_keyring();
        assert!(s.error.is_empty());
        // the prompt is allowed again first, then the connection repeats
        let sent: Vec<V> = std::mem::take(&mut s.outbox);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["channel"], "keyring:retry");
        s.receive(json!({"id":sent[0]["id"],"reply":{"ok":true,"value":null}}));
        let channels: Vec<String> = s.outbox.iter().map(|p| text(&p["channel"]).to_owned()).collect();
        assert!(channels.contains(&"stream:subscribe".to_owned()), "{channels:?}");
        assert_eq!(channels.iter().filter(|c| *c == "manager:startup").count(), 4, "{channels:?}");
        assert_eq!(s.page, Page::Checking);
        // a second Cancel shows the same error and nothing retries by itself
        s.outbox.clear();
        let pending: Vec<u64> = s.pending.keys().copied().collect();
        for id in pending {
            s.receive(json!({"id":id,"reply":{"ok":false,"error":locked}}));
        }
        assert!(s.keyring_locked());
        assert!(s.outbox.iter().all(|p| p["channel"] != "keyring:retry"));
        // pairing this PC repeats from the machines list
        let mut s = State { page: Page::Machines, gpu_here: true, error: locked, ..Default::default() };
        s.retry_keyring();
        let id = s.outbox.pop().unwrap()["id"].clone();
        s.receive(json!({"id":id,"reply":{"ok":true,"value":null}}));
        assert_eq!(s.outbox.last().unwrap()["channel"], "pair:local");
    }
    #[test]
    fn a_gone_token_offers_pairing_again_the_way_the_machine_was_paired() {
        let gone = crate::host::PAIR_AGAIN.to_owned();
        let box_ = json!({"id":"m","name":"box","kind":"ssh","sshTarget":"me@box","sshArgs":["-p","2022"]});
        let mut s = State::default();
        s.connect(box_.clone());
        assert_eq!(s.page, Page::Checking);
        // every request of the connection fails the same way; the screen settles on pairing again, without an error
        let pending: Vec<u64> = s.pending.keys().copied().collect();
        for id in pending {
            s.receive(json!({"id":id,"reply":{"ok":false,"error":gone}}));
            assert_eq!(s.page, Page::Repair);
            assert!(s.error.is_empty(), "{}", s.error);
        }
        assert_eq!(s.machine["needsPairing"], true);
        // the stream's last word keeps it there
        s.receive(json!({"event":"stream:status","data":{"state":"reconnecting","error":gone}}));
        assert_eq!(s.page, Page::Repair);
        assert!(s.error.is_empty());
        // over SSH: the SSH form, filled in
        s.repair(&s.machine.clone());
        assert_eq!(s.page, Page::Ssh);
        assert_eq!((s.field("target"), s.field("options")), ("me@box", "-p 2022"));
        // a late stream error while pairing does not pull the page back
        s.receive(json!({"event":"stream:status","data":{"state":"reconnecting","error":gone}}));
        assert_eq!(s.page, Page::Ssh);
        assert!(s.error.is_empty());
        // with a code: the code screen for that address
        let lan = json!({"id":"l","name":"studio","kind":"lan","host":"10.0.0.2","port":7443,"needsPairing":true});
        s.outbox.clear();
        s.connect(lan.clone());
        assert_eq!(s.page, Page::Repair);
        assert!(s.outbox.iter().all(|p| p["channel"] != "manager:startup" && p["channel"] != "stream:subscribe"));
        s.repair(&lan);
        assert_eq!((s.page, s.setup.host.as_str(), s.setup.port), (Page::Pair, "10.0.0.2", 7443));
        // this PC: pair the local Manager again
        let local = json!({"id":"p","name":"pc","kind":"local","needsPairing":true});
        s.connect(local.clone());
        s.outbox.clear();
        s.repair(&local);
        assert_eq!(s.outbox.last().unwrap()["channel"], "pair:local");
        // Remove: the machine goes, the next one connects
        s.connect(lan);
        s.outbox.clear();
        s.forget_machine("l");
        let remove = s.outbox.pop().unwrap();
        assert_eq!((remove["channel"].as_str(), &remove["args"]), (Some("machines:remove"), &json!(["l"])));
        s.receive(json!({"id":remove["id"],"reply":{"ok":true,"value":null}}));
        let current = s.outbox.pop().unwrap();
        s.receive(json!({"id":current["id"],"reply":{"ok":true,"value":box_}}));
        assert_eq!((s.page, s.machine["id"].as_str()), (Page::Checking, Some("m")));
    }
    #[test]
    fn fit_answers_follow_the_live_alias_across_restarts_and_reconnects() {
        let mut s = State {
            page: Page::Models,
            models: json!({"configured":{},"catalog":{"models":[{"id":"m"}]},"local":[{"model":"m","path":"/a"},{"model":"m","path":"/b"}]}),
            config: json!({"text":json!({"models":[{"alias":"first","model":"/a"},{"alias":"second","model":"/b"}]}).to_string()}),
            ..Default::default()
        };
        s.plans.inventory_ready = true;
        s.plans.config_ready = true;
        let frame = |alias: &str| json!({"type":"state","data":{"models":[{"id":alias,"status":{"value":"loaded"}}]}});
        let request = |s: &State| s.outbox.iter().rev().find(|q| q["args"][1] == "/m/v1/models/fit").unwrap().clone();
        s.stream(&json!({"type":"server","state":"running","pid":1}));
        s.stream(&frame("first"));
        let old = request(&s);
        assert_eq!(old["args"][2]["pack"], "/a");
        s.stream(&frame("second"));
        assert_eq!(request(&s)["args"][2]["pack"], "/b");
        s.receive(json!({"id":old["id"],"reply":{"ok":true,"value":{"memory":{"verdict":"no"}}}}));
        assert!(s.plans.answers.is_empty());
        let current = request(&s);
        s.stream(&frame("second"));
        assert_eq!(request(&s)["id"], current["id"]);
        s.receive(json!({"event":"stream:status","data":{"state":"closed"}}));
        assert!(s.running_pack().is_none());
        s.receive(json!({"event":"stream:status","data":{"state":"open"}}));
        let reply = |s: &mut State, endpoint: &str, value: V| {
            let id = s.outbox.iter().rev().find(|q| q["args"][1] == endpoint).unwrap()["id"].clone();
            s.receive(json!({"id":id,"reply":{"ok":true,"value":value}}));
        };
        let (cfg, models) = (s.config.clone(), s.models.clone());
        reply(&mut s, "/m/v1/config", cfg);
        reply(&mut s, "/m/v1/models", models);
        assert_eq!(request(&s)["id"], current["id"]);
        s.stream(&json!({"type":"server","state":"running","pid":2}));
        s.stream(&frame("first"));
        s.receive(json!({"id":current["id"],"reply":{"ok":true,"value":{"memory":{"verdict":"ram"}}}}));
        assert!(s.plans.answers.is_empty());
        assert_eq!(request(&s)["args"][2]["pack"], "/a");
    }
    #[test]
    fn opening_route_matches_the_machine() {
        let mut s = State::default();
        assert_eq!(s.start_page(), Page::Checking);
        s.engine = json!({"active":"v1"});
        assert_eq!(s.start_page(), Page::Models);
        for state in ["running", "failed", "done"] {
            s.setup.progress = json!({"state":state});
            assert_eq!(s.start_page(), Page::Checking);
        }
        s.setup.progress["engine_only"] = json!(true);
        assert_eq!(s.start_page(), Page::Models);
        s.config = json!({"text":"{ \"models\":[{\"model\" : \"abc\"}]}"});
        assert_eq!(s.start_page(), Page::Engine);
        s.server = json!({"state":"running"});
        assert_eq!(s.start_page(), Page::Chat);
    }
    #[test]
    fn switching_discards_outdated_requests() {
        let mut s = State::default();
        s.get("/m/v1/server", |s, r| s.server = r);
        s.connect(json!({"name":"other"}));
        s.receive(json!({"id":1,"reply":{"ok":true,"value":{"state":"running"}}}));
        assert!(s.server.is_null());
    }
}
