//! Running one tool call: the workspace tools through `work` (edits and commands wait for the user), subagents through
//! the loop, Salty's through its own tools.
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::agents::{self, Agent, Kind};
use crate::runloop::{run, Ctx, Decision};
use crate::turns::Turns;
use crate::work::{Answer, Rules};

/// How much of a running command's output a step keeps while it streams: the tail.
const LIVE_MAX: usize = 32 << 10;

fn n(r: &Value, k: &str) -> f64 {
    r[k].as_f64().unwrap_or(0.0)
}

fn plural(c: usize, one: &str, many: &str) -> String {
    format!("{c} {}", if c == 1 { one } else { many })
}

/// A tool's result as the model reads it, and the short note on its row.
pub fn describe(name: &str, r: &Value) -> (String, String) {
    let text = |k: &str| r[k].as_str().unwrap_or("").to_string();
    match name {
        "read" => {
            let last = n(r, "from") + n(r, "lines") - 1.0;
            (
                format!("{} lines {}-{} of {}\n{}", text("path"), n(r, "from"), last, n(r, "total"), text("text")),
                plural(n(r, "lines") as usize, "line", "lines"),
            )
        }
        "search" => {
            let hits = r["hits"].as_array().cloned().unwrap_or_default();
            let t = if hits.is_empty() {
                "No matches.".to_string()
            } else {
                hits.iter()
                    .map(|h| {
                        format!(
                            "{}:{}: {}",
                            h["path"].as_str().unwrap_or(""),
                            h["line"],
                            h["text"].as_str().unwrap_or("")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            (t, plural(hits.len(), "match", "matches"))
        }
        "list" => {
            let e = r["entries"].as_array().cloned().unwrap_or_default();
            let t = e
                .iter()
                .map(|x| format!("{}{}", x["path"].as_str().unwrap_or(""), if x["dir"] == true { "/" } else { "" }))
                .collect::<Vec<_>>()
                .join("\n");
            (if t.is_empty() { "Empty.".into() } else { t }, plural(e.len(), "entry", "entries"))
        }
        "view_image" => {
            let (w, h) = (n(r, "width"), n(r, "height"));
            let from = match r["from"].as_array() {
                Some(f) => format!(", scaled down from {}\u{d7}{}", f[0], f[1]),
                None => String::new(),
            };
            (format!("Image attached below: {} ({w}\u{d7}{h}{from})", text("path")), format!("{w}\u{d7}{h}"))
        }
        "write" | "edit" => (
            format!(
                "{} {} (+{} -{}).",
                if name == "write" { "Wrote" } else { "Edited" },
                text("path"),
                n(r, "added"),
                n(r, "removed")
            ),
            format!("+{} \u{2212}{}", n(r, "added"), n(r, "removed")),
        ),
        "run" => {
            let exit = match r["exit"].as_i64() {
                Some(c) => format!("exit {c}"),
                None if r["stopped"] == true => "stopped by the user".into(),
                None if r["timed_out"] == true => "stopped at the time limit".into(),
                None => "ended by a signal".into(),
            };
            (
                format!("{exit} after {:.1} s\n{}", n(r, "seconds"), text("output")),
                crate::work::run::summary(
                    &text("output"),
                    r["exit"].as_i64(),
                    r["timed_out"] == true,
                    r["stopped"] == true,
                ),
            )
        }
        _ => (r.to_string(), String::new()),
    }
}

/// Run call `c`, whose tool turn is `t`; answers the text the model gets back.
pub async fn exec(ctx: &Arc<Ctx>, agent: &Agent, c: &Value, turns: &Arc<Turns>, t: usize) -> Result<String, String> {
    let name = c["function"]["name"].as_str().unwrap_or("");
    let Ok(args) =
        serde_json::from_str::<Value>(c["function"]["arguments"].as_str().filter(|s| !s.is_empty()).unwrap_or("{}"))
    else {
        return Ok("Error: the arguments are not valid JSON.".into());
    };
    let args = if args.is_object() { args } else { json!({}) };
    let folder = match &agent.kind {
        // the card shows the block the turn keeps
        Kind::Salty if name == agents::CONFIG_TOOL => {
            if !agent.tools.iter().any(|t| t["function"]["name"] == name) {
                return Ok(format!("Error: no tool named {name}"));
            }
            return Ok(match crate::salty::suggest_config(&ctx.app, &ctx.model.ep, &args).await {
                Ok(applied) => {
                    let text = crate::salty::suggested_text(&args, &applied);
                    turns.edit(t, |x| x["block"] = applied.block);
                    text
                }
                Err(e) => format!("Error: {name} failed: {e}"),
            });
        }
        Kind::Salty => {
            return crate::salty::exec(
                &ctx.app,
                &ctx.model.ep,
                &ctx.model.name,
                ctx.model.tz_min,
                // the user's latest question widens the docs search beyond the model's query
                &turns.read(|ts| {
                    ts.iter()
                        .rev()
                        .find(|x| x["role"] == "user")
                        .and_then(|x| x["content"].as_str())
                        .unwrap_or("")
                        .to_string()
                }),
                name,
                &args,
            )
            .await
            .map_err(|e| format!("{name} failed: {e}"));
        }
        Kind::Work(f) | Kind::Sub(f) => f,
    };
    if name == agents::VIEW_TOOL && !agent.tools.iter().any(|t| t["function"]["name"] == name) {
        return Ok("Error: this model takes no images, so view_image is not available".into());
    }
    if !agent.tools.iter().any(|t| t["function"]["name"] == name) {
        return Ok(format!("Error: {} has no tool {name}", agent.name.to_lowercase()));
    }
    if name == "task" {
        // the subagent's steps show on this turn; what it holds for approval is answered in the chat like any other
        let sub =
            Turns::following(vec![json!({"role": "user", "content": args["task"].as_str().unwrap_or("")})], turns, t);
        let h = agents::subagent(folder, &ctx.settings, ctx.model.auto);
        run(ctx, &sub, Some(&h), false).await;
        let (answer, steps) = sub.read(|v| {
            let last = v.iter().rev().find(|x| x["role"] == "assistant");
            let part = |key: &str| last.and_then(|x| x[key].as_str()).filter(|s| !s.is_empty());
            // half an answer is not passed on as a whole one
            let a = match (part("content"), part("error")) {
                (Some(a), Some(e)) => format!("{a}\n\n[The subagent did not finish. {e}]"),
                (a, e) => a.or(e).unwrap_or("The subagent gave no answer.").to_string(),
            };
            (a, v.iter().filter(|x| x["role"] == "tool").count())
        });
        turns.edit(t, |x| x["note"] = json!(plural(steps, "step", "steps")));
        return Ok(answer);
    }
    // what the step shows besides its note: an edit's diff, a command and its output as it comes
    if name == "run" {
        turns.edit(t, |x| x["command"] = args["command"].clone());
        turns.checkpoint(&ctx.app)?;
    }
    let out = |piece: &str| {
        turns.edit(t, |x| {
            let mut o = x["output"].as_str().unwrap_or("").to_string() + piece;
            if o.len() > LIVE_MAX {
                let mut cut = o.len() - LIVE_MAX;
                while !o.is_char_boundary(cut) {
                    cut += 1;
                }
                o.drain(..cut);
            }
            x["output"] = json!(o);
        })
    };
    let mut result = match ctx
        .app
        .work
        .tool(
            &folder.id,
            name,
            &args,
            &Rules { auto: ctx.model.auto, limits: ctx.settings.limits() },
            &ctx.cancel,
            &out,
        )
        .await?
    {
        Answer::Done(v) => v,
        Answer::Pending(p) => {
            let id = p["id"].as_str().unwrap_or("").to_string();
            let (tx, rx) = oneshot::channel();
            ctx.waiting.lock().unwrap().insert(id.clone(), tx);
            if ctx.cancel.is_cancelled() {
                ctx.decide(&id, Decision::no());
            }
            turns.edit(t, |x| x["pending"] = p.clone());
            turns.flush();
            let d = rx.await.unwrap_or_else(|_| Decision::no());
            // the held edit or command stays on the turn, so its card still shows what was applied or skipped
            turns.edit(t, |x| x["decided"] = json!(if d.yes { "approved" } else { "denied" }));
            turns.flush();
            if let Err(e) = turns.checkpoint(&ctx.app) {
                let _ = ctx.app.work.decide(&folder.id, &id, false, &ctx.settings.limits(), &ctx.cancel, &out).await;
                return Err(format!("Could not save the decision. Nothing was run. {e}"));
            }
            let r = ctx.app.work.decide(&folder.id, &id, d.yes, &ctx.settings.limits(), &ctx.cancel, &out).await?;
            if !d.yes {
                let what = if name == "run" { "command" } else { "edit" };
                let why = d.reason.trim();
                return Ok(if why.is_empty() {
                    format!("The user denied this {what}.")
                } else {
                    format!("The user denied this {what}: {why}")
                });
            }
            if let Some(p) = &d.prefix {
                ctx.app.work.allow(&folder.id, p)?;
            }
            r
        }
    };
    if name == "write" || name == "edit" {
        let e = json!({"path": result["path"], "diff": result["diff"], "added": result["added"], "removed": result["removed"]});
        turns.edit(t, |x| x["edit"] = e);
    }
    if name == "run" {
        let (o, exit) = (result["output"].clone(), result["exit"].clone());
        turns.edit(t, |x| {
            x["output"] = o;
            x["exit"] = exit;
        });
    }
    if !result.is_object() {
        result = json!({});
    }
    let (text, note) = describe(name, &result);
    // the picture stays on the turn: the loop sends it after the tool messages, and the step shows it
    if name == agents::VIEW_TOOL {
        let img = result["image"].clone();
        turns.edit(t, |x| x["image"] = img);
    }
    turns.edit(t, |x| x["note"] = json!(note));
    Ok(text)
}
