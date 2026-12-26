//! The loop against a scripted model: tool-call parsing, approvals, stop, compaction, cut-off streams.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::Json;
use serde_json::{json, Value};

use crate::agents;
use crate::app::App;
use crate::model::{Endpoint, CUT_OFF};
use crate::paths::Paths;
use crate::runloop::{compact, messages, run, think_fields, Ctx, Decision, Model, Outcome, Think};
use crate::settings::Settings;
use crate::turns::Turns;

pub(crate) type Script = Arc<Mutex<(Vec<String>, Vec<Value>)>>;

/// A model that answers each request with the next scripted body (raw SSE text) and records the requests.
pub(crate) async fn fake_model(replies: Vec<&str>) -> (Endpoint, Script) {
    let script: Script = Arc::new(Mutex::new((replies.into_iter().rev().map(String::from).collect(), vec![])));
    async fn chat(State(s): State<Script>, Json(b): Json<Value>) -> axum::response::Response {
        let mut g = s.lock().unwrap();
        // a title or a summary is asked for without streaming; the summary of a chat that holds FAIL-SUMMARY is an
        // error, one that holds EMPTY-SUMMARY comes back empty
        if b["stream"] != true {
            let asked = b["messages"].to_string();
            let summary = asked.contains("You compress the start of a long conversation")
                || asked.contains("write a summary of this conversation so far");
            let room = b["max_tokens"].as_u64().unwrap_or(0);
            g.1.push(b);
            if summary && asked.contains("FAIL-SUMMARY") {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "out of memory"})))
                    .into_response();
            }
            // a summary that runs past its limit unless it is asked for at most 100 words
            if summary && asked.contains("LONG-SUMMARY") && !asked.contains("at most 100 words") {
                return Json(
                    json!({"choices": [{"message": {"content": "Goal: cut off"}, "finish_reason": "length"}]}),
                )
                .into_response();
            }
            // a model that always thinks spends a small limit on its reasoning and has no answer left
            if asked.contains("ALWAYS-THINKS") {
                let (text, why) = if room < 200 { ("", "length") } else { ("Thought title", "stop") };
                return Json(json!({"choices": [{"message": {"content": text, "reasoning_content": "Let me think about it"}, "finish_reason": why}]}))
                    .into_response();
            }
            let text = match (summary, asked.contains("EMPTY-SUMMARY")) {
                (true, true) => "",
                (true, false) => "Goal: fix the parser. Files: src/parse.rs read.",
                _ => "\"Greeting test.\"",
            };
            return Json(json!({"choices": [{"message": {"content": text}, "finish_reason": "stop"}]})).into_response();
        }
        g.1.push(b);
        let body = g.0.pop().unwrap_or_else(|| "data: [DONE]\n\n".into());
        ([("content-type", "text/event-stream")], body).into_response()
    }
    // the machine's Manager answers on the same endpoint, as the stand-in for Salty's live state
    let app = axum::Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/m/v1/state", get(|| async { Json(manager_fixture()["state"].clone()) }))
        .route("/m/v1/hardware", get(|| async { Json(manager_fixture()["hardware"].clone()) }))
        .route("/m/v1/config", get(|| async { Json(manager_fixture()["config"].clone()) }))
        .route("/m/v1/models", get(|| async { Json(manager_fixture()["models"].clone()) }))
        .route("/m/v1/server", get(|| async { Json(manager_fixture()["server"].clone()) }))
        // a client whose token is "no-engine" reaches a Manager with no engine installed
        .route(
            "/m/v1/engine/docs",
            get(|h: axum::http::HeaderMap| async move {
                if h["authorization"] == "Bearer no-engine" {
                    return (axum::http::StatusCode::NOT_FOUND, Json(json!({"error": "no engine installed"})))
                        .into_response();
                }
                Json(docs_listing()).into_response()
            }),
        )
        .route(
            "/m/v1/engine/docs/{*path}",
            get(|axum::extract::Path(p): axum::extract::Path<String>| async move {
                let page = DOCS.iter().find(|d| d.0 == p).map(|d| d.1).unwrap_or("");
                Json(json!({"path": p, "content": page}))
            }),
        )
        // the engine takes a request body up to its own limit, far above axum's default
        .layer(axum::extract::DefaultBodyLimit::max(basalt_common::attach::ENGINE_BODY_MAX))
        .with_state(script.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (Endpoint { host: "127.0.0.1".into(), port, fingerprint: None, token: "t".into() }, script)
}

/// The installed engine's docs as the Manager serves them: the pages Salty reads in these tests, copied from the
/// engine's docs/ in the lines that matter.
const DOCS: [(&str, &str); 2] = [
    (
        "configuration/index.md",
        "# Configuration\n\n## Vision\n\n| Setting | Where | Type, values | Default | What it does |\n| --- | --- | --- | --- | --- |\n| `vision` | entry | `off`, `dynamic`, `cpu`, GPU number | `off` | Image input. A GPU number runs a sidecar on that card (a slice of its expert cache). `cpu` is slow. Needs a model with a vision projector. |\n| `media-cache` | entry | switch | off | With `vision` `dynamic`: an image seen before is not encoded again. |\n\n## Slots\n\nSlots hold conversations.\n",
    ),
    ("running.md", "# Running\n\n## Vision: `--vision`\n\n`dynamic` runs the encoder inside the engine, on the main GPU, with no VRAM cost at rest.\n"),
];

fn docs_listing() -> Value {
    let pages: Vec<Value> = DOCS.iter().map(|d| json!({"path": d.0, "size": d.1.len()})).collect();
    json!({"tag": "v0.7.3", "stamp": "0123456789abcdef", "pages": pages})
}

/// A box with two cards where the loaded model uses one, two configured models and a pack the config does not name.
fn manager_fixture() -> Value {
    let config = "{\n  \"version\": 2,\n  \"models\": [\n    {\"alias\": \"qwen4\", \"model\": \"/m/Qwen4-35B-A3B.basalt\", \"gpu\": \"0\"},\n    {\"alias\": \"coder\", \"model\": \"/m/Coder-30B.basalt\"}\n  ],\n  \"server\": {\"host\": \"127.0.0.1\", \"port\": 8080}\n}\n";
    json!({
        "state": {
            "engine": {"version": "0.7.3", "model": "qwen4", "max_context": 131072},
            "hardware": {"gpus": [{"index": 0, "mem_total": 34190917632u64, "mem_used": 28991029248u64}]},
            "hardware_static": {"gpus": [{"name": "NVIDIA GeForce RTX 5090"}]},
            "models": [{"id": "qwen4", "status": {"value": "loaded"}}, {"id": "coder", "status": {"value": "unloaded"}}],
        },
        "hardware": {
            "gpus": [
                {"index": 0, "name": "RTX 5090", "vram_mib": 32607, "used_mib": 27648, "util": 41, "power_w": 92.3, "temp_c": 41, "engine_mib": 27000},
                {"index": 1, "name": "RTX 5060 Ti", "vram_mib": 16311, "used_mib": 0, "util": 0, "power_w": null, "temp_c": 33, "engine_mib": null},
            ],
            "cpu": "AMD Ryzen 9 9950X", "cores": 32, "cpu_load": 12.4, "ram_total_mib": 128000, "ram_used_mib": 40960,
            "engine_ram_mib": 12288, "disk": {"path": "/m", "total_mib": 3814697, "free_mib": 1048576}, "problems": [],
        },
        "config": {"path": "/d/basalt_config.json", "text": config, "valid": true},
        "models": {"local": [
            {"file": "Qwen4-35B-A3B.basalt", "path": "/m/Qwen4-35B-A3B.basalt", "size": 21474836480u64},
            {"file": "Coder-30B.basalt", "path": "/m/Coder-30B.basalt", "size": 17179869184u64},
            {"file": "Spare-8B.basalt", "path": "/m/Spare-8B.basalt", "size": 5368709120u64},
        ]},
        "server": {"state": "running", "command": ["/e/bin/basalt", "serve", "--config", "/d/basalt_config.json"]},
    })
}

pub(crate) fn frame(v: Value) -> String {
    format!("data: {v}\n\n")
}

pub(crate) fn text_reply(text: &str) -> String {
    frame(json!({"choices": [{"delta": {"reasoning": "hm "}}]}))
        + &frame(json!({"choices": [{"delta": {"content": text}}]}))
        + &frame(
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 100, "completion_tokens": 7}}),
        )
        + "data: [DONE]\n\n"
}

/// A reply that calls `name` with `args` for each of `calls`, the arguments split into fragments as OpenAI streams them.
pub(crate) fn call_reply(calls: &[(&str, &str, &str)]) -> String {
    let mut out = frame(json!({"choices": [{"delta": {"reasoning_content": "thinking"}}]}));
    for (i, (id, name, args)) in calls.iter().enumerate() {
        let mid = args.len() / 2;
        out += &frame(
            json!({"choices": [{"delta": {"tool_calls": [{"index": i, "id": id, "type": "function", "function": {"name": name, "arguments": ""}}]}}]}),
        );
        out += &frame(
            json!({"choices": [{"delta": {"tool_calls": [{"index": i, "function": {"arguments": &args[..mid]}}]}}]}),
        );
        out += &frame(
            json!({"choices": [{"delta": {"tool_calls": [{"index": i, "function": {"arguments": &args[mid..]}}]}}]}),
        );
    }
    out + &frame(
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 50, "completion_tokens": 3}}),
    ) + "data: [DONE]\n\n"
}

