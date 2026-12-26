//! The tool loop every agent shares: the conversation as the model gets it, streamed tool-call deltas, and rounds of
//! calls and results until the model answers. The workspace agent, its subagents and Salty run through it.
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::agents::Agent;
use crate::app::App;
use crate::model::{error_text, stream_error, Endpoint, Sse, CUT_OFF};
use crate::settings::Settings;
use crate::turns::Turns;

pub const COMPACT_AT: f64 = 0.7;
const KEEP_CHARS: usize = 300;

/// The model a conversation talks to and how: resolved by the app for each question.
#[derive(Clone)]
pub struct Model {
    /// The machine whose engine answers, and whose state and docs Salty reads.
    pub ep: Endpoint,
    pub name: String,
    /// How long the model thinks: off, on, or one of the engine's tiers; None (no pick yet, and Salty) leaves the
    /// template's default.
    pub think: Option<Think>,
    pub max_context: u64,
    /// Minutes the user's clock is behind UTC, for the time Salty tells.
    pub tz_min: i32,
    /// Auto mode: edits and commands run without waiting for the user.
    pub auto: bool,
}

/// A thinking level the user picked, as the app sends it: `"off"`, `"on"` (a model with no tiers) or
/// `{"effort": "xhigh"}`, one of the tiers the engine reports for the model.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Think {
    Off,
    On,
    Effort(String),
}

/// The engine defines effort semantics, including "none". Legacy Off is a separate switch.
pub fn think_fields(body: &mut Value, think: Option<&Think>) {
    match think {
        None => {}
        Some(Think::Off) => {
            body["enable_thinking"] = json!(false);
            body["chat_template_kwargs"] = json!({"enable_thinking": false});
        }
        Some(Think::On) => body["chat_template_kwargs"] = json!({"enable_thinking": true}),
        Some(Think::Effort(e)) => body["reasoning_effort"] = json!(e),
    }
}

pub struct Decision {
    pub yes: bool,
    /// Allow always: commands that start with this prefix run without asking in this folder from now on.
    pub prefix: Option<String>,
    /// Why the user denied it, for the model; may be empty.
    pub reason: String,
}

impl Decision {
    pub fn no() -> Self {
        Decision { yes: false, prefix: None, reason: String::new() }
    }
}

/// What a running question can ask of the world around it, and how it is stopped.
pub struct Ctx {
    pub app: Arc<App>,
    pub model: Model,
    /// How the agent works, as set in the app when the question was asked.
    pub settings: Settings,
    pub cancel: CancellationToken,
    pub waiting: std::sync::Mutex<std::collections::HashMap<String, oneshot::Sender<Decision>>>,
    /// The engine request streaming now, by the `x-client-request-id` it was sent with: what Answer now names.
    pub request: std::sync::Mutex<Option<String>>,
    /// A summary of the older turns failed during this question: the rounds after it do not ask again.
    pub summary_failed: std::sync::atomic::AtomicBool,
}

impl Ctx {
    pub fn new(app: Arc<App>, model: Model, settings: Settings) -> Arc<Self> {
        Arc::new(Ctx {
            app,
            model,
            settings,
            cancel: CancellationToken::new(),
            waiting: Default::default(),
            request: Default::default(),
            summary_failed: Default::default(),
        })
    }

    /// The user's decision on a held action; false when none waits under that id.
    pub fn decide(&self, id: &str, d: Decision) -> bool {
        match self.waiting.lock().unwrap().remove(id) {
            Some(tx) => tx.send(d).is_ok(),
            None => false,
        }
    }

