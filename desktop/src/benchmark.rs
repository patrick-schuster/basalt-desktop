use crate::{entry::short_alias, state::*};
use serde_json::{Value as V, json};
use std::{fs, path::PathBuf, time::Instant};

#[derive(Default)]
pub struct Benchmark {
    pub result: V,
    pub saved: V,
    pub started: Option<Instant>,
    pub failure_title: Option<&'static str>,
    pub file: Option<PathBuf>,
    serial: i64,
    pending: bool,
}
impl Benchmark {
    pub(crate) fn reset_run(&mut self) {
        self.serial -= 1;
        self.pending = false;
        self.started = None;
    }
    pub fn load(&mut self, file: PathBuf) -> Result<(), String> {
        self.file = Some(file.clone());
        let raw = match fs::read(file) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        let saved: V = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        let steps = list(&saved["steps"]);
        if steps.len() != 4 || !steps.iter().all(|step| saved["rows"][text(&step["id"])]["tps"].is_number()) {
            return Err("The saved benchmark has incomplete measurements.".into());
        }
        self.saved = saved;
        Ok(())
    }
    fn persist(&mut self) -> std::io::Result<()> {
        self.saved = self.result.clone();
        let Some(path) = &self.file else { return Ok(()) };
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        fs::write(&tmp, self.saved.to_string())?;
        fs::rename(tmp, path)
    }
}
impl State {
    pub fn loaded_pack(&self) -> Option<String> {
        let model = self.model();
        if model.is_empty() {
            return None;
        }
        // A saved edit does not change the file already loaded in this process.
        let file = text(&self.frame["engine"]["model"]);
        if file.ends_with(".basalt") && list(&self.models["local"]).iter().any(|p| p["path"] == file) {
            return Some(file.to_owned());
        }
        if let Some(launched) = self.server["launched_packs"].as_object()
            && let Some(path) = launched.get(&model.to_ascii_lowercase()).and_then(|v| v.as_str())
        {
            return Some(path.to_owned());
        }
        if file.ends_with(".basalt") {
            let mut candidates = list(&self.models["local"]).iter().filter(|p| p["file"] == file);
            if let Some(p) = candidates.next()
                && candidates.next().is_none()
            {
                return p["path"].as_str().map(str::to_owned);
            }
        }
        if let Some(cfg) = self.parsed_config()
            && let Some(entry) = list(&cfg["models"]).iter().find(|m| text(&m["alias"]).eq_ignore_ascii_case(model))
        {
            return self.inventory_path(entry).map(str::to_owned);
        }
        list(&self.models["local"]).iter().find(|p|!text(&p["model"]).is_empty() && short_alias(text(&p["model"])).eq_ignore_ascii_case(model))?["path"].as_str().map(str::to_owned)
    }
    pub fn open_benchmark(&mut self) {
        if self.page != Page::Models || self.bench.pending {
            return;
        }
        if self.bench.saved.is_object() {
            self.bench.result = self.bench.saved.clone();
            self.modal = Some("bench-result".into());
        } else {
            self.prepare_benchmark()
        }
    }
    pub fn prepare_benchmark(&mut self) {
        if self.page != Page::Models || self.bench.pending {
            return;
        }
        self.error.clear();
        self.modal = Some("bench-check".into());
        self.bench.failure_title = None;
        self.bench.result = V::Null;
        self.benchmark_plan(false);
    }
    pub fn run_benchmark(&mut self) {
        if self.modal.as_deref() != Some("bench-confirm") || self.bench.pending {
            return;
        }
        self.modal = Some("bench-check".into());
        self.benchmark_plan(true);
    }
    fn benchmark_plan(&mut self, confirmed: bool) {
        self.bench.serial -= 1;
        let serial = self.bench.serial;
        let mut frame = json!({});
        for key in ["hardware_static", "hardware", "live", "engine", "models", "replicas"] {
            frame[key] = self.frame[key].clone()
        }
        self.request("benchmark:plan", json!([frame]), move |s, r| {
            if s.modal.as_deref() != Some("bench-check") || s.bench.serial != serial {
                return;
            }
            let rig = match r {
                Ok(v) => v,
                Err(e) => {
                    s.bench_fail(e);
                    return;
                }
            };
            if rig["ready"] != true || s.model().is_empty() {
                s.bench.failure_title = Some("No model to measure");
                s.bench_fail("Load a model first; the benchmark runs against it.".into());
                return;
            }
            if rig["busy"] == true {
                s.bench.failure_title = Some("The engine is busy");
                s.bench_fail(
                    "Let the current reply finish, then run the benchmark: it measures the engine alone.".into(),
                );
                return;
            }
            if rig["model"] != s.model() || (confirmed && rig["model"] != s.bench.result["model"]) {
                s.bench_fail("The loaded model changed. Check the model and try again.".into());
                return;
            }
            s.bench.result = rig;
            s.bench.result["rows"] = json!({});
            if confirmed {
                s.stop_plans();
                s.modal = Some("bench-running".into());
                s.benchmark_step(0);
            } else {
                s.modal = Some("bench-confirm".into())
            }
        });
    }
    fn bench_fail(&mut self, message: String) {
        self.bench.started = None;
        self.bench.pending = false;
        self.modal = Some("bench-failed".into());
        self.error = message;
    }
    fn benchmark_step(&mut self, index: usize) {
        let model = text(&self.bench.result["model"]);
        if self.model() != model || model.is_empty() {
            self.bench_fail("The model changed during the benchmark.".into());
            return;
        }
        let id = text(&self.bench.result["steps"][index]["id"]).to_owned();
        if id.is_empty() {
            self.bench_fail("Missing benchmark fixture.".into());
            return;
        }
        self.bench.serial -= 1;
        let serial = self.bench.serial;
        self.bench.started = Some(Instant::now());
        self.bench.pending = true;
        self.request("benchmark:step", json!([id, model, serial]), move |s, r| {
            if s.bench.serial != serial || s.modal.as_deref() != Some("bench-running") {
                return;
            }
            s.bench.pending = false;
            s.bench.started = None;
            match r {
                Ok(row) if row["tps"].is_number() => s.bench.result["rows"][&id] = row,
                Ok(_) => {
                    s.bench_fail("The engine returned no timings.".into());
                    return;
                }
                Err(e) => {
                    s.bench_fail(e);
                    return;
                }
            }
            if index + 1 < list(&s.bench.result["steps"]).len() {
                s.benchmark_step(index + 1);
                return;
            }
            s.bench.result["at"] = json!(chrono::Utc::now().timestamp_millis());
            if let Err(e) = s.bench.persist() {
                s.error = format!("Could not save the benchmark. {e}")
            }
            s.modal = Some("bench-result".into());
        });
    }
    pub fn close_benchmark(&mut self) {
        if !self.modal.as_deref().is_some_and(|m| m.starts_with("bench-")) {
            return;
        }
        if self.bench.pending {
            self.call("manager:abort", json!([self.bench.serial]), |_, _| {});
        }
        self.bench.reset_run();
        self.modal = None;
        self.error.clear();
        self.plan_models();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> State {
        let mut s = State::default();
        s.page = Page::Models;
        s.server = json!({"state":"running"});
        s.frame = json!({"engine":{"model":"tiny"}});
        s.open_benchmark();
        s
    }
    fn rig() -> V {
        json!({"ready":true,"model":"tiny","busy":false,"steps":[{"id":"conv"},{"id":"struct"},{"id":"prose"},{"id":"prefill"}]})
    }
    fn reply(s: &mut State, value: V) {
        let id = s.outbox.last().unwrap()["id"].clone();
        s.receive(json!({"id":id,"reply":{"ok":true,"value":value}}));
    }
    #[test]
    fn loaded_pack_resolves_a_custom_alias() {
        let mut s = fixture();
        s.config = json!({"text":json!({"models":[{"alias":"Tiny","model":"/model.basalt"}]}).to_string()});
        assert_eq!(s.loaded_pack().as_deref(), Some("/model.basalt"));
    }
    #[test]
    fn a_replacement_with_the_same_filename_cannot_take_over_the_running_alias() {
        let mut s = fixture();
        s.server = json!({"state":"running","launched_packs":{"tiny":"/old/model.basalt"}});
        s.frame = json!({"models":[{"id":"tiny","status":{"value":"loaded"}}],"engine":{"model":"model.basalt"}});
        s.models = json!({"local":[{"path":"/new/model.basalt","file":"model.basalt","model":"tiny"}]});
        assert_eq!(s.running_pack().as_deref(), Some("/old/model.basalt"));
        s.frame["engine"]["model"] = json!("/new/model.basalt");
        assert_eq!(s.running_pack().as_deref(), Some("/new/model.basalt"));
    }
    #[test]
    fn a_saved_alias_change_does_not_move_the_running_model() {
        let mut s = fixture();
        s.server = json!({"state":"running","pid":123,"launched_packs":{"tiny":"/a.basalt"}});
        s.config = json!({"text":json!({"models":[{"alias":"tiny","model":"/b.basalt"}]}).to_string()});
        s.models = json!({"local":[{"path":"/b.basalt","model":"tiny"},{"path":"/a.basalt","model":"tiny"}]});
        assert_eq!(s.running_pack().as_deref(), Some("/a.basalt"));
        assert_eq!(s.local_pack("tiny").unwrap()["path"], "/a.basalt");
        s.frame["models"] = json!([{"id":"tiny","status":{"value":"loaded"}}]);
        s.frame["engine"]["model"] = json!("/b.basalt");
        assert_eq!(s.running_pack().as_deref(), Some("/b.basalt"));
    }
    #[test]
    fn cancelled_request_cannot_advance_a_run() {
        let mut s = fixture();
        reply(&mut s, rig());
        s.run_benchmark();
        reply(&mut s, rig());
        let step = s.outbox.last().unwrap().clone();
        assert_eq!(step["channel"], "benchmark:step");
        s.close_benchmark();
        assert_eq!(s.outbox.last().unwrap()["args"][0], step["args"][2]);
        s.receive(json!({"id":step["id"],"reply":{"ok":true,"value":{"tps":42}}}));
        assert_eq!(s.outbox.last().unwrap()["channel"], "manager:abort");
        assert!(s.bench.saved.is_null());
    }
    #[test]
    fn busy_or_changed_models_never_start() {
        for busy in [true, false] {
            let mut s = fixture();
            reply(&mut s, rig());
            s.run_benchmark();
            let mut next = rig();
            next["busy"] = json!(busy);
            if !busy {
                s.frame["engine"]["model"] = json!("changed");
            }
            reply(&mut s, next);
            assert_eq!(s.modal.as_deref(), Some("bench-failed"));
            assert_eq!(s.outbox.len(), 2);
        }
    }
    #[test]
    fn four_sequential_results_are_reopened_without_new_requests() {
        let mut s = fixture();
        reply(&mut s, rig());
        s.run_benchmark();
        reply(&mut s, rig());
        for id in ["conv", "struct", "prose", "prefill"] {
            assert_eq!(s.outbox.last().unwrap()["args"][0], id);
            reply(&mut s, json!({"tps":1,"n":10}));
        }
        s.close_benchmark();
        s.open_benchmark();
        assert_eq!(s.modal.as_deref(), Some("bench-result"));
        assert_eq!(s.outbox.len(), 6);
    }
}
