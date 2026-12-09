// Agent loop, provider adapters, and tools. Runs on a background thread.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

use crate::ext;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum Protocol {
    Anthropic,
    OpenAi, // OpenAI, Gemini, OpenRouter, Groq, Ollama, LM Studio, ... all speak this
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Provider {
    pub name: String,
    pub protocol: Protocol,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

pub fn default_providers() -> Vec<Provider> {
    let p = |name: &str, protocol, base_url: &str, model: &str| Provider {
        name: name.into(),
        protocol,
        base_url: base_url.into(),
        api_key: String::new(),
        model: model.into(),
    };
    vec![
        p("Anthropic", Protocol::Anthropic, "https://api.anthropic.com", "claude-opus-5-5"),
        p("OpenAI", Protocol::OpenAi, "https://api.openai.com/v1", "gpt-6.2-astra"),
        p("Gemini", Protocol::OpenAi, "https://generativelanguage.googleapis.com/v1beta/openai", "gemini-3.8-flash"),
        p("OpenRouter", Protocol::OpenAi, "https://openrouter.ai/api/v1", "anthropic/claude-opus-5-5"),
        p("Custom (OpenAI-compatible)", Protocol::OpenAi, "http://localhost:11434/v1", "qwen3-coder"),
    ]
}

/// Provider-neutral conversation history.
#[derive(Clone, Serialize, Deserialize)]
pub enum Msg {
    User(String),
    /// `raw` keeps the Anthropic content blocks (incl. thinking blocks) to replay unchanged.
    Assistant { text: String, calls: Vec<Call>, raw: Option<Value> },
    ToolResult { id: String, output: String },
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Call {
    pub id: String,
    pub name: String,
    pub args: Value,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    Yes,
    No,
    /// Yes, and stop asking for the rest of this run.
    Always,
}

/// Events the worker sends to the UI.
pub enum Event {
    /// A streamed chunk of assistant text.
    TextDelta(String),
    ToolCall(String),
    ToolOutput(String),
    /// A file change that was applied, as a line diff.
    Diff(String),
    /// Ask the user (description, optional diff); answer on the sender.
    Confirm(String, Option<String>, Sender<Approval>),
    History(Vec<Msg>),
    Error(String),
    Done,
}

const SYSTEM: &str = "You are a coding agent running on the user's computer. \
You work inside the working directory given below; relative paths resolve against it. \
Use the tools to inspect files before changing them, prefer edit_file for small changes, \
and run commands to build or test when useful. Be concise. Working directory: ";

fn tool_specs(sub: bool) -> Vec<(&'static str, &'static str, Value)> {
    let s = |props: Value, req: &[&str]| json!({"type":"object","properties":props,"required":req});
    let mut v = vec![
        ("read_file", "Read a text file.", s(json!({"path":{"type":"string"}}), &["path"])),
        ("write_file", "Create or overwrite a file with the given content.",
            s(json!({"path":{"type":"string"},"content":{"type":"string"}}), &["path","content"])),
        ("edit_file", "Replace one exact occurrence of old_text with new_text in a file.",
            s(json!({"path":{"type":"string"},"old_text":{"type":"string"},"new_text":{"type":"string"}}), &["path","old_text","new_text"])),
        ("list_dir", "List entries of a directory (default: working directory).",
            s(json!({"path":{"type":"string"}}), &[])),
        ("run_command", "Run a shell command in the working directory and return stdout+stderr.",
            s(json!({"command":{"type":"string"}}), &["command"])),
        ("load_skill", "Load the full instructions of one of the skills listed in the system prompt.",
            s(json!({"name":{"type":"string"}}), &["name"])),
    ];
    if !sub {
        v.push(("task", "Delegate a self-contained sub-task to a subagent with its own fresh context. \
It has the same tools (except task) and returns only its final answer. Give it a complete prompt.",
            s(json!({"description":{"type":"string","description":"Short label, 3-6 words"},"prompt":{"type":"string"},
                "agent":{"type":"string","description":"Optional subagent type from the system prompt"}}), &["description","prompt"])));
    }
    v
}

pub struct Job {
    pub provider: Provider,
    pub workdir: PathBuf,
    /// Extra folders the tools may also use, by absolute path (like Claude Code's /add-dir).
    pub extra_dirs: Vec<PathBuf>,
    pub history: Vec<Msg>,
    pub auto_approve: bool,
    /// A subagent: no streaming to the UI and no further `task` calls.
    pub sub: bool,
    /// Settings keys ("skill:x" / "agent:x") the user turned off.
    pub disabled: Vec<String>,
    /// Extra system prompt of a custom subagent.
    pub agent_prompt: Option<String>,
}

/// Runs model -> tools -> model until the model stops calling tools.
pub fn run(mut job: Job, tx: Sender<Event>, repaint: impl Fn()) {
    let send = |e: Event| {
        let _ = tx.send(e);
        repaint();
    };
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(600)))
        .build()
        .into();
    agent_loop(&agent, &mut job, &send);
    send(Event::History(job.history));
    send(Event::Done);
}

/// Runs model -> tools -> model until the model stops calling tools; returns the last assistant text.
fn agent_loop(agent: &ureq::Agent, job: &mut Job, send: &dyn Fn(Event)) -> String {
    let (sub, prefix) = (job.sub, if job.sub { "↳ " } else { "" });
    let mut last_text = String::new();
    // ponytail: hard cap on steps instead of token budgeting; raise if long tasks get cut off.
    for _ in 0..50 {
        let mut on_text = |t: &str| {
            if !sub {
                send(Event::TextDelta(t.to_string()))
            }
        };
        let reply = match job.provider.protocol {
            Protocol::Anthropic => call_anthropic(agent, job, &mut on_text),
            Protocol::OpenAi => call_openai(agent, job, &mut on_text),
        };
        let msg = match reply {
            Ok(m) => m,
            Err(e) => {
                send(Event::Error(format!("{prefix}{e}")));
                return format!("ERROR: {e}");
            }
        };
        let Msg::Assistant { text, calls, .. } = &msg else { unreachable!() };
        let calls = calls.clone();
        last_text = text.clone();
        job.history.push(msg);
        if calls.is_empty() {
            break;
        }
        for c in calls {
            let summary = format!("{prefix}{} {}", c.name, short(&c.args.to_string(), 300));
            send(Event::ToolCall(summary));
            let diff = proposed_diff(&job.workdir, &job.extra_dirs, &c);
            let needs_ok = matches!(c.name.as_str(), "write_file" | "edit_file" | "run_command");
            let allowed = !needs_ok || job.auto_approve || {
                let (otx, orx): (Sender<Approval>, Receiver<Approval>) = std::sync::mpsc::channel();
                send(Event::Confirm(format!("{prefix}{}", describe(&c)), diff.clone(), otx));
                match orx.recv().unwrap_or(Approval::No) {
                    Approval::Always => {
                        job.auto_approve = true;
                        true
                    }
                    a => a == Approval::Yes,
                }
            };
            let result = if !allowed {
                Err("The user denied this action.".into())
            } else if c.name == "task" && !sub {
                Ok(run_subagent(agent, job, &c, send))
            } else if c.name == "load_skill" {
                load_skill(job, c.args.get("name").and_then(Value::as_str).unwrap_or(""))
            } else {
                exec_tool(&job.workdir, &job.extra_dirs, &c.name, &c.args)
            };
            if let (Ok(_), Some(d)) = (&result, diff) {
                send(Event::Diff(d));
            }
            let output = result.unwrap_or_else(|e| format!("ERROR: {e}"));
            send(Event::ToolOutput(short(&format!("{prefix}{output}"), 2000)));
            job.history.push(Msg::ToolResult { id: c.id, output: short(&output, 50_000) });
        }
        if !sub {
            send(Event::History(job.history.clone()));
        }
    }
    last_text
}

/// Runs a fresh agent with its own context on `task.prompt`; its final text is the tool result.
fn run_subagent(agent: &ureq::Agent, parent: &mut Job, task: &Call, send: &dyn Fn(Event)) -> String {
    let arg = |k: &str| task.args.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let agent_prompt = match arg("agent").as_str() {
        "" => None,
        name => match ext::enabled(&parent.workdir, ext::Kind::Agent, &parent.disabled).into_iter().find(|i| i.name == name) {
            Some(i) => Some(i.body().unwrap_or_default()),
            None => return format!("ERROR: subagent '{name}' tidak ada atau nonaktif"),
        },
    };
    let mut job = Job {
        provider: parent.provider.clone(),
        workdir: parent.workdir.clone(),
        extra_dirs: parent.extra_dirs.clone(),
        history: vec![Msg::User(arg("prompt"))],
        auto_approve: parent.auto_approve,
        sub: true,
        disabled: parent.disabled.clone(),
        agent_prompt,
    };
    let out = agent_loop(agent, &mut job, send);
    parent.auto_approve |= job.auto_approve; // "Izinkan semua" inside the subagent covers the whole task
    if out.trim().is_empty() { "(subagent selesai tanpa jawaban teks)".into() } else { out }
}

fn load_skill(job: &Job, name: &str) -> Result<String, String> {
    let skills = ext::enabled(&job.workdir, ext::Kind::Skill, &job.disabled);
    match skills.iter().find(|i| i.name == name) {
        Some(i) => std::fs::read_to_string(&i.path).map_err(|e| e.to_string()),
        None => Err(format!("skill '{name}' tidak ada; tersedia: {}", skills.iter().map(|i| i.name.as_str()).collect::<Vec<_>>().join(", "))),
    }
}

fn describe(c: &Call) -> String {
    let a = |k: &str| c.args.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    match c.name.as_str() {
        "run_command" => format!("Jalankan perintah:\n{}", a("command")),
        "write_file" => format!("Tulis file {} ({} karakter)", a("path"), a("content").len()),
        "edit_file" => format!("Edit file {}", a("path")),
        _ => c.name.clone(),
    }
}

fn short(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max).collect();
    format!("{head}\n…[dipotong, total {} karakter]", s.chars().count())
}

