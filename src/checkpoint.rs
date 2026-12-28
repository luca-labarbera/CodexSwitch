//! Bounded, extractive checkpoints. No second model request or private chain of thought.
use crate::bridge::text;
use anyhow::{Result, ensure};
use axum::{
    Json,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value as V, json};
use std::collections::VecDeque;
use uuid::Uuid;
const MAX: usize = 96 * 1024;
const WARNING: &str = "This is a lossy continuation checkpoint, not a complete execution record. Only the Router-extracted U/C/R source records carry their stated evidentiary meaning. Model-authored objective, unverified, and next_step fields are navigation only. A source proves what the tool returned then, not that mutable state is still unchanged. Re-read current state before making changes, and prefer direct observations from this turn when they conflict.";
fn clip(s: &str, n: usize) -> &str {
    &s[..s.floor_char_boundary(n.min(s.len()))]
}
fn message(t: &str) -> V {
    json!({"type":"message","role":"user","content":[{"type":"input_text","text":t}]})
}
fn render(cp: &V) -> String {
    format!("{WARNING}\n\nBEGIN_CODEX_ROUTER_CHECKPOINT_V2\n{cp}\nEND_CODEX_ROUTER_CHECKPOINT_V2")
}
fn decode(s: &str) -> Result<V> {
    let raw = s
        .strip_prefix("kcr2:")
        .ok_or_else(|| anyhow::anyhow!("unknown checkpoint"))?;
    ensure!(raw.len() <= MAX * 4 / 3, "checkpoint too large");
    let cp: V = serde_json::from_slice(&STANDARD.decode(raw)?)?;
    ensure!(
        cp["version"] == 2 && cp["sources"].is_object() && cp["counters"].is_object(),
        "invalid checkpoint"
    );
    Ok(cp)
}
pub fn expand(payload: &mut V) -> Result<()> {
    if let Some(items) = payload["input"].as_array_mut() {
        for i in items.iter_mut().filter(|v| v["type"] == "compaction") {
            let s = text(&i["encrypted_content"]);
            if let Some(old) = s.strip_prefix("kcr1:") {
                ensure!(old.len() <= MAX * 4 / 3, "legacy checkpoint too large");
                *i = message(&format!(
                    "Unverified legacy summary. Recheck all actions.\n{}",
                    String::from_utf8(STANDARD.decode(old)?)?
                ));
            } else {
                *i = message(&render(&decode(s)?))
            }
        }
    }
    Ok(())
}
fn extract(v: &V) -> String {
    if let Some(s) = v.as_str() {
        return clip(s, 4096).to_string();
    }
    let mut result = String::new();
    for p in v.as_array().into_iter().flatten() {
        if !result.is_empty() {
            result.push('\n')
        }
        result.push_str(clip(text(&p["text"]), 4096));
        if result.len() > 4096 {
            break;
        }
    }
    result
}
fn checkpoint(input: &[V], secrets: [&str; 2]) -> Result<V> {
    let mut recent = VecDeque::new();
    let mut users = VecDeque::new();
    let mut counters = json!({"U":1,"C":1,"R":1,"A":1});
    let mut discarded = false;
    for i in input {
        let (prefix, kind, field) = match text(&i["type"]) {
            "compaction" => {
                let old = decode(text(&i["encrypted_content"]))?;
                for k in ["U", "C", "R", "A"] {
                    let n = old["counters"][k].as_u64().unwrap_or(1);
                    ensure!(n < 1_000_000_000, "invalid counter");
                    counters[k] = json!(n.max(counters[k].as_u64().unwrap()));
                }
                if let Some(sources) = old["sources"].as_object() {
                    for (id, s) in sources.iter().take(32) {
                        if id.starts_with('U') && s["kind"] == "user_message" {
                            users.push_back((id.clone(), s.clone()));
                            if users.len() > 12 {
                                users.pop_front();
                                discarded = true;
                            }
                        }
                    }
                }
                continue;
            }
            "function_call" | "custom_tool_call" => (
                "C",
                "tool_call",
                if i["type"] == "function_call" {
                    "arguments"
                } else {
                    "input"
                },
            ),
            "function_call_output" | "custom_tool_call_output" => ("R", "tool_result", "output"),
            _ if i["role"] == "user" => ("U", "user_message", "content"),
            _ if i["role"] == "assistant" => ("A", "assistant_message", "content"),
            _ => continue,
        };
        let mut val = extract(&i[field]);
        for s in secrets {
            val = val.replace(s, "[redacted]")
        }
        if val.is_empty() {
            continue;
        }
        let n = counters[prefix].as_u64().unwrap();
        counters[prefix] = json!(n + 1);
        let id = format!("{prefix}{n:03}");
        let mut source = json!({"kind":kind,"excerpt":clip(&val,1024),"truncated":val.len()>1024});
        if matches!(prefix, "C" | "R") {
            source["call_id"] = json!(clip(text(&i["call_id"]), 256))
        }
        if prefix == "C" {
            source["tool"] = json!(clip(text(&i["name"]), 256))
        }
        if prefix == "R" {
            source["outcome"] = json!("returned")
        }
        let (q, limit) = if prefix == "U" {
            (&mut users, 12)
        } else {
            (&mut recent, 20)
        };
        q.push_back((id, source));
        if q.len() > limit {
            q.pop_front();
            discarded = true;
        }
    }
    let mut cp = json!({"version":2,"counters":counters,"sources":{},"source_refs":{"requirements":[],"attempts":[],"observations":[]},"orientation":{"objective":"","unverified":[],"unknowns":[],"blockers":[],"next_step":""},"recent_tail":[],"recent_tail_truncated":discarded});
    let mut budget = MAX - 8192;
    for (id, source) in users.into_iter().rev().chain(recent.into_iter().rev()) {
        let cost = source.to_string().len() + id.len() * 2 + 12;
        if cost > budget {
            cp["recent_tail_truncated"] = json!(true);
            continue;
        }
        budget -= cost;
        let key = match id.chars().next() {
            Some('U') => "requirements",
            Some('C') => "attempts",
            Some('R') => "observations",
            Some('A') => {
                let unverified = cp["orientation"]["unverified"].as_array_mut().unwrap();
                if unverified.len() < 8 {
                    unverified.push(json!({"text":clip(text(&source["excerpt"]),256),"refs":[id]}))
                }
                cp["sources"][&id] = source;
                continue;
            }
            _ => continue,
        };
        cp["source_refs"][key]
            .as_array_mut()
            .unwrap()
            .insert(0, json!(id));
        cp["sources"][&id] = source;
    }
    let mut raw = serde_json::to_string(&cp)?;
    for s in secrets {
        raw = raw.replace(s, "[redacted]")
    }
    ensure!(
        raw.len() <= MAX && !cp["sources"].as_object().unwrap().is_empty(),
        "invalid checkpoint size"
    );
    Ok(serde_json::from_str(&raw)?)
}
pub fn compact(payload: &V, v2: bool, secrets: [&str; 2]) -> Result<Response> {
    let input = payload["input"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing transcript"))?;
    let cp = checkpoint(input, secrets)?;
    if !v2 {
        return Ok(Json(json!({"output":[message(&render(&cp))]})).into_response());
    }
    let item = json!({"type":"compaction","id":format!("cmp_{}",Uuid::new_v4().simple()),"encrypted_content":format!("kcr2:{}",STANDARD.encode(cp.to_string()))});
    let created = json!({"id":format!("resp_{}",Uuid::new_v4().simple()),"object":"response","created_at":chrono::Utc::now().timestamp(),"status":"in_progress","model":payload["model"],"usage":null,"output":[]});
    let mut done = created.clone();
    done["status"] = json!("completed");
    done["output"] = json!([item]);
    if payload["stream"] == false {
        return Ok(Json(done).into_response());
    }
    let mut s = String::new();
    for (seq, (ty, mut data)) in [
        ("response.created", json!({"response":created})),
        (
            "response.output_item.done",
            json!({"output_index":0,"item":item}),
        ),
        ("response.completed", json!({"response":done})),
    ]
    .into_iter()
    .enumerate()
    {
        data["type"] = json!(ty);
        data["sequence_number"] = json!(seq);
        s.push_str(&format!("event: {ty}\ndata: {data}\n\n"))
    }
    s.push_str("data: [DONE]\n\n");
    Ok(([("content-type", "text/event-stream")], s).into_response())
}