    /// Stop: every held action is denied (so the model gets a result for every call id) and every stream in flight
    /// ends. Subagents share this context, so theirs end too.
    pub fn stop(&self) {
        // cancelled first: an action held after this point sees it and denies itself
        self.cancel.cancel();
        let held: Vec<_> = self.waiting.lock().unwrap().drain().collect();
        for (_, tx) in held {
            let _ = tx.send(Decision::no());
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Done,
    Stopped,
    Capped,
}

enum Fail {
    Aborted,
    Error(String),
}

struct Round {
    finish: String,
    calls: Vec<Value>,
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

/// A question as sent: its text files follow it in fenced blocks, and its images go as image parts.
pub fn user_content(t: &Value) -> Value {
    let files = t["files"].as_array().cloned().unwrap_or_default();
    let mut text = s(t, "content").to_string();
    for f in files.iter().filter(|f| f["text"].is_string()) {
        text.push_str(&format!("\n\n{}:\n```\n{}\n```", s(f, "name"), s(f, "text")));
    }
    let images: Vec<&Value> = files.iter().filter(|f| f["image"].as_str().is_some_and(|i| !i.is_empty())).collect();
    if images.is_empty() {
        return json!(text);
    }
    let mut parts = vec![json!({"type": "text", "text": text})];
    parts.extend(images.iter().map(|f| json!({"type": "image_url", "image_url": {"url": f["image"]}})));
    json!(parts)
}

/// The conversation as sent: the system prompt, then every turn; a call without all its results goes as plain text.
pub fn messages(turns: &[Value], agent: Option<&Agent>) -> Vec<Value> {
    // the latest summary stands for every turn before it: they stay in the chat, and only the summary is sent
    let summary = crate::compact::last_marker(turns);
    let note = summary.map(|i| crate::compact::carried(s(&turns[i], "content")));
    let asked = summary.and_then(|i| crate::compact::kept_question(turns, i)).map(|q| turns[q].clone());
    let after = &turns[summary.map_or(0, |i| i + 1)..];
    let joined: Vec<Value>;
    let turns = match asked {
        Some(q) => {
            joined = std::iter::once(q).chain(after.iter().cloned()).collect();
            &joined[..]
        }
        None => after,
    };
    let mut out = Vec::new();
    // the system prompt stays as it is, so the engine's cache holds from there; the summary follows it as the
    // conversation's first exchange
    if let Some(a) = agent {
        out.push(json!({"role": "system", "content": a.prompt}));
    }
    if let Some(n) = note {
        out.push(json!({"role": "user", "content": n}));
        out.push(json!({"role": "assistant", "content": crate::compact::ACKNOWLEDGED}));
    }
    let mut allowed: Option<HashSet<String>> = None;
    for (i, m) in turns.iter().enumerate() {
        match s(m, "role") {
            "user" => {
                allowed = None;
                out.push(json!({"role": "user", "content": user_content(m)}));
            }
            "assistant" => {
                let calls = m["tool_calls"].as_array().cloned().unwrap_or_default();
                let got: HashSet<&str> =
                    turns[i + 1..].iter().take_while(|t| t["role"] == "tool").map(|t| s(t, "tool_call_id")).collect();
                if agent.is_some() && !calls.is_empty() && calls.iter().all(|c| got.contains(s(c, "id"))) {
                    let sent: Vec<Value> = calls
                        .iter()
                        .map(|c| json!({"id": c["id"], "type": "function", "function": c["function"]}))
                        .collect();
                    out.push(json!({"role": "assistant", "content": s(m, "content"), "tool_calls": sent}));
                    allowed = Some(calls.iter().map(|c| s(c, "id").to_string()).collect());
                } else {
                    allowed = None;
                    if calls.is_empty() || !s(m, "content").is_empty() {
                        out.push(json!({"role": "assistant", "content": s(m, "content")}));
                    }
                }
            }
            "tool" if agent.is_some() => {
                let id = s(m, "tool_call_id");
                if allowed.as_mut().is_some_and(|a| a.remove(id)) {
                    // a picture goes in the result itself: in a user message the model takes it for one the user sent
                    let content = if s(m, "image").is_empty() || m["compacted"] == true {
                        json!(s(m, "content"))
                    } else {
                        json!([{"type": "text", "text": s(m, "content")},
                               {"type": "image_url", "image_url": {"url": m["image"]}}])
                    };
                    out.push(json!({"role": "tool", "tool_call_id": id, "content": content}));
                }
            }
            _ => {}
        }
    }
    out
}

/// What the next request carries: the conversation, and for Salty the live state after his system prompt.
pub fn outgoing(turns: &[Value], agent: Option<&Agent>, state: Option<&str>) -> Vec<Value> {
    let mut sent = messages(turns, agent);
    if let (Some(st), Some(sys)) = (state, sent.first_mut()) {
        sys["content"] = json!(format!("{}\n\n{st}", s(sys, "content")));
    }
    sent
}

/// Streamed tool calls arrive in pieces keyed by index: the id and name once, the arguments in fragments.
pub fn tool_deltas(acc: &mut Vec<Option<(String, String, String)>>, parts: &Value) {
    for p in parts.as_array().into_iter().flatten() {
        let i = p["index"].as_u64().unwrap_or(0) as usize;
        if acc.len() <= i {
            acc.resize(i + 1, None);
        }
        let e = acc[i].get_or_insert_with(Default::default);
        if let Some(id) = p["id"].as_str().filter(|x| !x.is_empty()) {
            e.0 = id.to_string();
        }
        if let Some(n) = p["function"]["name"].as_str().filter(|x| !x.is_empty()) {
            if e.1.is_empty() {
                e.1 = n.to_string();
            }
        }
        if let Some(a) = p["function"]["arguments"].as_str() {
            e.2.push_str(a);
        }
    }
}

pub fn finish_calls(acc: Vec<Option<(String, String, String)>>) -> Vec<Value> {
    acc.into_iter()
        .flatten()
        .enumerate()
        .map(|(i, (id, name, args))| {
            let id = if id.is_empty() { format!("call_{i}") } else { id };
            json!({"id": id, "type": "function", "function": {"name": name, "arguments": args}})
        })
        .collect()
}

/// The context the conversation used at its last round, as the server counted it (0 before any round).
pub fn used_tokens(turns: &[Value]) -> u64 {
    turns
        .iter()
        .rev()
        .find(|t| t["usage"].is_object())
        .map_or(0, |t| t["usage"]["prompt"].as_u64().unwrap_or(0) + t["usage"]["completion"].as_u64().unwrap_or(0))
}

/// Shorten long tool results from before the latest question, once, when the last round used more than COMPACT_AT of
/// the context. Everything after the cut point is sent as before, so the server's cache holds from the next round on.
pub fn compact(turns: &Arc<Turns>, max_context: u64) -> usize {
    // turns before a summary are not sent, and the count from before it no longer holds
    let from = turns.read(|t| crate::compact::last_marker(t).map_or(0, |i| i + 1));
    if max_context == 0 || (turns.read(|t| used_tokens(&t[from..])) as f64) < COMPACT_AT * max_context as f64 {
        return 0;
    }
    let last_user = turns.read(|t| t.iter().rposition(|x| x["role"] == "user")).unwrap_or(0);
    let n = std::sync::atomic::AtomicUsize::new(0);
    turns.each(|i, t| {
        if i < from || i >= last_user || t["role"] != "tool" || t["compacted"] == true {
            return false;
        }
        let text = s(t, "content").to_string();
        // a picture's result is one short line; what goes is the picture, which the step on screen keeps
        if !s(t, "image").is_empty() {
            t["content"] = json!(format!(
                "{}\n[picture removed to save context; call view_image again to see it]",
                text.replacen("attached below", "shown earlier", 1)
            ));
            t["compacted"] = json!(true);
            n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return true;
        }
        if text.chars().count() <= KEEP_CHARS * 2 {
            return false;
        }
        let head: String = text.chars().take(KEEP_CHARS).collect();
        t["content"] = json!(format!("{head}\n[shortened to save context; call the tool again for the rest]"));
        t["compacted"] = json!(true);
        n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        true
    });
    n.into_inner()
}

type Boxed<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The tool loop: stream a round; while it ends in tool calls, run them and ask again, at most the agent's rounds.
/// `main` is the chat itself (it compacts and measures speed); a subagent's turns are its own.
pub fn run<'a>(ctx: &'a Arc<Ctx>, turns: &'a Arc<Turns>, agent: Option<&'a Agent>, main: bool) -> Boxed<'a, Outcome> {
    Box::pin(async move {
        // Salty reads the live state at the start of each question; the block is rebuilt per question, never stacked,
        // and his config tool names the entries the config holds now, then engine and server
        let question = match agent {
            Some(a) if main && a.kind == crate::agents::Kind::Salty => {
                let src = crate::salty::gather(&ctx.app, &ctx.model.ep).await;
                let state = crate::salty::snapshot(&src, &ctx.model.name, &crate::app::clock(ctx.model.tz_min));
                Some((state, a.clone().with_config(&crate::salty::config_files(&src))))
            }
            _ => None,
        };
        let (state, agent) = match &question {
            Some((st, a)) => (Some(st), Some(a)),
            None => (None, agent),
        };
        for round in 0.. {
            if main {
                if compact(turns, ctx.model.max_context) > 0 {
                    // the shortened results show in the next round's count, which decides on a summary
                    turns.flush();
                } else {
                    crate::compact::summarize_if_needed(ctx, turns, agent, state.map(String::as_str)).await;
                }
            }
            let m = turns.push(json!({"role": "assistant", "content": "", "reasoning": ""}));
            turns.flush();
            let last = agent.is_some_and(|a| a.max_rounds > 0 && round >= a.max_rounds);
            let mut sent = turns.read(|t| outgoing(&t[..m], agent, state.map(String::as_str)));
            if let (Some(a), true) = (agent, last) {
                sent.push(json!({"role": "system", "content": a.last_round}));
            }
            let res = match stream(ctx, turns, m, agent.filter(|_| !last), sent).await {
                Ok(r) => r,
                Err(Fail::Aborted) => {
                    turns.edit(m, |t| t["stopped"] = json!(true));
                    return Outcome::Stopped;
                }
                Err(Fail::Error(e)) => {
                    turns.edit(m, |t| t["error"] = json!(e));
                    return Outcome::Stopped;
                }
            };
            if res.finish == "length" {
                turns.edit(m, |t| {
                    let used = used_tokens(std::slice::from_ref(t));
                    let limit = ctx.model.max_context;
                    t["error"] = if limit > 0 && used >= limit - limit / 100 {
                        json!("This chat ran out of room. Start a new chat or raise the context in Model settings.")
                    } else {
                        json!("The reply reached its length limit. Ask for a shorter answer or split the request into smaller steps.")
                    };
                });
                return Outcome::Capped;
            }
            let calls = if agent.is_some() && res.finish == "tool_calls" { res.calls } else { vec![] };
            let Some(agent) = agent.filter(|_| !calls.is_empty()) else { return Outcome::Done };
            if last {
                turns.edit(m, |t| {
                    t["error"] = json!(format!("{} kept calling tools after the budget ran out.", agent.name))
                });
                return Outcome::Capped;
            }
            turns.edit(m, |t| t["tool_calls"] = json!(calls));
            // neighbouring calls the agent marks parallel run together; the rest one at a time, in order
            let mut i = 0;
            while i < calls.len() {
                let mut j = i + 1;
                if agent.parallel(&calls[i]) {
                    while j < calls.len() && agent.parallel(&calls[j]) {
                        j += 1;
                    }
                }
                let batch: Vec<(Value, usize)> = calls[i..j]
                    .iter()
                    .map(|c| (c.clone(), turns.push(json!({"role": "tool", "tool_call_id": c["id"], "content": ""}))))
                    .collect();
                turns.flush();
                futures_util::future::join_all(batch.iter().map(|(c, t)| async move {
                    let out =
                        crate::tools::exec(ctx, agent, c, turns, *t).await.unwrap_or_else(|e| format!("Error: {e}"));
                    turns.edit(*t, |x| x["content"] = json!(out));
                    turns.flush();
                }))
                .await;
                if let Err(e) = turns.checkpoint(&ctx.app) {
                    turns.edit(m, |t| t["error"] = json!(format!("Could not save this chat. {e}")));
                    return Outcome::Stopped;
                }
                i = j;
            }
        }
        unreachable!()
    })
}

/// Stream one round into turn `m`: its text, reasoning, usage and stats; the finish reason and the calls it made.
async fn stream(
    ctx: &Arc<Ctx>,
    turns: &Arc<Turns>,
    m: usize,
    agent: Option<&Agent>,
    sent: Vec<Value>,
) -> Result<Round, Fail> {
    if ctx.cancel.is_cancelled() {
        return Err(Fail::Aborted);
    }
    let model = &ctx.model;
    let mut body = json!({
        "model": model.name, "messages": sent, "stream": true, "stream_options": {"include_usage": true},
    });
    think_fields(&mut body, model.think.as_ref());
    let rid = format!(
        "basalt-{:x}-{m}",
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
    );
    *ctx.request.lock().unwrap() = Some(rid.clone());
    if let Some(a) = agent {
        body["tools"] = json!(a.tools);
        body["tool_choice"] = json!("auto");
    }
    let client = ctx.app.clients.get(&model.ep).map_err(Fail::Error)?;
    let t0 = Instant::now();
    let send = client
        .post(model.ep.url("/v1/chat/completions"))
        .bearer_auth(&model.ep.token)
        .header("accept", "text/event-stream")
        .header("x-client-request-id", &rid)
        .json(&body)
        .send();
    let resp = tokio::select! { _ = ctx.cancel.cancelled() => return Err(Fail::Aborted), r = send => r.map_err(|e| Fail::Error(e.to_string()))? };
    let status = resp.status();
    if !status.is_success() {
        return Err(Fail::Error(error_text(status.as_u16(), &resp.text().await.unwrap_or_default())));
    }
    let mut bytes = resp.bytes_stream();
    let (mut sse, mut tail) = (Sse::default(), Vec::<u8>::new());
    let (mut first, mut end): (Option<Instant>, Option<Instant>) = (None, None);
    let (mut chunks, mut finish, mut usage, mut acc) = (0u64, String::new(), Value::Null, Vec::new());
    // A tool call arrives whole: its tokens were made before the first piece, so a reply that starts with one has no speed.
    let mut timed = false;
    let mut done = false;
    let mut failed: Option<String> = None;
    'read: loop {
        let piece = tokio::select! { _ = ctx.cancel.cancelled() => break 'read, p = bytes.next() => p };
        let Some(piece) = piece else { break };
        let piece = match piece {
            Ok(p) => p,
            Err(_) => {
                failed = Some(CUT_OFF.into());
                break;
            }
        };
        tail.extend_from_slice(&piece);
        // keep a split multi-byte character for the next piece
        let ok = match std::str::from_utf8(&tail) {
            Ok(_) => tail.len(),
            Err(e) => e.valid_up_to(),
        };
        let text = String::from_utf8_lossy(&tail[..ok]).into_owned();
        tail.drain(..ok);
        for data in sse.feed(&text) {
            if data == "[DONE]" {
                done = true;
                break 'read;
            }
            let Ok(d) = serde_json::from_str::<Value>(&data) else { continue };
            // the engine failed after the stream began; it still ends the stream with [DONE]
            if !d["error"].is_null() {
                let begun = turns.read(|t| !s(&t[m], "content").is_empty() || !s(&t[m], "reasoning").is_empty());
                failed = Some(stream_error(&d["error"], begun));
                break 'read;
            }
            if d["usage"].is_object() {
                usage = d["usage"].clone();
            }
            let ch = &d["choices"][0];
            if let Some(f) = ch["finish_reason"].as_str() {
                finish = f.to_string();
            }
            let dl = &ch["delta"];
            if !dl.is_object() {
                continue;
            }
            if dl["tool_calls"].is_array() {
                tool_deltas(&mut acc, &dl["tool_calls"]);
            }
            let rc = dl["reasoning_content"]
                .as_str()
                .filter(|x| !x.is_empty())
                .or_else(|| dl["reasoning"].as_str())
                .unwrap_or("");
            let content = dl["content"].as_str().unwrap_or("");
            if rc.is_empty() && content.is_empty() && !dl["tool_calls"].is_array() {
                continue;
            }
            let now = Instant::now();
            if first.is_none() {
                first = Some(now);
                timed = !(rc.is_empty() && content.is_empty());
            }
            end = Some(now);
            chunks += 1;
            turns.edit(m, |t| {
                if !rc.is_empty() {
                    t["reasoning"] = json!(format!("{}{rc}", s(t, "reasoning")));
                }
                if !content.is_empty() {
                    t["content"] = json!(format!("{}{content}", s(t, "content")));
                }
            });
        }
    }
    if failed.is_none() && !done && !ctx.cancel.is_cancelled() {
        if let Some(d) = sse.rest() {
            done = d == "[DONE]";
        }
        if !done {
            failed = Some(CUT_OFF.into());
        }
    }
    let n = usage["completion_tokens"].as_u64().unwrap_or(chunks);
    let rate = match (first, end) {
        (Some(f), Some(e)) if timed && e > f && n > 1 => (n - 1) as f64 / e.duration_since(f).as_secs_f64(),
        _ => 0.0,
    };
    let stats = [
        (rate > 0.0).then(|| format!("{} tok/s", rate.round())),
        first.map(|f| format!("{:.2} s to first token", f.duration_since(t0).as_secs_f64())),
        (n > 0).then(|| format!("{n} tokens")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    turns.edit(m, |t| {
        if let Some(p) = usage["prompt_tokens"].as_u64() {
            t["usage"] = json!({"prompt": p, "completion": usage["completion_tokens"].as_u64().unwrap_or(n)});
        }
        t["stats"] = json!(stats);
    });
    if ctx.cancel.is_cancelled() {
        return Err(Fail::Aborted);
    }
    match failed {
        Some(e) => Err(Fail::Error(e)),
        None => Ok(Round { finish, calls: finish_calls(acc) }),
    }
}