// ---------- providers ----------

/// POST a streaming request; on success return a line reader over the SSE body.
fn post_stream(agent: &ureq::Agent, url: &str, headers: &[(&str, &str)], body: &Value) -> Result<impl BufRead + use<>, String> {
    let mut req = agent.post(url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut resp = req.send_json(body).map_err(|e| format!("Koneksi gagal: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.body_mut().read_to_string().unwrap_or_default();
        return Err(format!("HTTP {status}: {}", short(&text, 1500)));
    }
    Ok(BufReader::new(resp.into_body().into_reader()))
}

/// Calls `on` with each `data:` JSON payload of a server-sent-events stream.
// ponytail: single-line `data:` only; both Anthropic and OpenAI-style servers send one line per event.
fn for_each_sse(r: impl BufRead, mut on: impl FnMut(Value) -> Result<(), String>) -> Result<(), String> {
    for line in r.lines() {
        let line = line.map_err(|e| format!("Stream terputus: {e}"))?;
        let Some(data) = line.strip_prefix("data:") else { continue };
        let data = data.trim();
        if data == "[DONE]" {
            break;
        }
        if let Ok(v) = serde_json::from_str::<Value>(data) {
            on(v)?;
        }
    }
    Ok(())
}

fn system_prompt(job: &Job) -> String {
    let mut p = format!("{SYSTEM}{}\nOS: {}", job.workdir.display(), std::env::consts::OS);
    if !job.extra_dirs.is_empty() {
        let dirs: Vec<String> = job.extra_dirs.iter().map(|d| d.display().to_string()).collect();
        p.push_str(&format!("\nYou may also read and write in these extra folders (use absolute paths): {}", dirs.join(", ")));
    }
    if !job.sub {
        p.push_str("\nFor large or separable sub-tasks (e.g. researching a part of the codebase), use the task tool to keep your own context small.");
    }
    if let Some(extra) = &job.agent_prompt {
        p.push_str("\n\n");
        p.push_str(extra);
    }
    let skills = ext::enabled(&job.workdir, ext::Kind::Skill, &job.disabled);
    if !skills.is_empty() {
        p.push_str("\n\nSkills (call load_skill with the name before doing a task one of them covers):");
        for i in skills {
            p.push_str(&format!("\n- {}: {}", i.name, i.description));
        }
    }
    let agents = ext::enabled(&job.workdir, ext::Kind::Agent, &job.disabled);
    if !job.sub && !agents.is_empty() {
        p.push_str("\n\nSubagent types for the task tool's `agent` field (omit it for a general subagent):");
        for i in agents {
            p.push_str(&format!("\n- {}: {}", i.name, i.description));
        }
    }
    p
}


fn call_anthropic(agent: &ureq::Agent, job: &Job, on_text: &mut dyn FnMut(&str)) -> Result<Msg, String> {
    let mut messages: Vec<Value> = vec![];
    for m in &job.history {
        match m {
            Msg::User(t) => messages.push(json!({"role":"user","content":t})),
            Msg::Assistant { text, calls, raw } => {
                let content = raw.clone().unwrap_or_else(|| {
                    let mut blocks = vec![];
                    if !text.is_empty() {
                        blocks.push(json!({"type":"text","text":text}));
                    }
                    for c in calls {
                        blocks.push(json!({"type":"tool_use","id":c.id,"name":c.name,"input":c.args}));
                    }
                    Value::Array(blocks)
                });
                messages.push(json!({"role":"assistant","content":content}));
            }
            Msg::ToolResult { id, output } => {
                let block = json!({"type":"tool_result","tool_use_id":id,"content":output});
                // All results for one assistant turn must share a single user message.
                match messages.last_mut() {
                    Some(last) if last["role"] == "user" && last["content"].is_array() => {
                        last["content"].as_array_mut().unwrap().push(block)
                    }
                    _ => messages.push(json!({"role":"user","content":[block]})),
                }
            }
        }
    }
    let tools: Vec<Value> = tool_specs(job.sub)
        .into_iter()
        .map(|(n, d, s)| json!({"name":n,"description":d,"input_schema":s}))
        .collect();
    let body = json!({
        "model": job.provider.model,
        "max_tokens": 64000,
        "stream": true,
        "system": system_prompt(job),
        "tools": tools,
        "messages": messages,
    });
    let url = format!("{}/v1/messages", job.provider.base_url.trim_end_matches('/'));
    let r = post_stream(agent, &url, &[("x-api-key", &job.provider.api_key), ("anthropic-version", "2026-10-21")], &body)?;
    parse_anthropic_stream(r, on_text)
}

/// Rebuilds the assistant message from Anthropic stream events, keeping every content
/// block (thinking + signature included) so it can be replayed unchanged.
fn parse_anthropic_stream(r: impl BufRead, on_text: &mut dyn FnMut(&str)) -> Result<Msg, String> {
    let mut blocks: Vec<Value> = vec![];
    let mut partial_json: Vec<String> = vec![];
    let mut stop = Value::Null;
    let mut stop_details = Value::Null;
    for_each_sse(r, |ev| {
        let i = ev["index"].as_u64().unwrap_or(0) as usize;
        match ev["type"].as_str().unwrap_or("") {
            "content_block_start" => {
                blocks.push(ev["content_block"].clone());
                partial_json.push(String::new());
            }
            "content_block_delta" => {
                let (Some(b), d) = (blocks.get_mut(i), &ev["delta"]) else { return Ok(()) };
                let s = |k: &str| d[k].as_str().unwrap_or("").to_string();
                match d["type"].as_str().unwrap_or("") {
                    "text_delta" => {
                        let t = s("text");
                        on_text(&t);
                        b["text"] = json!(format!("{}{t}", b["text"].as_str().unwrap_or("")));
                    }
                    "thinking_delta" => {
                        b["thinking"] = json!(format!("{}{}", b["thinking"].as_str().unwrap_or(""), s("thinking")))
                    }
                    "signature_delta" => b["signature"] = json!(s("signature")),
                    "input_json_delta" => partial_json[i].push_str(&s("partial_json")),
                    _ => {}
                }
            }
            "content_block_stop" => {
                if let Some(b) = blocks.get_mut(i)
                    && b["type"] == "tool_use"
                    && !partial_json[i].is_empty()
                {
                    b["input"] = serde_json::from_str(&partial_json[i]).unwrap_or(json!({}));
                }
            }
            "message_delta" => {
                stop = ev["delta"]["stop_reason"].clone();
                stop_details = ev["delta"]["stop_details"].clone();
            }
            "error" => return Err(format!("API error: {}", ev["error"])),
            _ => {}
        }
        Ok(())
    })?;
    if stop == "refusal" {
        return Err(format!("Model menolak permintaan: {stop_details}"));
    }
    let mut text = String::new();
    let mut calls = vec![];
    for b in &blocks {
        match b["type"].as_str() {
            Some("text") => text.push_str(b["text"].as_str().unwrap_or("")),
            Some("tool_use") => calls.push(Call {
                id: b["id"].as_str().unwrap_or("").into(),
                name: b["name"].as_str().unwrap_or("").into(),
                args: b["input"].clone(),
            }),
            _ => {}
        }
    }
    if stop == "max_tokens" && !calls.is_empty() {
        return Err("Respons terpotong (max_tokens) di tengah pemanggilan tool.".into());
    }
    Ok(Msg::Assistant { text, calls, raw: Some(Value::Array(blocks)) })
}

fn call_openai(agent: &ureq::Agent, job: &Job, on_text: &mut dyn FnMut(&str)) -> Result<Msg, String> {
    let mut messages = vec![json!({"role":"system","content":system_prompt(job)})];
    for m in &job.history {
        messages.push(match m {
            Msg::User(t) => json!({"role":"user","content":t}),
            Msg::Assistant { text, calls, .. } => {
                let mut v = json!({"role":"assistant","content": if text.is_empty() { Value::Null } else { json!(text) }});
                if !calls.is_empty() {
                    v["tool_calls"] = calls
                        .iter()
                        .map(|c| json!({"id":c.id,"type":"function","function":{"name":c.name,"arguments":c.args.to_string()}}))
                        .collect();
                }
                v
            }
            Msg::ToolResult { id, output } => json!({"role":"tool","tool_call_id":id,"content":output}),
        });
    }
    let tools: Vec<Value> = tool_specs(job.sub)
        .into_iter()
        .map(|(n, d, s)| json!({"type":"function","function":{"name":n,"description":d,"parameters":s}}))
        .collect();
    let body = json!({"model": job.provider.model, "messages": messages, "tools": tools, "stream": true});
    let url = format!("{}/chat/completions", job.provider.base_url.trim_end_matches('/'));
    let auth = format!("Bearer {}", job.provider.api_key);
    let r = post_stream(agent, &url, &[("Authorization", &auth)], &body)?;
    parse_openai_stream(r, on_text)
}

fn parse_openai_stream(r: impl BufRead, on_text: &mut dyn FnMut(&str)) -> Result<Msg, String> {
    let mut text = String::new();
    // (id, name, arguments-so-far)
    let mut calls: Vec<(String, String, String)> = vec![];
    for_each_sse(r, |ev| {
        if !ev["error"].is_null() {
            return Err(format!("API error: {}", short(&ev["error"].to_string(), 1000)));
        }
        let d = &ev["choices"][0]["delta"];
        if let Some(t) = d["content"].as_str() {
            on_text(t);
            text.push_str(t);
        }
        for tc in d["tool_calls"].as_array().into_iter().flatten() {
            // Some servers omit `index`; then a new id starts a new call.
            let i = tc["index"].as_u64().map(|i| i as usize).unwrap_or_else(|| {
                if tc["id"].is_string() || calls.is_empty() { calls.len() } else { calls.len() - 1 }
            });
            while calls.len() <= i {
                calls.push(Default::default());
            }
            let c = &mut calls[i];
            if let Some(id) = tc["id"].as_str() {
                c.0 = id.into();
            }
            if let Some(n) = tc["function"]["name"].as_str()
                && c.1.is_empty()
            {
                c.1 = n.into();
            }
            c.2.push_str(tc["function"]["arguments"].as_str().unwrap_or(""));
        }
        Ok(())
    })?;
    let calls = calls
        .into_iter()
        .enumerate()
        .map(|(i, (id, name, args))| Call {
            // Some compatible servers omit ids; synthesize one so the reply can reference it.
            id: if id.is_empty() { format!("call_{i}") } else { id },
            name,
            args: serde_json::from_str(if args.is_empty() { "{}" } else { &args }).unwrap_or(json!({})),
        })
        .collect();
    Ok(Msg::Assistant { text, calls, raw: None })
}

// ---------- diff ----------

/// The diff a write_file/edit_file call would make, computed before it runs.
fn proposed_diff(workdir: &Path, extra: &[PathBuf], c: &Call) -> Option<String> {
    let a = |k: &str| c.args.get(k).and_then(Value::as_str);
    let path = resolve(workdir, extra, a("path")?).ok()?;
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    let new = match c.name.as_str() {
        "write_file" => a("content")?.to_string(),
        "edit_file" if old.matches(a("old_text")?).count() == 1 => old.replacen(a("old_text")?, a("new_text")?, 1),
        _ => return None,
    };
    Some(format!("{}\n{}", a("path")?, line_diff(&old, &new)))
}

/// Line diff ("- " removed, "+ " added, "  " context, "…" skipped) with 2 lines of context.
pub fn line_diff(old: &str, new: &str) -> String {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let mut pre = 0;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < a.len() - pre && suf < b.len() - pre && a[a.len() - 1 - suf] == b[b.len() - 1 - suf] {
        suf += 1;
    }
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    let mut ops: Vec<(char, &str)> = a[..pre].iter().map(|l| (' ', *l)).collect();
    let (n, m) = (am.len(), bm.len());
    if n * m > 4_000_000 {
        // ponytail: LCS table would be too big; show the changed middle as remove-all/add-all.
        ops.extend(am.iter().map(|l| ('-', *l)));
        ops.extend(bm.iter().map(|l| ('+', *l)));
    } else {
        let mut dp = vec![vec![0u32; m + 1]; n + 1];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                dp[i][j] = if am[i] == bm[j] { dp[i + 1][j + 1] + 1 } else { dp[i + 1][j].max(dp[i][j + 1]) };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n || j < m {
            if i < n && j < m && am[i] == bm[j] {
                ops.push((' ', am[i]));
                (i, j) = (i + 1, j + 1);
            } else if i < n && (j == m || dp[i + 1][j] >= dp[i][j + 1]) {
                ops.push(('-', am[i]));
                i += 1;
            } else {
                ops.push(('+', bm[j]));
                j += 1;
            }
        }
    }
    ops.extend(a[a.len() - suf..].iter().map(|l| (' ', *l)));

    const CTX: usize = 2;
    let mut keep = vec![false; ops.len()];
    for (k, _) in ops.iter().enumerate().filter(|(_, o)| o.0 != ' ') {
        for x in keep.iter_mut().take((k + CTX + 1).min(ops.len())).skip(k.saturating_sub(CTX)) {
            *x = true;
        }
    }
    if !keep.contains(&true) {
        return "(tidak ada perubahan)".into();
    }
    let mut out = String::new();
    let mut skipped = false;
    for (k, (op, l)) in ops.iter().enumerate() {
        if keep[k] {
            out.push_str(&format!("{op} {l}\n"));
            skipped = false;
        } else if !skipped {
            out.push_str("…\n");
            skipped = true;
        }
    }
    short(&out, 20_000)
}

// ---------- tools ----------

/// Resolve a path inside the working directory; refuse anything that escapes it.
/// Relative paths resolve inside `workdir`; absolute ones must be inside `workdir` or one of `extra`.
fn resolve(workdir: &Path, extra: &[PathBuf], p: &str) -> Result<PathBuf, String> {
    let mut out = workdir.to_path_buf();
    for comp in Path::new(p).components() {
        use std::path::Component::*;
        match comp {
            Normal(c) => out.push(c),
            CurDir => {}
            ParentDir => {
                if !out.pop() || !out.starts_with(workdir) {
                    return Err("path keluar dari working directory".into());
                }
            }
            RootDir | Prefix(_) => {
                let abs = PathBuf::from(p);
                let ok = abs.starts_with(workdir) || extra.iter().any(|d| abs.starts_with(d));
                return if ok && !abs.components().any(|c| c == ParentDir) {
                    Ok(abs)
                } else {
                    Err("path absolut di luar working directory dan folder tambahan".into())
                };
            }
        }
    }
    if out.starts_with(workdir) { Ok(out) } else { Err("path keluar dari working directory".into()) }
}

pub fn exec_tool(workdir: &Path, extra: &[PathBuf], name: &str, args: &Value) -> Result<String, String> {
    let arg = |k: &str| args.get(k).and_then(Value::as_str).ok_or(format!("argumen '{k}' wajib"));
    match name {
        "read_file" => std::fs::read_to_string(resolve(workdir, extra, arg("path")?)?).map_err(|e| e.to_string()),
        "write_file" => {
            let p = resolve(workdir, extra, arg("path")?)?;
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            std::fs::write(&p, arg("content")?).map_err(|e| e.to_string())?;
            Ok(format!("Tersimpan: {}", p.display()))
        }
        "edit_file" => {
            let p = resolve(workdir, extra, arg("path")?)?;
            let src = std::fs::read_to_string(&p).map_err(|e| e.to_string())?;
            let old = arg("old_text")?;
            match src.matches(old).count() {
                1 => {
                    std::fs::write(&p, src.replacen(old, arg("new_text")?, 1)).map_err(|e| e.to_string())?;
                    Ok("Edit berhasil.".into())
                }
                0 => Err("old_text tidak ditemukan".into()),
                n => Err(format!("old_text muncul {n} kali; buat lebih spesifik")),
            }
        }
        "list_dir" => {
            let p = resolve(workdir, extra, args.get("path").and_then(Value::as_str).unwrap_or("."))?;
            let mut names: Vec<String> = std::fs::read_dir(p)
                .map_err(|e| e.to_string())?
                .flatten()
                .map(|e| {
                    let dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    format!("{}{}", e.file_name().to_string_lossy(), if dir { "/" } else { "" })
                })
                .collect();
            names.sort();
            Ok(names.join("\n"))
        }
        "run_command" => {
            let cmd = arg("command")?;
            // ponytail: no timeout; a command that never exits blocks this agent run.
            let out = if cfg!(windows) {
                std::process::Command::new("cmd").args(["/C", cmd]).current_dir(workdir).output()
            } else {
                std::process::Command::new("sh").args(["-c", cmd]).current_dir(workdir).output()
            }
            .map_err(|e| e.to_string())?;
            Ok(format!(
                "exit: {}\n{}{}",
                out.status.code().map_or("?".into(), |c| c.to_string()),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ))
        }
        _ => Err(format!("tool tidak dikenal: {name}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_stay_inside_workdir() {
        let dir = std::env::temp_dir().join("kodagen_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(resolve(&dir, &[], "../etc/passwd").is_err());
        assert!(resolve(&dir, &[], "/etc/passwd").is_err());
        assert!(resolve(&dir, &[], "a/../b.txt").is_ok());
        // Extra folders: absolute paths inside them are allowed, `..` escapes are not.
        let extra = [PathBuf::from("/etc")];
        assert!(resolve(&dir, &extra, "/etc/hosts").is_ok());
        assert!(resolve(&dir, &extra, "/etc/../root/x").is_err());
        assert!(resolve(&dir, &extra, "/usr/x").is_err());
        exec_tool(&dir, &[], "write_file", &json!({"path":"x/a.txt","content":"hello world"})).unwrap();
        exec_tool(&dir, &[], "edit_file", &json!({"path":"x/a.txt","old_text":"world","new_text":"rust"})).unwrap();
        assert_eq!(exec_tool(&dir, &[], "read_file", &json!({"path":"x/a.txt"})).unwrap(), "hello rust");
        assert!(exec_tool(&dir, &[], "run_command", &json!({"command":"echo hi"})).unwrap().contains("hi"));
    }

    #[test]
    fn line_diff_marks_changes() {
        let d = line_diff("a\nb\nc\nd\ne\nf\ng\n", "a\nb\nc\nX\ne\nf\ng\nh\n");
        assert_eq!(d, "…\n  b\n  c\n- d\n+ X\n  e\n  f\n  g\n+ h\n");
        assert!(line_diff("1\n2\n3\n4\n5\n6\n7\n8\n", "1\n2\n3\n4\n5\n6\n7\nX\n").starts_with("…\n"));
        assert_eq!(line_diff("same", "same"), "(tidak ada perubahan)");
        assert_eq!(line_diff("", "new"), "+ new\n");
    }

    #[test]
    fn parses_anthropic_stream() {
        let sse = r#"event: message_start
data: {"type":"message_start","message":{}}

data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}
data: {"type":"content_block_stop","index":0}
data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hai "}}
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"dunia"}}
data: {"type":"content_block_stop","index":1}
data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"tu1","name":"read_file","input":{}}}
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"a.txt\"}"}}
data: {"type":"content_block_stop","index":2}
data: {"type":"message_delta","delta":{"stop_reason":"tool_use"}}
data: {"type":"message_stop"}
"#;
        let mut streamed = String::new();
        let m = parse_anthropic_stream(sse.as_bytes(), &mut |t| streamed.push_str(t)).unwrap();
        let Msg::Assistant { text, calls, raw } = m else { panic!() };
        assert_eq!((text.as_str(), streamed.as_str()), ("Hai dunia", "Hai dunia"));
        assert_eq!(calls[0].args["path"], "a.txt");
        assert_eq!(raw.unwrap()[0], json!({"type":"thinking","thinking":"hmm","signature":"sig"}));
        let refusal = "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"}}\n";
        assert!(parse_anthropic_stream(refusal.as_bytes(), &mut |_| {}).is_err());
    }

    #[test]
    fn parses_openai_stream() {
        let sse = r#"data: {"choices":[{"delta":{"content":"Ok"}}]}
data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"list_dir","arguments":"{\"pa"}}]}}]}
data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"src\"}"}}]}}]}
data: [DONE]
"#;
        let m = parse_openai_stream(sse.as_bytes(), &mut |_| {}).unwrap();
        let Msg::Assistant { text, calls, .. } = m else { panic!() };
        assert_eq!(text, "Ok");
        assert_eq!((calls[0].id.as_str(), calls[0].name.as_str()), ("c1", "list_dir"));
        assert_eq!(calls[0].args["path"], "src");
    }

    #[test]
    fn task_tool_only_for_main_agent() {
        assert!(tool_specs(false).iter().any(|t| t.0 == "task") && !tool_specs(true).iter().any(|t| t.0 == "task"));
    }
}