pub(crate) struct Rig {
    pub(crate) app: Arc<App>,
    pub(crate) ctx: Arc<Ctx>,
    pub(crate) turns: Arc<Turns>,
    pub(crate) dir: tempfile::TempDir,
    pub(crate) script: Script,
    _data: tempfile::TempDir,
}

pub(crate) async fn rig(replies: Vec<&str>) -> Rig {
    let (ep, script) = fake_model(replies).await;
    let data = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "old\n").unwrap();
    let app = App::new(Paths::new(data.path().to_path_buf(), None), "box".into(), "tok".into()).unwrap();
    let model = Model { ep, name: "m".into(), think: None, max_context: 1000, tz_min: 0, auto: false };
    let ctx = Ctx::new(app.clone(), model, Settings::default());
    let turns = Turns::new(vec![json!({"role": "user", "content": "go"})], None);
    Rig { app, ctx, turns, dir, script, _data: data }
}

fn work_agent(r: &Rig) -> agents::Agent {
    let f = r.app.work.add(r.dir.path().to_str().unwrap()).unwrap();
    agents::work(&f, "box", r.ctx.model.auto, false, &Settings::default())
}

#[tokio::test]
async fn a_tool_round_then_an_answer() {
    let call = call_reply(&[("c1", "read", r#"{"path":"a.txt"}"#), ("c2", "list", "{}")]);
    let r = rig(vec![&call, &text_reply("done")]).await;
    let agent = work_agent(&r);
    assert_eq!(run(&r.ctx, &r.turns, Some(&agent), true).await, Outcome::Done);
    let t = r.turns.snapshot();
    let roles: Vec<&str> = t.iter().map(|x| x["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["user", "assistant", "tool", "tool", "assistant"]);
    assert_eq!(t[1]["reasoning"], "thinking");
    assert_eq!(t[1]["tool_calls"][0]["function"]["arguments"], r#"{"path":"a.txt"}"#);
    assert_eq!(t[2]["content"], "a.txt lines 1-1 of 1\n1\told");
    assert_eq!(t[2]["note"], "1 line");
    assert!(t[3]["content"].as_str().unwrap().contains("a.txt"));
    assert_eq!(t[4]["content"], "done");
    assert_eq!(t[4]["reasoning"], "hm ");
    assert_eq!(t[4]["usage"], json!({"prompt": 100, "completion": 7}));
    assert!(t[4]["stats"].as_str().unwrap().ends_with("7 tokens"));
    let sent = r.script.lock().unwrap().1.clone();
    assert_eq!(sent[0]["stream_options"]["include_usage"], true);
    assert!(sent[0].get("chat_template_kwargs").is_none(), "no level picked: the template's default");
    assert_eq!(sent[0]["tools"].as_array().unwrap().len(), 7);
    // the second request carries the calls and both results, in order
    let m = sent[1]["messages"].as_array().unwrap();
    assert_eq!(
        m.iter().map(|x| x["role"].as_str().unwrap()).collect::<Vec<_>>(),
        ["system", "user", "assistant", "tool", "tool"]
    );
    assert_eq!((m[3]["tool_call_id"].as_str(), m[4]["tool_call_id"].as_str()), (Some("c1"), Some("c2")));
}

/// The engine sends a tool call in one go, so the time between its pieces says nothing about how fast it was written.
#[tokio::test]
async fn a_reply_that_starts_with_a_tool_call_shows_no_speed() {
    let call = call_reply(&[("c1", "list", "{}")]);
    let only_call = call.split_once("\n\n").unwrap().1;
    let r = rig(vec![&call, only_call, &text_reply("done")]).await;
    let agent = work_agent(&r);
    assert_eq!(run(&r.ctx, &r.turns, Some(&agent), true).await, Outcome::Done);
    let t = r.turns.snapshot();
    let stats: Vec<&str> =
        t.iter().filter(|x| x["role"] == "assistant").map(|x| x["stats"].as_str().unwrap()).collect();
    assert_eq!(stats.iter().map(|s| s.contains("tok/s")).collect::<Vec<_>>(), [true, false, true], "{stats:?}");
    assert!(stats[1].contains("to first token") && stats[1].ends_with("3 tokens"), "{stats:?}");
}

#[tokio::test]
async fn thinking_off_is_asked_for_in_both_fields() {
    let mut r = rig(vec![&text_reply("hi")]).await;
    r.ctx = Ctx::new(r.app.clone(), Model { think: Some(Think::Off), ..r.ctx.model.clone() }, Settings::default());
    run(&r.ctx, &r.turns, None, true).await;
    let b = r.script.lock().unwrap().1[0].clone();
    assert_eq!((&b["enable_thinking"], &b["chat_template_kwargs"]["enable_thinking"]), (&json!(false), &json!(false)));
    assert!(b.get("tools").is_none());
}

#[test]
fn each_thinking_level_sends_its_fields() {
    let body = |t: Option<Think>| {
        let mut b = json!({});
        think_fields(&mut b, t.as_ref());
        b
    };
    let parse = |v: Value| serde_json::from_value::<Think>(v).unwrap();
    assert_eq!(parse(json!("off")), Think::Off);
    assert_eq!(parse(json!({"effort": "minimal"})), Think::Effort("minimal".into()));
    assert_eq!(parse(json!("on")), Think::On);
    assert!(serde_json::from_value::<Think>(json!({"budget": 4096})).is_err(), "no budgets: the engine's tiers only");
    assert_eq!(
        body(Some(Think::Off)),
        json!({"enable_thinking": false, "chat_template_kwargs": {"enable_thinking": false}})
    );
    assert_eq!(body(Some(Think::Effort("minimal".into()))), json!({"reasoning_effort": "minimal"}));
    for effort in ["max", "high", "low", "none"] {
        assert_eq!(body(Some(Think::Effort(effort.into()))), json!({"reasoning_effort":effort}));
    }
    assert_eq!(body(Some(Think::On)), json!({"chat_template_kwargs": {"enable_thinking": true}}));
    assert_eq!(body(None), json!({}), "before a pick, and Salty: the template's default");
}

#[tokio::test]
async fn an_edit_waits_for_the_user_and_is_decided_once() {
    let edit = call_reply(&[("e1", "edit", r#"{"path":"a.txt","old":"old","new":"new"}"#)]);
    let r = rig(vec![&edit, &text_reply("ok")]).await;
    let agent = work_agent(&r);
    let (ctx, turns) = (r.ctx.clone(), r.turns.clone());
    let a2 = agent.clone();
    let task = tokio::spawn(async move { run(&ctx, &turns, Some(&a2), true).await });
    let id = loop {
        if let Some(id) = r.turns.snapshot().iter().find_map(|t| t["pending"]["id"].as_str().map(String::from)) {
            break id;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(std::fs::read_to_string(r.dir.path().join("a.txt")).unwrap(), "old\n");
    assert!(r.ctx.decide(&id, Decision { yes: true, prefix: None, reason: String::new() }));
    assert!(!r.ctx.decide(&id, Decision { yes: true, prefix: None, reason: String::new() }));
    assert_eq!(task.await.unwrap(), Outcome::Done);
    assert_eq!(std::fs::read_to_string(r.dir.path().join("a.txt")).unwrap(), "new\n");
    let t = r.turns.snapshot();
    assert_eq!(t[2]["decided"], "approved");
    assert_eq!(t[2]["pending"]["path"], "a.txt");
    assert_eq!(t[2]["content"], "Edited a.txt (+1 -1).");
    assert_eq!((t[2]["note"].as_str(), t[2]["edit"]["added"].as_u64()), (Some("+1 \u{2212}1"), Some(1)));
    assert!(t[2]["edit"]["diff"].as_str().unwrap().contains("+new"));
}

#[tokio::test]
async fn a_write_is_planned_like_an_edit_and_reads_as_wrote() {
    let write = call_reply(&[("w1", "write", r#"{"path":"b.txt","content":"fresh\n"}"#)]);
    let r = rig(vec![&write, &text_reply("ok")]).await;
    let agent = work_agent(&r);
    let (ctx, turns) = (r.ctx.clone(), r.turns.clone());
    let a2 = agent.clone();
    let task = tokio::spawn(async move { run(&ctx, &turns, Some(&a2), true).await });
    let id = loop {
        if let Some(id) = r.turns.snapshot().iter().find_map(|t| t["pending"]["id"].as_str().map(String::from)) {
            break id;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(!r.dir.path().join("b.txt").exists());
    assert!(r.ctx.decide(&id, Decision { yes: true, prefix: None, reason: String::new() }));
    assert_eq!(task.await.unwrap(), Outcome::Done);
    assert_eq!(std::fs::read_to_string(r.dir.path().join("b.txt")).unwrap(), "fresh\n");
    let t = r.turns.snapshot();
    assert_eq!(t[2]["content"], "Wrote b.txt (+1 -0).");
    assert_eq!(t[2]["edit"]["path"], "b.txt");
}

#[tokio::test]
async fn auto_mode_runs_a_command_and_streams_its_output_into_the_step() {
    let cmd = if cfg!(windows) { "echo 3 passed" } else { "echo 'test result: ok. 3 passed; 0 failed'" };
    let call = call_reply(&[("r1", "run", &json!({"command": cmd}).to_string())]);
    let mut r = rig(vec![&call, &text_reply("ok")]).await;
    r.ctx = Ctx::new(r.app.clone(), Model { auto: true, ..r.ctx.model.clone() }, Settings::default());
    let agent = work_agent(&r);
    assert_eq!(run(&r.ctx, &r.turns, Some(&agent), true).await, Outcome::Done);
    let t = r.turns.snapshot();
    assert!(t[2].get("pending").is_none());
    assert_eq!(t[2]["command"], cmd);
    assert!(t[2]["output"].as_str().unwrap().contains("3 passed"));
    assert_eq!((t[2]["exit"].as_i64(), t[2]["note"].as_str()), (Some(0), Some("3 passed")));
}

#[cfg(unix)]
#[tokio::test]
async fn stopping_ends_a_running_command_and_the_step_shows_it_stopped() {
    let call = call_reply(&[("r1", "run", r#"{"command":"echo started; sleep 1000"}"#)]);
    let mut r = rig(vec![&call, &text_reply("never")]).await;
    r.ctx = Ctx::new(r.app.clone(), Model { auto: true, ..r.ctx.model.clone() }, Settings::default());
    let agent = work_agent(&r);
    let (ctx, turns) = (r.ctx.clone(), r.turns.clone());
    let task = tokio::spawn(async move { run(&ctx, &turns, Some(&agent), true).await });
    while !r.turns.snapshot().iter().any(|t| t["output"].as_str().is_some_and(|o| o.contains("started"))) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let t0 = std::time::Instant::now();
    r.ctx.stop();
    assert_eq!(task.await.unwrap(), Outcome::Stopped);
    assert!(t0.elapsed() < Duration::from_secs(5));
    let t = r.turns.snapshot();
    assert_eq!(t[2]["note"], "stopped");
    assert!(t[2]["output"].as_str().unwrap().contains("started"));
    assert!(t[2]["content"].as_str().unwrap().starts_with("stopped by the user"));
}

#[tokio::test]
async fn stopping_denies_every_held_call_and_marks_the_turn_stopped() {
    let calls = call_reply(&[
        ("e1", "edit", r#"{"path":"a.txt","old":"old","new":"new"}"#),
        ("r1", "run", r#"{"command":"echo hi > ran.txt"}"#),
    ]);
    let r = rig(vec![&calls]).await;
    let agent = work_agent(&r);
    let (ctx, turns) = (r.ctx.clone(), r.turns.clone());
    let task = tokio::spawn(async move { run(&ctx, &turns, Some(&agent), true).await });
    while !r.turns.snapshot().iter().any(|t| t["pending"].is_object()) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    r.ctx.stop();
    assert_eq!(task.await.unwrap(), Outcome::Stopped);
    let t = r.turns.snapshot();
    // the edit was denied, and the command (held after it) never ran; every call id has a result
    assert_eq!(t[2]["content"], "The user denied this edit.");
    assert_eq!(t[3]["tool_call_id"], "r1");
    assert_eq!(t[3]["content"], "The user denied this command.");
    assert_eq!(t.last().unwrap()["stopped"], true);
    assert!(!r.dir.path().join("ran.txt").exists());
    assert_eq!(std::fs::read_to_string(r.dir.path().join("a.txt")).unwrap(), "old\n");
}

#[tokio::test]
async fn a_stream_without_done_is_a_cut_off_reply() {
    let cut = frame(json!({"choices": [{"delta": {"content": "par"}}]}));
    let r = rig(vec![&cut]).await;
    assert_eq!(run(&r.ctx, &r.turns, None, true).await, Outcome::Stopped);
    let t = r.turns.snapshot();
    assert_eq!((t[1]["content"].as_str(), t[1]["error"].as_str()), (Some("par"), Some(CUT_OFF)));
}

/// The engine reports a failure after the stream began as an error frame, and ends the stream as usual after it.
#[tokio::test]
async fn an_error_in_the_middle_of_a_reply_is_shown_and_the_text_before_it_stays() {
    let died = "the engine stopped (exit code -9); the next request restarts it";
    let error = frame(json!({"error": {"type": "server_error", "message": died}})) + "data: [DONE]\n\n";
    let text = frame(json!({"choices": [{"delta": {"content": "Half a sent"}}]}));
    let call = json!([{"index": 0, "id": "w1", "function": {"name": "run", "arguments": "{\"command\":\"echo hi > ran.txt\"}"}}]);
    let call = frame(json!({"choices": [{"delta": {"tool_calls": call}}]}));
    for (before, content, said) in [
        (text, "Half a sent", format!("The reply was cut off: {died}.")),
        (String::new(), "", format!("The engine could not answer: {died}.")),
        (call, "", format!("The engine could not answer: {died}.")),
    ] {
        let r = rig(vec![&(before + &error)]).await;
        let agent = work_agent(&r);
        assert_eq!(run(&r.ctx, &r.turns, Some(&agent), true).await, Outcome::Stopped);
        let t = r.turns.snapshot();
        assert_eq!((t[1]["content"].as_str(), t[1]["error"].as_str()), (Some(content), Some(said.as_str())));
        assert_eq!(t.len(), 2, "no tool runs from a reply that failed");
        assert!(!r.dir.path().join("ran.txt").exists());
    }
}

/// Half an answer of a subagent reaches the main agent with the reason it is only half.
#[tokio::test]
async fn a_subagent_that_was_cut_off_says_so_to_the_agent_that_asked() {
    let ask = call_reply(&[("t1", "task", r#"{"task":"find old"}"#)]);
    let half = frame(json!({"choices": [{"delta": {"content": "Found it in"}}]}))
        + &frame(json!({"error": {"message": "the engine stopped"}}))
        + "data: [DONE]\n\n";
    let r = rig(vec![&ask, &half, &text_reply("final")]).await;
    let agent = work_agent(&r);
    assert_eq!(run(&r.ctx, &r.turns, Some(&agent), true).await, Outcome::Done);
    let result = r.turns.snapshot().into_iter().find(|t| t["role"] == "tool").unwrap()["content"].clone();
    assert_eq!(result, "Found it in\n\n[The subagent did not finish. The reply was cut off: the engine stopped.]");
}

#[tokio::test]
async fn the_budget_ends_with_a_last_round_without_tools() {
    let again = call_reply(&[("x", "list", "{}")]);
    let r = rig(vec![&again, &again, &again]).await;
    let mut agent = work_agent(&r);
    agent.max_rounds = 1;
    assert_eq!(run(&r.ctx, &r.turns, Some(&agent), true).await, Outcome::Capped);
    let sent = r.script.lock().unwrap().1.clone();
    assert_eq!(sent.len(), 2);
    assert!(sent[1].get("tools").is_none());
    assert_eq!(sent[1]["messages"].as_array().unwrap().last().unwrap()["content"], agent.last_round);
    assert!(r.turns.snapshot().last().unwrap()["error"].as_str().unwrap().contains("kept calling tools"));
}

#[tokio::test]
async fn a_subagent_runs_on_its_own_turns_and_answers_the_task() {
    let ask = call_reply(&[("t1", "task", r#"{"task":"find old"}"#)]);
    let help = call_reply(&[("h1", "search", r#"{"query":"old"}"#)]);
    let r = rig(vec![&ask, &help, &text_reply("found in a.txt"), &text_reply("final")]).await;
    let agent = work_agent(&r);
    assert_eq!(run(&r.ctx, &r.turns, Some(&agent), true).await, Outcome::Done);
    let t = r.turns.snapshot();
    assert_eq!(t[2]["content"], "found in a.txt");
    assert_eq!(t[2]["note"], "1 step");
    assert_eq!(t.len(), 4);
    let sent = r.script.lock().unwrap().1.clone();
    // the subagent sees read-only tools and its own prompt
    assert_eq!(sent[1]["tools"].as_array().unwrap().len(), 3);
    assert!(sent[1]["messages"][0]["content"]
        .as_str()
        .unwrap()
        .starts_with("You are a subagent of a coding assistant"));
}

#[test]
fn a_call_without_all_its_results_goes_as_plain_text() {
    let agent = agents::salty();
    let call = |id: &str| json!({"id": id, "type": "function", "function": {"name": "live_state", "arguments": "{}"}});
    let turns = vec![
        json!({"role": "user", "content": "q"}),
        json!({"role": "assistant", "content": "", "tool_calls": [call("a"), call("b")]}),
        json!({"role": "tool", "tool_call_id": "a", "content": "ra"}),
        json!({"role": "user", "content": "again"}),
    ];
    let m = messages(&turns, Some(&agent));
    assert_eq!(m.iter().map(|x| x["role"].as_str().unwrap()).collect::<Vec<_>>(), ["system", "user", "user"]);
    let both = [&turns[..3], &[json!({"role": "tool", "tool_call_id": "b", "content": "rb"})]].concat();
    assert_eq!(messages(&both, Some(&agent)).len(), 5);
    // plain chat sends no tool turns at all
    assert_eq!(messages(&both, None).len(), 1);
}

#[tokio::test]
async fn compaction_shortens_old_results_once_the_context_fills() {
    let long = "x".repeat(2000);
    let turns = Turns::new(
        vec![
            json!({"role": "user", "content": "q1"}),
            json!({"role": "assistant", "content": "", "usage": {"prompt": 900, "completion": 10}}),
            json!({"role": "tool", "tool_call_id": "a", "content": long}),
            json!({"role": "user", "content": "q2"}),
            json!({"role": "tool", "tool_call_id": "b", "content": long}),
        ],
        None,
    );
    assert_eq!(compact(&turns, 10_000), 0);
    assert_eq!(compact(&turns, 1000), 1);
    let t = turns.snapshot();
    assert_eq!(t[2]["compacted"], true);
    assert!(t[2]["content"].as_str().unwrap().ends_with("call the tool again for the rest]"));
    assert_eq!(t[4]["content"].as_str().unwrap().len(), 2000);
    assert_eq!(compact(&turns, 1000), 0);
}

#[test]
fn a_question_goes_with_its_files_as_fenced_text_and_image_parts() {
    let t = json!({"role": "user", "content": "look", "files": [{"name": "a.py", "size": 4, "text": "x=1"}]});
    assert_eq!(crate::runloop::user_content(&t), json!("look\n\na.py:\n```\nx=1\n```"));
    let t = json!({"role": "user", "content": "look", "files": [{"name": "a.py", "text": "x=1"}, {"name": "s.png", "image": "data:image/png;base64,AAA"}]});
    assert_eq!(
        crate::runloop::user_content(&t),
        json!([{"type": "text", "text": "look\n\na.py:\n```\nx=1\n```"}, {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}}])
    );
}

#[test]
fn results_read_as_the_model_and_the_row_expect() {
    use crate::tools::describe;
    assert_eq!(
        describe("search", &json!({"hits": [{"path": "a.ts", "line": 3, "text": "legend"}]})),
        ("a.ts:3: legend".into(), "1 match".into())
    );
    assert_eq!(describe("run", &json!({"exit": 0, "seconds": 4.21, "output": "ok"})).1, "exit 0");
    assert!(describe("run", &json!({"exit": null, "stopped": true, "seconds": 3, "output": ""}))
        .0
        .starts_with("stopped by the user"));
    assert!(describe("run", &json!({"exit": null, "timed_out": true, "seconds": 300, "output": ""}))
        .0
        .starts_with("stopped at the time limit"));
    assert_eq!(
        describe("read", &json!({"path": "a.ts", "from": 2, "lines": 2, "total": 9, "text": "2\tb\n3\tc"})).0,
        "a.ts lines 2-3 of 9\n2\tb\n3\tc"
    );
    assert_eq!(describe("list", &json!({"entries": []})).0, "Empty.");
}

#[test]
fn salty_is_told_the_config_tool_and_the_budget() {
    let p = agents::salty().with_config(&["/m/a.basalt".into()]).prompt;
    assert!(p.contains("only with suggest_config") && p.contains("never as a JSON code block"), "{p}");
    assert!(p.contains("A setting for every model goes in the engine block, unless the user wants it on one model"));
    assert!(p.contains("at most 6 rounds"));
    assert_eq!(agents::salty().max_rounds, 6);
}

/// The target is a closed enum: the configured packs, then engine and server, and nothing else the grammar could let
/// through; with no model in the config only the two blocks remain.
#[test]
fn the_config_tool_targets_only_the_configured_packs_and_the_two_blocks() {
    let files = vec!["/m/a.basalt".to_string(), "/m/b.basalt".to_string()];
    let a = agents::salty().with_config(&files);
    let t = a.tools.iter().find(|t| t["function"]["name"] == agents::CONFIG_TOOL).unwrap();
    let p = &t["function"]["parameters"];
    assert_eq!(
        p["properties"]["target"],
        json!({"type": "string", "enum": ["/m/a.basalt", "/m/b.basalt", "engine", "server", "models"], "description": p["properties"]["target"]["description"]})
    );
    let mut keys: Vec<&String> = p["properties"].as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["action", "alias", "changes", "pack", "target"]);
    assert!(p.get("additionalProperties").is_none(), "declared properties keep the call closed");
    assert_eq!(p["required"], json!(["target"]));
    assert_eq!(p["properties"]["changes"]["type"], "object");
    let d = t["function"]["description"].as_str().unwrap();
    assert!(d.contains("engine block (settings for every model") && d.contains("below your answer"), "{d}");
    let none = agents::salty().with_config(&[]);
    let t = none.tools.iter().find(|t| t["function"]["name"] == agents::CONFIG_TOOL).unwrap();
    assert_eq!(t["function"]["parameters"]["properties"]["target"]["enum"], json!(["engine", "server", "models"]));
    assert!(none.prompt.contains("The config names no model yet: add one from a pack on disk"), "{}", none.prompt);
    assert!(!none.prompt.contains("from Models"), "{}", none.prompt);
    assert!(a.prompt.contains("set by the user by hand in the Config editor"), "{}", a.prompt);
}

/// Each target from the live config in one round: a rename of an entry, a key removed from an entry, idle-sleep for
/// every model in an engine block the config does not have yet, an engine key an entry sets itself, and a change to
/// the existing server block. Each call answers the block it would write; nothing is saved.
#[tokio::test]
async fn suggest_config_answers_each_target_block_and_writes_nothing() {
    let rename = r#"{"target": "/m/Qwen4-35B-A3B.basalt", "alias": "Qwen4-35B-A3B", "changes": {"max-context": 1048576, "kv": "int8"}}"#;
    let r = rig(vec![
        &call_reply(&[
            ("s1", "suggest_config", rename),
            ("s2", "suggest_config", r#"{"target": "/m/Qwen4-35B-A3B.basalt", "changes": {"gpu": null}}"#),
            ("s3", "suggest_config", r#"{"target": "engine", "changes": {"idle-sleep": 300}}"#),
            ("s4", "suggest_config", r#"{"target": "engine", "changes": {"gpu": "1"}}"#),
            ("s5", "suggest_config", r#"{"target": "server", "changes": {"port": 8090}}"#),
            ("s6", "suggest_config", r#"{"target": "/m/Other.basalt", "alias": "x"}"#),
            ("s7", "suggest_config", r#"{"target": "engine", "alias": "x", "changes": {"kv": "int8"}}"#),
        ]),
        &text_reply("Here is the change."),
    ])
    .await;
    assert_eq!(run(&r.ctx, &r.turns, Some(&agents::salty()), true).await, Outcome::Done);
    let sent = r.script.lock().unwrap().1.clone();
    let tool = sent[0]["tools"].as_array().unwrap().iter().find(|t| t["function"]["name"] == "suggest_config").unwrap();
    assert_eq!(
        tool["function"]["parameters"]["properties"]["target"]["enum"],
        json!(["/m/Qwen4-35B-A3B.basalt", "/m/Coder-30B.basalt", "engine", "server", "models"])
    );
    assert!(sent[0]["messages"][0]["content"].as_str().unwrap().contains("only with suggest_config"));
    let t = r.turns.snapshot();
    let out = |i: usize| t[i]["content"].as_str().unwrap().to_string();
    let card = "Shown to the user as a config card below your answer (refer to it as the card below)";
    assert_eq!(
        t[2]["block"],
        json!({"alias": "Qwen4-35B-A3B", "model": "/m/Qwen4-35B-A3B.basalt", "gpu": "0", "max-context": 1048576, "kv": "int8"})
    );
    assert!(
        out(2).starts_with(card) && out(2).contains("The entry for Qwen4-35B-A3B.basalt would read:"),
        "{}",
        out(2)
    );
    assert_eq!(t[3]["block"], json!({"alias": "qwen4", "model": "/m/Qwen4-35B-A3B.basalt"}));
    assert_eq!(t[4]["block"], json!({"idle-sleep": 300}));
    assert!(out(4).starts_with(card) && out(4).contains("The engine block would read:\n{\n  \"idle-sleep\": 300\n}"));
    assert!(!out(4).contains("keep theirs"), "{}", out(4));
    assert_eq!(t[5]["block"], json!({"gpu": "1"}));
    assert!(out(5).contains("so they keep theirs: qwen4."), "{}", out(5));
    assert_eq!(t[6]["block"], json!({"host": "127.0.0.1", "port": 8090}));
    assert!(out(6).contains("The server block would read:"), "{}", out(6));
    assert!(t[7]["block"].is_null() && t[8]["block"].is_null());
    assert_eq!(out(7), "Error: suggest_config failed: The config has no model with the file “/m/Other.basalt”.");
    assert_eq!(
        out(8),
        "Error: suggest_config failed: Only a model entry has an alias; the engine block takes changes only."
    );
}

/// The whole path the app uses: create a chat, ask, read the events and the saved chat, the title, and a refusal.
#[tokio::test]
async fn the_api_runs_a_chat_end_to_end() {
    let (ep, _script) = fake_model(vec![&text_reply("Hello there.")]).await;
    let data = tempfile::tempdir().unwrap();
    let app = App::new(Paths::new(data.path().to_path_buf(), None), "box".into(), "tok".into()).unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(std::future::IntoFuture::into_future(axum::serve(l, crate::api::router(app.clone()))));
    let c = reqwest::Client::new();
    let call = |m: reqwest::Method, p: &str| c.request(m, format!("{base}{p}")).bearer_auth("tok");
    assert_eq!(c.get(format!("{base}/a/v1/hello")).send().await.unwrap().status(), 401);
    // the agent says where it starts shortening old tool results, for the composer's context ring
    let hello: Value = call(reqwest::Method::GET, "/a/v1/hello").send().await.unwrap().json().await.unwrap();
    assert_eq!(hello["compact_at"], json!(crate::runloop::COMPACT_AT));

    let made: Value =
        call(reqwest::Method::POST, "/a/v1/chats").json(&json!({})).send().await.unwrap().json().await.unwrap();
    let id = made["id"].as_str().unwrap().to_string();
    let mut events = app.events.subscribe();
    let body = json!({"text": "say hello to me", "agent": "none", "think": {"effort": "high"}, "model": "m", "endpoint": {"host": ep.host, "port": ep.port, "token": "t"}});
    let r = call(reqwest::Method::POST, &format!("/a/v1/chats/{id}/send")).json(&body).send().await.unwrap();
    assert!(r.status().is_success(), "{:?}", r.text().await);
    // a second question while it runs is refused
    let again = call(reqwest::Method::POST, &format!("/a/v1/chats/{id}/send")).json(&body).send().await.unwrap();
    assert!(matches!(again.status().as_u16(), 409 | 200));
    let mut titled = None;
    let mut ended = false;
    while titled.is_none() {
        let ev = tokio::time::timeout(Duration::from_secs(10), events.recv()).await.expect("events").unwrap();
        match ev["type"].as_str().unwrap() {
            "status" if ev["streaming"] == false => ended = true,
            "title" => titled = ev["title"].as_str().map(String::from),
            _ => {}
        }
    }
    assert!(ended);
    assert_eq!(titled.unwrap(), "Greeting test");
    // a quick machine may have finished the first reply before the second question came, which then ran as well
    let mut got: Value = Value::Null;
    for _ in 0..100 {
        got = call(reqwest::Method::GET, &format!("/a/v1/chats/{id}")).send().await.unwrap().json().await.unwrap();
        if got["streaming"] == false {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        (got["named"].as_bool(), got["title"].as_str(), got["streaming"].as_bool()),
        (Some(true), Some("Greeting test"), Some(false))
    );
    assert_eq!(got["turns"][1]["content"], "Hello there.");
    // the chat is on disk, and the list and the search find it
    let list: Value = call(reqwest::Method::GET, "/a/v1/chats").send().await.unwrap().json().await.unwrap();
    assert_eq!(list["chats"][0]["id"], id.as_str());
    let hits: Value = call(reqwest::Method::GET, "/a/v1/chats?q=hello").send().await.unwrap().json().await.unwrap();
    assert_eq!(hits["chats"].as_array().unwrap().len(), 1);
    assert!(call(reqwest::Method::DELETE, &format!("/a/v1/chats/{id}")).send().await.unwrap().status().is_success());
    assert_eq!(app.chats.list().len(), 0);
}

/// Every question sends the earlier pictures again, so a chat's pictures are counted against the engine's body limit.
#[test]
fn the_pictures_of_a_chat_are_counted_once_each_as_sent() {
    let turns = [
        json!({"role": "user", "files": [{"image": "data:AAAA"}, {"text": "not a picture"}]}),
        json!({"role": "tool", "image": "data:BB"}),
        json!({"role": "tool", "image": "data:CCCCCCCC", "compacted": true}),
    ];
    assert_eq!(crate::api::pictures(&turns), 9 + 7);
}

/// A picture the app lets a person attach (up to 10 MB) goes through the real router; the token is checked before any
/// body is read, and a body past what a question may hold is refused in a plain sentence, leaving the chat as it was.
#[tokio::test]
async fn a_question_with_big_pictures_is_accepted_and_one_with_too_much_is_refused_plainly() {
    use basalt_common::attach::{IMAGE_MAX, QUESTION_MAX};
    use base64::Engine;
    basalt_common::fetch::install_tls_provider();
    let (ep, script) = fake_model(vec![&text_reply("Nice picture."), &text_reply("Many pictures.")]).await;
    let data = tempfile::tempdir().unwrap();
    let app = App::new(Paths::new(data.path().to_path_buf(), None), "box".into(), "tok".into()).unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(std::future::IntoFuture::into_future(axum::serve(l, crate::api::router(app.clone()))));
    let c = reqwest::Client::new();
    let call = |m: reqwest::Method, p: &str| c.request(m, format!("{base}{p}")).bearer_auth("tok");
    let image = |bytes: u64| {
        let raw = base64::engine::general_purpose::STANDARD.encode(vec![7u8; bytes as usize]);
        json!({"name": "big.png", "size": bytes, "image": format!("data:image/png;base64,{raw}")})
    };
    let endpoint = json!({"host": ep.host, "port": ep.port, "token": "t"});
    let made: Value =
        call(reqwest::Method::POST, "/a/v1/chats").json(&json!({})).send().await.unwrap().json().await.unwrap();
    let id = made["id"].as_str().unwrap().to_string();
    let send = format!("/a/v1/chats/{id}/send");
    let chat = || async {
        for _ in 0..200 {
            let v: Value =
                call(reqwest::Method::GET, &format!("/a/v1/chats/{id}")).send().await.unwrap().json().await.unwrap();
            if v["streaming"] == false {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the reply did not end")
    };

    // the token is checked before the body is read: the refusal comes while none of it has been sent
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(base.trim_start_matches("http://")).await.unwrap();
        let head = format!(
            "POST {send} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            70 << 20
        );
        s.write_all(head.as_bytes()).await.unwrap();
        let mut status = [0; 12];
        tokio::time::timeout(Duration::from_secs(10), s.read_exact(&mut status)).await.unwrap().unwrap();
        assert_eq!(&status, b"HTTP/1.1 401");
    }

    // a 6 MB picture, over axum's 2 MiB default and under the app's 10 MB, is taken and reaches the engine whole
    let one = image(6 << 20);
    let body = json!({"text": "look", "files": [one], "agent": "none", "model": "m", "endpoint": endpoint});
    let r = call(reqwest::Method::POST, &send).json(&body).send().await.unwrap();
    assert!(r.status().is_success(), "{} {:?}", r.status(), r.text().await);
    chat().await;
    let sent = script.lock().unwrap().1.iter().find(|b| b["stream"] == true).cloned().expect("the engine was asked");
    assert_eq!(sent["messages"][0]["content"][1]["image_url"]["url"], body["files"][0]["image"]);

    // as many full size pictures as one question may hold go through too
    let files: Vec<Value> = (0..QUESTION_MAX / IMAGE_MAX).map(|_| image(IMAGE_MAX)).collect();
    let body = json!({"text": "all", "files": files, "agent": "none", "model": "m", "endpoint": endpoint});
    let r = call(reqwest::Method::POST, &send).json(&body).send().await.unwrap();
    assert!(r.status().is_success(), "{} {:?}", r.status(), r.text().await);
    let before = chat().await;

    // far more is refused in a sentence, not as the raw HTTP text, and the chat keeps what it had
    let files: Vec<Value> = (0..2 * QUESTION_MAX / IMAGE_MAX).map(|_| image(IMAGE_MAX)).collect();
    let body = json!({"text": "too much", "files": files, "agent": "none", "model": "m", "endpoint": endpoint});
    let r = call(reqwest::Method::POST, &send).json(&body).send().await.unwrap();
    assert_eq!(r.status(), 413);
    assert_eq!(r.json::<Value>().await.unwrap()["error"], basalt_common::attach::too_much());
    assert_eq!(chat().await["turns"], before["turns"]);

    // the other routes keep the default, and refuse in the same words
    let r =
        call(reqwest::Method::PATCH, "/a/v1/settings").json(&json!({"x": "y".repeat(3 << 20)})).send().await.unwrap();
    assert_eq!(r.status(), 413);
    assert_eq!(r.json::<Value>().await.unwrap()["error"], basalt_common::attach::too_much());
}

/// A chat's pictures are sent again with every question: past what the engine takes they are refused before the
/// question is saved, so the chat stays as it was.
#[tokio::test]
async fn a_chat_whose_pictures_would_pass_the_engines_limit_refuses_the_question_and_stays_as_it_was() {
    basalt_common::fetch::install_tls_provider();
    let (ep, _script) = fake_model(vec![&text_reply("Seen.")]).await;
    let data = tempfile::tempdir().unwrap();
    let app = App::new(Paths::new(data.path().to_path_buf(), None), "box".into(), "tok".into()).unwrap();
    app.pictures_max.store(5000, std::sync::atomic::Ordering::Relaxed);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(std::future::IntoFuture::into_future(axum::serve(l, crate::api::router(app.clone()))));
    let c = reqwest::Client::new();
    let call = |m: reqwest::Method, p: &str| c.request(m, format!("{base}{p}")).bearer_auth("tok");
    let made: Value =
        call(reqwest::Method::POST, "/a/v1/chats").json(&json!({})).send().await.unwrap().json().await.unwrap();
    let id = made["id"].as_str().unwrap().to_string();
    let send = format!("/a/v1/chats/{id}/send");
    let picture = json!({"name": "a.png", "size": 10, "image": format!("data:image/png;base64,{}", "A".repeat(3000))});
    let endpoint = json!({"host": ep.host, "port": ep.port, "token": "t"});
    let ask =
        |text: &str| json!({"text": text, "files": [picture], "agent": "none", "model": "m", "endpoint": endpoint});
    let r = call(reqwest::Method::POST, &send).json(&ask("first")).send().await.unwrap();
    assert!(r.status().is_success(), "{:?}", r.text().await);
    let chat = || async {
        for _ in 0..200 {
            let v: Value =
                call(reqwest::Method::GET, &format!("/a/v1/chats/{id}")).send().await.unwrap().json().await.unwrap();
            if v["streaming"] == false {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the reply did not end")
    };
    let before = chat().await;
    let r = call(reqwest::Method::POST, &send).json(&ask("second")).send().await.unwrap();
    assert_eq!(r.status(), 413);
    let said = r.json::<Value>().await.unwrap()["error"].as_str().unwrap().to_string();
    assert_eq!(said, "This chat holds too many pictures to send together. Start a new chat for this question.");
    assert_eq!(chat().await["turns"], before["turns"]);
    // editing the first question drops its picture, so the new one fits
    let mut edit = ask("edited");
    edit["from"] = json!(0);
    let r = call(reqwest::Method::POST, &send).json(&edit).send().await.unwrap();
    assert!(r.status().is_success(), "{:?}", r.text().await);
}

/// What the app attaches, picked from a file or pasted: told by its bytes, converted when the engine cannot read it,
/// refused in one sentence when it cannot be, and left alone when it is a kind the engine reads.
#[tokio::test]
async fn attached_images_are_converted_by_their_bytes_and_the_unreadable_are_refused() {
    use base64::Engine;
    use image::{DynamicImage, ImageFormat, RgbImage, RgbaImage};
    let data = tempfile::tempdir().unwrap();
    let app = App::new(Paths::new(data.path().to_path_buf(), None), "box".into(), "tok".into()).unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(std::future::IntoFuture::into_future(axum::serve(l, crate::api::router(app.clone()))));
    basalt_common::fetch::install_tls_provider();
    let c = reqwest::Client::new();
    let encode = |img: DynamicImage, f: ImageFormat| {
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, f).unwrap();
        out.into_inner()
    };
    let webp =
        encode(DynamicImage::ImageRgba8(RgbaImage::from_pixel(90, 60, image::Rgba([5, 6, 7, 255]))), ImageFormat::WebP);
    let jpeg = encode(DynamicImage::ImageRgb8(RgbImage::new(20, 20)), ImageFormat::Jpeg);
    let png = encode(DynamicImage::ImageRgba8(RgbaImage::new(20, 20)), ImageFormat::Png);
    let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="40" height="20" fill="#c00"/></svg>"##;
    let files = tempfile::tempdir().unwrap();
    for (name, bytes) in [
        ("shot.png", &webp[..]),
        ("p.webp", &webp[..]),
        ("photo.jpg", &jpeg[..]),
        ("a.png", &png[..]),
        ("d.svg", &svg[..]),
        ("broken.png", &webp[..20]),
        ("x.avif", b"\0\0\0\x1cftypavif\0\0\0\0avifmif1miaf"),
        ("notes.txt", b"hello"),
        ("privet.txt", "Привет мир".as_bytes()),
    ] {
        std::fs::write(files.path().join(name), bytes).unwrap();
    }
    let read = |name: &str| {
        // a temporary folder's path has nothing to escape
        c.get(format!("{base}/a/v1/fs/read?path={}", files.path().join(name).display())).bearer_auth("tok").send()
    };
    let bytes_of = |v: &Value| base64::engine::general_purpose::STANDARD.decode(v["base64"].as_str().unwrap()).unwrap();
    let wanted = "images work.";
    // a WebP picked as a file, whatever its name says, arrives as a PNG of its own size
    for name in ["shot.png", "p.webp"] {
        let v: Value = read(name).await.unwrap().json().await.unwrap();
        assert_eq!(v["mime"], "image/png", "{name}");
        let got = image::load_from_memory(&bytes_of(&v)).unwrap();
        assert_eq!((got.width(), got.height()), (90, 60));
        assert_eq!(v["size"], bytes_of(&v).len());
    }
    // a JPEG and a PNG arrive byte for byte
    for (name, bytes) in [("photo.jpg", &jpeg), ("a.png", &png)] {
        let v: Value = read(name).await.unwrap().json().await.unwrap();
        assert_eq!(&bytes_of(&v), bytes, "{name}");
    }
    let v: Value = read("d.svg").await.unwrap().json().await.unwrap();
    assert_eq!(v["mime"], "image/png");
    assert_eq!(image::load_from_memory(&bytes_of(&v)).unwrap().width(), 40);
    let v: Value = read("privet.txt").await.unwrap().json().await.unwrap();
    assert_eq!((v["mime"].as_str(), bytes_of(&v)), (Some(""), "Привет мир".as_bytes().to_vec()));
    let v: Value = read("notes.txt").await.unwrap().json().await.unwrap();
    assert_eq!((v["mime"].as_str(), bytes_of(&v)), (Some(""), b"hello".to_vec()));
    for name in ["broken.png", "x.avif"] {
        let r = read(name).await.unwrap();
        assert_eq!(r.status(), 400, "{name}");
        let said = r.json::<Value>().await.unwrap()["error"].as_str().unwrap().to_string();
        assert!(
            said.starts_with(&format!("{name} is not an image that can be sent")) && said.ends_with(wanted),
            "{said}"
        );
    }
    // a pasted or viewed image takes the same road, with no name that tells its kind
    let attach = |name: &str, bytes: &[u8]| {
        let body = json!({"name": name, "base64": base64::engine::general_purpose::STANDARD.encode(bytes)});
        c.post(format!("{base}/a/v1/attach")).bearer_auth("tok").json(&body).send()
    };
    let v: Value = attach("pasted image", &webp).await.unwrap().json().await.unwrap();
    assert_eq!(v["mime"], "image/png");
    assert_eq!(image::load_from_memory(&bytes_of(&v)).unwrap().width(), 90);
    let r = attach("pasted image", b"nonsense").await.unwrap();
    assert_eq!(r.status(), 400);
    assert!(r.json::<Value>().await.unwrap()["error"].as_str().unwrap().starts_with("pasted image is not an image"));
    // a 9 MB image as a body is taken, though it is far past axum's 2 MiB default
    let big = vec![0u8; 9 << 20];
    assert_eq!(attach("pasted image", &big).await.unwrap().status(), 400);
}

#[tokio::test]
async fn salty_reads_the_live_state_with_every_question_and_needs_no_tool_for_it() {
    let r = rig(vec![&text_reply("qwen4 is running on the RTX 5090."), &text_reply("Still qwen4.")]).await;
    let agent = agents::salty();
    r.turns.edit(0, |t| t["content"] = json!("what's running"));
    assert_eq!(run(&r.ctx, &r.turns, Some(&agent), true).await, Outcome::Done);
    r.turns.push(json!({"role": "user", "content": "and now?"}));
    assert_eq!(run(&r.ctx, &r.turns, Some(&agent), true).await, Outcome::Done);
    let sent = r.script.lock().unwrap().1.clone();
    assert_eq!(sent.len(), 2, "no tool round was needed");
    for b in &sent {
        assert_eq!(b["tool_choice"], "auto");
        assert!(b["tools"].as_array().unwrap().iter().any(|t| t["function"]["name"] == "live_state"));
        let sys = b["messages"][0]["content"].as_str().unwrap();
        assert_eq!(sys.matches("Live server state (as of").count(), 1, "one block, replaced each question");
        for want in [
            "GPUs (2): GPU 0 RTX 5090 (27.0 of 31.8 GiB used, 41% busy, 92 W, 41 °C, used by qwen4 (26.4 GiB)); GPU 1 RTX 5060 Ti (0.0 of 15.9 GiB used, 0% busy, 33 °C, not used by qwen4)",
            "RAM: 40.0 of 125.0 GiB used, the engine holds 12.0 GiB of it",
            "CPU: AMD Ryzen 9 9950X, 32 cores, 12% busy",
            "Models folder disk: 1024.0 of 3725.3 GiB free (/m)",
            "Configured models (2, from the config file):",
            "- qwen4: pack /m/Qwen4-35B-A3B.basalt, loaded, cards: 0",
            "- coder: pack /m/Coder-30B.basalt, unloaded, cards: engine default",
            "On disk, not in the config (1):\n- Spare-8B.basalt (/m/Spare-8B.basalt, 5.0 GiB)",
            "Loaded model: qwen4",
        ] {
            assert!(sys.contains(want), "{want}\n{sys}");
        }
        // the config file stays in the tool
        assert!(!sys.contains("\"version\": 2"), "{sys}");
        assert!(!sys.contains("Command line"), "{sys}");
    }
}

#[tokio::test]
async fn live_state_reads_the_config_and_command_line_from_the_manager() {
    let r = rig(vec![&call_reply(&[("s1", "live_state", "{}")]), &text_reply("ok")]).await;
    let agent = agents::salty();
    assert_eq!(run(&r.ctx, &r.turns, Some(&agent), true).await, Outcome::Done);
    let out = r.turns.snapshot()[2]["content"].as_str().unwrap().to_string();
    assert!(out.contains("Config file /d/basalt_config.json, as written:\n{\n  \"version\": 2,"), "{out}");
    assert!(out.contains("{\"alias\": \"coder\", \"model\": \"/m/Coder-30B.basalt\"}"), "{out}");
    assert!(out.contains("Command line: /e/bin/basalt serve --config /d/basalt_config.json"), "{out}");
    assert!(out.contains("GPU 1 RTX 5060 Ti"), "{out}");
}

#[test]
fn saltys_prompt_names_every_place_of_the_app_and_no_other() {
    let prompt = agents::salty().prompt;
    let places: Vec<Value> = serde_json::from_str(include_str!("places.json")).unwrap();
    for p in &places {
        assert!(prompt.contains(&format!("- The {} ", p["name"].as_str().unwrap())), "{p}\n{prompt}");
    }
    for gone in ["Benchmark", "Requests page", "console.md", "Call live_state before"] {
        assert!(!prompt.contains(gone), "{gone}");
    }
}

/// Sets its flag when dropped: the engine's side of a request that ended.
struct Ended(Arc<std::sync::atomic::AtomicBool>);
impl Drop for Ended {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[tokio::test]
async fn stop_closes_the_engine_request_whether_it_answered_yet_or_not() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for answering in [false, true] {
        let (started, ended) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let (s, e) = (started.clone(), ended.clone());
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let (s, g) = (s.clone(), Ended(e.clone()));
                async move {
                    s.store(true, Ordering::SeqCst);
                    if !answering {
                        std::future::pending::<()>().await;
                    }
                    // one frame, then nothing: a reply that is still being generated
                    let body = futures_util::stream::unfold((g, true), |(g, first)| async move {
                        if !first {
                            std::future::pending::<()>().await;
                        }
                        let f = frame(json!({"choices": [{"delta": {"content": "w "}}]}));
                        Some((Ok::<_, std::io::Error>(axum::body::Bytes::from(f)), (g, false)))
                    });
                    ([("content-type", "text/event-stream")], axum::body::Body::from_stream(body)).into_response()
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let data = tempfile::tempdir().unwrap();
        let a = App::new(Paths::new(data.path().to_path_buf(), None), "box".into(), "tok".into()).unwrap();
        let ep = Endpoint { host: "127.0.0.1".into(), port, fingerprint: None, token: "t".into() };
        let ctx = Ctx::new(
            a,
            Model { ep, name: "m".into(), think: None, max_context: 1000, tz_min: 0, auto: false },
            Settings::default(),
        );
        let turns = Turns::new(vec![json!({"role": "user", "content": "go"})], None);
        let (c, t) = (ctx.clone(), turns.clone());
        let task = tokio::spawn(async move { run(&c, &t, None, true).await });
        while !started.load(Ordering::SeqCst) || (answering && turns.snapshot().len() < 2) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!ended.load(Ordering::SeqCst));
        ctx.stop();
        assert_eq!(task.await.unwrap(), Outcome::Stopped);
        let t0 = std::time::Instant::now();
        while !ended.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(1) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(ended.load(Ordering::SeqCst), "the engine request outlived Stop (answering: {answering})");
    }
}

fn png_file(dir: &std::path::Path, name: &str, w: u32, h: u32) {
    let mut out = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(w, h, image::Rgba([10, 120, 200, 255]))
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    std::fs::write(dir.join(name), out.into_inner()).unwrap();
}

fn tool_names(a: &agents::Agent) -> Vec<String> {
    a.tools.iter().map(|t| t["function"]["name"].as_str().unwrap().to_string()).collect()
}

#[tokio::test]
async fn view_image_is_offered_only_to_a_model_that_takes_images() {
    let r = rig(vec![]).await;
    let f = r.app.work.add(r.dir.path().to_str().unwrap()).unwrap();
    assert!(
        !tool_names(&agents::work(&f, "box", false, false, &Settings::default())).contains(&"view_image".to_string())
    );
    let with = agents::work(&f, "box", false, true, &Settings::default());
    assert!(tool_names(&with).contains(&"view_image".to_string()));
    assert!(with.prompt.contains("view_image"));
    assert!(!agents::work(&f, "box", false, false, &Settings::default()).prompt.contains("view_image"));
    assert!(!tool_names(&agents::subagent(&f, &Settings::default(), false)).contains(&"view_image".to_string()));
    assert!(!tool_names(&agents::salty()).contains(&"view_image".to_string()));
}

#[tokio::test]
async fn the_coding_agent_has_write_and_edit_as_two_tools() {
    let r = rig(vec![]).await;
    let f = r.app.work.add(r.dir.path().to_str().unwrap()).unwrap();
    let a = agents::work(&f, "box", false, false, &Settings::default());
    let folder = format!("The folder is {}. ", f.path.display());
    assert!(a.prompt.contains(&folder), "nothing that reads as part of the path follows it: {}", a.prompt);
    let names = tool_names(&a);
    assert!(names.contains(&"write".to_string()) && names.contains(&"edit".to_string()));
    let req = |n: &str| {
        a.tools.iter().find(|t| t["function"]["name"] == n).unwrap()["function"]["parameters"]["required"].clone()
    };
    assert_eq!(req("write"), json!(["path", "content"]));
    assert_eq!(req("edit"), json!(["path", "old", "new"]));
    assert!(!tool_names(&agents::subagent(&f, &Settings::default(), false)).contains(&"write".to_string()));
}

#[tokio::test]
async fn a_call_to_view_image_without_the_tool_is_refused() {
    let call = call_reply(&[("c1", "view_image", r#"{"path":"p.png"}"#)]);
    let r = rig(vec![&call, &text_reply("ok")]).await;
    png_file(r.dir.path(), "p.png", 4, 4);
    let agent = work_agent(&r);
    run(&r.ctx, &r.turns, Some(&agent), true).await;
    let t = r.turns.snapshot();
    assert!(t[2]["content"].as_str().unwrap().starts_with("Error: this model takes no images"));
    assert!(t[2].get("image").is_none());
}

#[tokio::test]
async fn a_viewed_image_goes_to_the_model_in_its_tool_result() {
    let call = call_reply(&[("c1", "view_image", r#"{"path":"big.png"}"#), ("c2", "read", r#"{"path":"a.txt"}"#)]);
    let r = rig(vec![&call, &text_reply("I see blue")]).await;
    png_file(r.dir.path(), "big.png", 3000, 1000);
    let f = r.app.work.add(r.dir.path().to_str().unwrap()).unwrap();
    let agent = agents::work(&f, "box", false, true, &Settings::default());
    assert_eq!(run(&r.ctx, &r.turns, Some(&agent), true).await, Outcome::Done);
    let t = r.turns.snapshot();
    assert_eq!(t[2]["content"], "Image attached below: big.png (1568\u{d7}523, scaled down from 3000\u{d7}1000)");
    assert_eq!(t[2]["note"], "1568\u{d7}523");
    assert!(t[2]["image"].as_str().unwrap().starts_with("data:image/png;base64,"));
    let sent = r.script.lock().unwrap().1.clone();
    assert_eq!(sent[0]["tools"].as_array().unwrap().len(), 8);
    let m = sent[1]["messages"].as_array().unwrap();
    assert_eq!(
        m.iter().map(|x| x["role"].as_str().unwrap()).collect::<Vec<_>>(),
        ["system", "user", "assistant", "tool", "tool"]
    );
    let parts = m[3]["content"].as_array().unwrap();
    assert_eq!(parts[0]["text"], t[2]["content"]);
    assert_eq!(parts[1]["type"], "image_url");
    assert_eq!(parts[1]["image_url"]["url"], t[2]["image"]);
}

#[test]
fn an_old_image_result_is_shortened_to_its_line_and_its_picture_is_not_sent_again() {
    let turns = Turns::new(
        vec![
            json!({"role": "user", "content": "q1"}),
            json!({"role": "assistant", "content": "", "usage": {"prompt": 900, "completion": 10},
                   "tool_calls": [{"id": "a", "type": "function", "function": {"name": "view_image", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "a", "content": "Image attached below: p.png (4\u{d7}4)", "image": "data:image/png;base64,AAA"}),
            json!({"role": "user", "content": "q2"}),
        ],
        None,
    );
    let f = crate::work::Folder { id: "f".into(), path: ".".into(), name: "x".into(), allow: vec![] };
    let a = agents::work(&f, "box", false, true, &Settings::default());
    let before = turns.read(|t| messages(t, Some(&a)));
    assert_eq!(before.iter().filter(|m| m["role"] == "tool" && m["content"].is_array()).count(), 1);
    assert_eq!(compact(&turns, 1000), 1);
    let t = turns.snapshot();
    assert_eq!(t[2]["compacted"], true);
    assert!(t[2]["content"].as_str().unwrap().starts_with("Image shown earlier: p.png (4\u{d7}4)"));
    assert_eq!(t[2]["image"], "data:image/png;base64,AAA", "the step on screen keeps its thumbnail");
    let after = turns.read(|t| messages(t, Some(&a)));
    assert!(after.iter().all(|m| !m["content"].is_array()), "the picture is gone from what is sent");
    assert_eq!(compact(&turns, 1000), 0);
}

/// The check set's "Can Qwen 4 use images?": the docs name the vision setting and its dynamic mode, and the live state
/// shows the loaded model's entry without it, so Salty can say vision is off. A scripted model stands in for the real
/// one; this proves everything Salty needs to answer correctly reaches it, not how a model words the answer.
#[tokio::test]
async fn can_qwen4_use_images_is_answerable_from_the_engine_docs_and_live_state() {
    let r = rig(vec![
        &call_reply(&[
            ("s1", "search_docs", r#"{"query": "vision images"}"#),
            ("s2", "read_doc", r#"{"path": "configuration/index.md", "section": "Vision"}"#),
            ("s3", "live_state", "{}"),
        ]),
        &text_reply("Yes, with vision on."),
    ])
    .await;
    r.turns.edit(0, |t| t["content"] = json!("Can Qwen 4 use images?"));
    assert_eq!(run(&r.ctx, &r.turns, Some(&agents::salty()), true).await, Outcome::Done);
    let t = r.turns.snapshot();
    let results: Vec<&str> = t.iter().filter(|x| x["role"] == "tool").map(|x| x["content"].as_str().unwrap()).collect();
    assert_eq!(results.len(), 3);
    assert!(results[0].contains("configuration/index.md#Vision"), "{}", results[0]);
    // the docs name the setting, its modes and where it goes
    assert!(results[1].contains("`vision` | entry | `off`, `dynamic`, `cpu`, GPU number"), "{}", results[1]);
    // the live state shows qwen4's entry in the config with no vision key, so vision is off for it
    let qwen4 = results[2].lines().find(|l| l.contains("\"alias\": \"qwen4\"")).unwrap();
    assert!(!qwen4.contains("vision"), "{qwen4}");
    assert!(results[2].contains("Loaded model: qwen4") || results[2].contains("qwen4: pack"), "{}", results[2]);
    // and the prompt tells Salty to read the docs for it, and never to answer from memory
    let sys = r.script.lock().unwrap().1[0]["messages"][0]["content"].as_str().unwrap().to_string();
    assert!(sys.contains("do not answer those from memory"));
}

#[tokio::test]
async fn a_failed_docs_tool_says_which_tool_and_why() {
    let r = rig(vec![
        &call_reply(&[("s1", "search_docs", r#"{"query": "vision"}"#)]),
        &text_reply("The docs search failed: no engine installed."),
    ])
    .await;
    let mut model = r.ctx.model.clone();
    model.ep.token = "no-engine".into();
    let ctx = Ctx::new(r.app.clone(), model, Settings::default());
    assert_eq!(run(&ctx, &r.turns, Some(&agents::salty()), true).await, Outcome::Done);
    let out = r.turns.snapshot()[2]["content"].as_str().unwrap().to_string();
    assert_eq!(out, "Error: search_docs failed: no engine installed");
    let p = agents::salty().prompt;
    assert!(p.contains("Tell the user which tool failed and why"), "{p}");
    assert!(p.contains("not finding something is not evidence it is absent"));
}

#[tokio::test]
async fn removing_active_chat_stays_removed() {
    basalt_common::fetch::install_tls_provider();
    let data = tempfile::tempdir().unwrap();
    let app = App::new(Paths::new(data.path().to_path_buf(), None), "box".into(), "tok".into()).unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(std::future::IntoFuture::into_future(axum::serve(l, crate::api::router(app.clone()))));
    let c = reqwest::Client::new();
    let call = |m: reqwest::Method, p: &str| c.request(m, format!("{base}{p}")).bearer_auth("tok");
    let made: Value =
        call(reqwest::Method::POST, "/a/v1/chats").json(&json!({})).send().await.unwrap().json().await.unwrap();
    let id = made["id"].as_str().unwrap().to_string();
    let slow = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let body = json!({"text":"testing","agent":"none","model":"m","endpoint":{"host":"127.0.0.1","port":slow.local_addr().unwrap().port(),"token":"t"}});
    assert!(call(reqwest::Method::POST, &format!("/a/v1/chats/{id}/send"))
        .json(&body)
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    let _conn = tokio::time::timeout(Duration::from_secs(5), slow.accept()).await.unwrap().unwrap();
    assert!(call(reqwest::Method::DELETE, &format!("/a/v1/chats/{id}")).send().await.unwrap().status().is_success());
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(app.chats.get(&id).is_err(), "Chat reappeared after DELETE");
}

#[tokio::test]
async fn length_never_turns_into_a_silent_success_or_a_partial_action() {
    let reasoning = frame(json!({"choices":[{"delta":{"reasoning_content":"Working"}}]}))
        + &frame(json!({"choices":[{"delta":{},"finish_reason":"length"}]}))
        + &frame(json!({"choices":[],"usage":{"prompt_tokens":810,"completion_tokens":189}}))
        + "data: [DONE]\n\n";
    let r = rig(vec![&reasoning]).await;
    assert_eq!(run(&r.ctx, &r.turns, None, true).await, Outcome::Capped);
    let t = &r.turns.snapshot()[1];
    assert_eq!(t["reasoning"], "Working");
    assert!(t["error"].as_str().unwrap().contains("new chat"));
    assert_eq!(t["usage"]["completion"], 189);

    let partial = text_reply("first part").replace(r#""stop""#, r#""length""#);
    let r = rig(vec![&partial]).await;
    assert_eq!(run(&r.ctx, &r.turns, None, true).await, Outcome::Capped);
    let t = &r.turns.snapshot()[1];
    assert_eq!(t["content"], "first part");
    assert!(t["error"].as_str().unwrap().contains("shorter"));

    let call = call_reply(&[("c", "read", r#"{"path":"a.txt"}"#)])
        .replace(r#""finish_reason":"tool_calls""#, r#""finish_reason":"length""#);
    let r = rig(vec![&call]).await;
    assert_eq!(run(&r.ctx, &r.turns, Some(&work_agent(&r)), true).await, Outcome::Capped);
    let turns = r.turns.snapshot();
    assert_eq!(turns.len(), 2);
    assert!(turns[1]["tool_calls"].is_null());
    assert!(turns[1]["error"].is_string());
}

/// A model that cannot turn thinking off spends a small token limit on its reasoning: the title comes from the
/// answer, given room for both.
#[tokio::test]
async fn a_model_that_always_thinks_still_gets_a_title() {
    let (ep, script) = fake_model(vec![]).await;
    let clients = crate::model::Clients::default();
    let turns = vec![
        json!({"role": "user", "content": "ALWAYS-THINKS what is a kv cache"}),
        json!({"role": "assistant", "content": "It stores keys and values."}),
    ];
    let t = crate::title::short_title(&clients, &ep, "m", &turns).await;
    assert_eq!(t.as_deref(), Some("Thought title"));
    assert!(script.lock().unwrap().1[0]["max_tokens"].as_u64().unwrap() >= 200);
}

/// Adding, removing and moving model entries and the keys left to the user, each through the tool the model calls:
/// the answer names the card and the entry, and what the user keeps by hand is declined with where to set it.
#[tokio::test]
async fn suggest_config_adds_removes_and_moves_entries_and_declines_the_keys_set_by_hand() {
    let r = rig(vec![
        &call_reply(&[
            ("a1", "suggest_config", r#"{"action": "add", "target": "models", "pack": "/m/New-One.basalt", "changes": {"max-context": 8192}}"#),
            ("a2", "suggest_config", r#"{"action": "remove", "target": "/m/Coder-30B.basalt"}"#),
            ("a3", "suggest_config", r#"{"action": "move", "target": "/m/Coder-30B.basalt", "pack": "/m/Coder-31B.basalt"}"#),
            ("a4", "suggest_config", r#"{"target": "server", "changes": {"host": "0.0.0.0"}}"#),
            ("a5", "suggest_config", r#"{"action": "remove", "target": "/m/Gone.basalt"}"#),
        ]),
        &text_reply("Done."),
    ])
    .await;
    assert_eq!(run(&r.ctx, &r.turns, Some(&agents::salty()), true).await, Outcome::Done);
    let t = r.turns.snapshot();
    let out = |i: usize| t[i]["content"].as_str().unwrap().to_string();
    assert_eq!(t[2]["block"], json!({"alias": "new-one", "model": "/m/New-One.basalt", "max-context": 8192}));
    assert!(out(2).contains("The new model entry would read:"), "{}", out(2));
    assert_eq!(t[3]["block"], json!({"remove": {"alias": "coder", "model": "/m/Coder-30B.basalt"}}));
    assert!(out(3).contains("The entry for Coder-30B.basalt would be removed; it reads:"), "{}", out(3));
    assert_eq!(t[4]["block"], json!({"alias": "coder", "model": "/m/Coder-31B.basalt"}));
    assert!(out(4).contains("moved to its new pack"), "{}", out(4));
    assert_eq!(out(5), format!("Error: suggest_config failed: {}", basalt_common::entry_edit::BY_HAND));
    assert!(t[5]["block"].is_null());
    assert!(out(6).starts_with("Error: suggest_config failed: The config has no model with the file"), "{}", out(6));
}

/// A reader that fell behind the event channel lost events: it is told to read again, not left to show a reply that
/// ended as still running.
#[tokio::test]
async fn a_reader_that_missed_events_is_told_to_read_again() {
    use futures_util::StreamExt;
    basalt_common::fetch::install_tls_provider();
    let data = tempfile::tempdir().unwrap();
    let app = App::new(Paths::new(data.path().to_path_buf(), None), "box".into(), "tok".into()).unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(std::future::IntoFuture::into_future(axum::serve(l, crate::api::router(app.clone()))));
    let r = reqwest::Client::new().get(format!("{base}/a/v1/events")).bearer_auth("tok").send().await.unwrap();
    for i in 0..5000 {
        app.emit(json!({"type": "status", "chat": "c", "seq": i, "streaming": true}));
    }
    let mut bytes = r.bytes_stream();
    let first = tokio::time::timeout(Duration::from_secs(5), bytes.next()).await.unwrap().unwrap().unwrap();
    assert!(String::from_utf8_lossy(&first).contains(r#""type":"resync""#), "{first:?}");
}
