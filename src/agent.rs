// Agent loop, provider adapters, and tools. Runs on a background thread.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::{ext, mcp, perm};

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
    /// USD per 1M input / output tokens, for the cost estimate (0 = unknown, cost hidden).
    #[serde(default)]
    pub price_in: f64,
    #[serde(default)]
    pub price_out: f64,
    /// Context window in tokens, for the "context used" indicator.
    #[serde(default = "default_context")]
    pub context_window: u64,
    /// Extended thinking budget in tokens (Anthropic only; 0 = off).
    #[serde(default)]
    pub thinking_budget: u64,
}

fn default_context() -> u64 {
    200_000
}

impl Provider {
    /// Hosted APIs need a key; a server on this machine or the local network (Ollama, LM Studio) does not.
    pub fn needs_key(&self) -> bool {
        if self.protocol == Protocol::Anthropic {
            return true;
        }
        let rest = self.base_url.split_once("://").map_or(self.base_url.as_str(), |x| x.1);
        let authority = rest.split('/').next().unwrap_or("");
        let authority = authority.rsplit('@').next().unwrap_or("");
        let host = match authority.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or(""),
            None => authority.split(':').next().unwrap_or(""),
        };
        let local = match host.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private(),
            Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback(),
            Err(_) => host.eq_ignore_ascii_case("localhost") || host.ends_with(".local"),
        };
        !local
    }
}

pub fn default_providers() -> Vec<Provider> {
    let p = |name: &str, protocol, base_url: &str, model: &str| Provider {
        name: name.into(),
        protocol,
        base_url: base_url.into(),
        api_key: String::new(),
        model: model.into(),
        price_in: 0.0,
        price_out: 0.0,
        context_window: default_context(),
        thinking_budget: 0,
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
    /// A user message with attached images.
    UserImg { text: String, images: Vec<Image> },
    /// `raw` keeps the Anthropic content blocks (incl. thinking blocks) to replay unchanged.
    Assistant { text: String, calls: Vec<Call>, raw: Option<Value> },
    ToolResult { id: String, output: String },
}

/// An attached image: `data` is base64.
#[derive(Clone, Serialize, Deserialize)]
pub struct Image {
    pub mime: String,
    pub data: String,
}

impl Msg {
    /// Text of a user message (None for other kinds).
    pub fn user_text(&self) -> Option<&str> {
        match self {
            Msg::User(t) | Msg::UserImg { text: t, .. } => Some(t),
            _ => None,
        }
    }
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
    /// Yes, and save an allow rule so this kind of call is not asked again.
    Remember,
    /// Yes, and stop asking for the rest of this run.
    Always,
}

/// Tokens of one model call (or a running total).
#[derive(Clone, Copy, Default, Serialize, Deserialize, Debug, PartialEq)]
pub struct Usage {
    /// Everything sent to the model, cached tokens included.
    pub input: u64,
    pub output: u64,
    /// Parts of `input` served from / written to the prompt cache (Anthropic).
    #[serde(default)]
    pub cache_read: u64,
    #[serde(default)]
    pub cache_write: u64,
}

/// Events the worker sends to the UI.
pub enum Event {
    /// Tokens of one model call; the flag is true for the main agent (its input = current context size).
    Usage(Usage, bool),
    /// A note for the user (not part of the conversation).
    Notice(String),
    /// A streamed chunk of assistant text.
    TextDelta(String),
    /// A streamed chunk of the model's reasoning.
    Thinking(String),
    ToolCall(String),
    ToolOutput(String),
    /// Ask the user (description, optional diff, rule the "always allow" button would save); answer on the sender.
    Confirm(String, Option<String>, Option<String>, Sender<Approval>),
    History(Vec<Msg>),
    Error(String),
    Done,
}

const SYSTEM: &str = "You are a coding agent running on the user's computer. \
You work inside the working directory given below; relative paths resolve against it. \
Use the tools to inspect files before changing them, prefer edit_file for small changes, \
use grep and glob (not shell commands) to search the codebase, \
and run commands to build or test when useful. Be concise. Working directory: ";

/// Used when the chat has no project folder: plain conversation, no tools.
const SYSTEM_CHAT: &str = "You are a helpful assistant chatting with the user. \
You have no tools here: you cannot read or write files or run commands. \
If the user needs that, tell them to open a project folder. Be concise.";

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
        ("grep", "Search file contents with a regex (Rust syntax). Respects .gitignore. Returns `path:line: text`, max 200 matches.",
            s(json!({"pattern":{"type":"string","description":"Regex to search for"},
                "path":{"type":"string","description":"Folder or file to search (default: working directory)"},
                "glob":{"type":"string","description":"Only search files matching this glob, e.g. *.rs or src/**/*.ts"},
                "case_insensitive":{"type":"boolean"}}), &["pattern"])),
        ("glob", "Find files by glob pattern (e.g. **/*.rs, src/*.toml, *.md). Respects .gitignore. Returns paths, sorted.",
            s(json!({"pattern":{"type":"string"},"path":{"type":"string","description":"Folder to search in (default: working directory)"}}), &["pattern"])),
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

impl Job {
    /// No project folder: conversation only, no tools.
    pub fn chat_only(&self) -> bool {
        self.workdir.as_os_str().is_empty()
    }

    /// Built-in tools plus the tools of the connected MCP servers. In plan mode only the read-only ones.
    fn tool_specs(&self) -> Vec<(String, String, Value)> {
        if self.chat_only() {
            return vec![];
        }
        let mut v: Vec<_> = tool_specs(self.sub).into_iter().map(|(n, d, s)| (n.to_string(), d.to_string(), s)).collect();
        v.extend(mcp::tools(&self.workdir, &self.disabled).into_iter().map(|t| (t.full, format!("[MCP server {}] {}", t.server, t.description), t.schema)));
        if !mcp::resources(&self.workdir, &self.disabled).is_empty() {
            v.push(("mcp_list_resources".into(), "List the resources (files, documents, records) the connected MCP servers offer.".into(), json!({"type":"object","properties":{}})));
            v.push((
                "mcp_read_resource".into(),
                "Read one MCP resource by server name and uri (see mcp_list_resources).".into(),
                json!({"type":"object","properties":{"server":{"type":"string"},"uri":{"type":"string"}},"required":["server","uri"]}),
            ));
        }
        v.retain(|(n, _, _)| !(self.plan && self.mutates(n)));
        v
    }

    /// Whether this tool changes something (writes files, runs commands, MCP tools not marked read-only).
    fn mutates(&self, tool: &str) -> bool {
        match tool {
            "write_file" | "edit_file" | "run_command" => true,
            t if t.starts_with("mcp__") => mcp::tools(&self.workdir, &self.disabled).iter().find(|i| i.full == t).is_none_or(|i| !i.read_only),
            _ => false,
        }
    }

    /// Whether the user must approve this call (everything that mutates).
    fn needs_approval(&self, tool: &str) -> bool {
        self.mutates(tool)
    }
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
    /// Set by the Stop button; checked between steps, while streaming and while a command runs.
    pub cancel: Arc<AtomicBool>,
    /// Plan mode: read-only tools only; the agent investigates and proposes a plan instead of acting.
    pub plan: bool,
}

fn new_http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(600)))
        .build()
        .into()
}

/// Runs model -> tools -> model until the model stops calling tools.
pub fn run(mut job: Job, tx: Sender<Event>, repaint: impl Fn()) {
    let send = |e: Event| {
        let _ = tx.send(e);
        repaint();
    };
    let agent = new_http_agent();
    if !job.chat_only() {
        // Start the configured MCP servers (cached after the first run); say which ones failed.
        for warning in mcp::prepare(&job.workdir, &job.disabled, &job.cancel) {
            send(Event::Notice(warning));
        }
        // A code-graph MCP server (codebase-memory) gets the project indexed before the prompt runs.
        match mcp::auto_index(&job.workdir, &job.disabled, &job.cancel) {
            Some(Ok(info)) => send(Event::Notice(crate::trf!("Memory MCP: project diindeks → {info}", "Memory MCP: project indexed → {info}"))),
            Some(Err(e)) => send(Event::Notice(crate::trf!("Memory MCP: gagal mengindeks: {e}", "Memory MCP: indexing failed: {e}"))),
            None => {}
        }
    }
    agent_loop(&agent, &mut job, &send);
    send(Event::History(job.history));
    send(Event::Done);
}

const COMPACT_PROMPT: &str = "Summarize the conversation below so the work can continue without losing anything important. \
Cover: the user's goal, decisions made, files read or changed (with paths) and what changed, commands run and their results, \
errors and fixes, open tasks and next steps, and any user preferences. \
Write in the same language as the conversation. Be specific and compact (at most ~800 words). Output only the summary.";

/// Plain-text version of the history for the summarizer (tool calls and results shortened; the newest part is kept).
fn transcript(history: &[Msg], max_chars: usize) -> String {
    let mut parts: Vec<String> = vec![];
    for m in history {
        match m {
            Msg::User(t) => parts.push(format!("USER: {}", short(t, 12_000))),
            Msg::UserImg { text, images } => parts.push(format!("USER: {} [{} gambar dilampirkan]", short(text, 12_000), images.len())),
            Msg::Assistant { text, calls, .. } => {
                let mut s = if text.is_empty() { String::new() } else { format!("ASSISTANT: {}", short(text, 4000)) };
                for c in calls {
                    s.push_str(&format!("\n[tool {} {}]", c.name, short(&c.args.to_string(), 500)));
                }
                parts.push(s);
            }
            Msg::ToolResult { output, .. } => parts.push(format!("[result] {}", short(output, 800))),
        }
    }
    let all = parts.join("\n");
    let n = all.chars().count();
    if n <= max_chars { all } else { format!("[bagian awal dipotong]\n{}", all.chars().skip(n - max_chars).collect::<String>()) }
}

/// Replaces the history with a model-written summary (`/compact`). Sends the new history, then Done.
pub fn compact_history(provider: Provider, history: Vec<Msg>, focus: String, cancel: Arc<AtomicBool>, tx: Sender<Event>, repaint: impl Fn()) {
    let send = |e: Event| {
        let _ = tx.send(e);
        repaint();
    };
    let mut prompt = format!("{COMPACT_PROMPT}\n\n<conversation>\n{}\n</conversation>", transcript(&history, 200_000));
    if !focus.is_empty() {
        prompt.push_str(&format!("\n\nExtra focus for the summary: {focus}"));
    }
    // No workdir = no tools, so the old tool calls never have to be replayed to the API.
    let job = Job {
        provider,
        workdir: PathBuf::new(),
        extra_dirs: vec![],
        history: vec![Msg::User(prompt)],
        auto_approve: false,
        sub: true,
        disabled: vec![],
        agent_prompt: None,
        cancel,
        plan: false,
    };
    let agent = new_http_agent();
    let mut usage = Usage::default();
    let reply = match job.provider.protocol {
        Protocol::Anthropic => call_anthropic(&agent, &job, &mut |_| {}, &mut |_| {}, &mut usage),
        Protocol::OpenAi => call_openai(&agent, &job, &mut |_| {}, &mut |_| {}, &mut usage),
    };
    send(Event::Usage(usage, false));
    match reply {
        Ok(Msg::Assistant { text, .. }) if !text.trim().is_empty() => {
            let before = history.len();
            send(Event::History(vec![
                Msg::User(format!("[Ringkasan percakapan sebelumnya]\n{}", text.trim())),
                Msg::Assistant { text: "Ringkasan diterima. Saya siap melanjutkan.".into(), calls: vec![], raw: None },
            ]));
            send(Event::Notice(crate::trf!("Konteks diringkas: {before} pesan → 1 ringkasan ({} karakter).", "Context summarized: {before} messages → 1 summary ({} characters).", text.trim().chars().count())));
        }
        Ok(_) => send(Event::Error(crate::tr("Ringkasan kosong; riwayat tidak diubah.", "The summary was empty; history unchanged.").into())),
        Err(e) => send(Event::Error(crate::trf!("Gagal meringkas: {e}", "Could not summarize: {e}"))),
    }
    send(Event::Done);
}

/// Runs model -> tools -> model until the model stops calling tools; returns the last assistant text.
fn agent_loop(agent: &ureq::Agent, job: &mut Job, send: &dyn Fn(Event)) -> String {
    let (sub, prefix) = (job.sub, if job.sub { "↳ " } else { "" });
    let mut last_text = String::new();
    // ponytail: hard cap on steps instead of token budgeting; raise if long tasks get cut off.
    for _ in 0..50 {
        if job.cancel.load(Ordering::Relaxed) {
            send(Event::Error(format!("{prefix}{}", crate::tr("Dihentikan.", "Stopped."))));
            break;
        }
        compact(&mut job.history);
        let mut on_text = |t: &str| {
            if !sub {
                send(Event::TextDelta(t.to_string()))
            }
        };
        let mut on_think = |t: &str| {
            if !sub {
                send(Event::Thinking(t.to_string()))
            }
        };
        let mut usage = Usage::default();
        let reply = match job.provider.protocol {
            Protocol::Anthropic => call_anthropic(agent, job, &mut on_text, &mut on_think, &mut usage),
            Protocol::OpenAi => call_openai(agent, job, &mut on_text, &mut on_think, &mut usage),
        };
        if usage != Usage::default() {
            send(Event::Usage(usage, !sub));
        }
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
            // A shell command is sent whole (the UI parses it out of the JSON); cutting it would break the JSON.
            let summary = format!("{prefix}{} {}", c.name, short(&c.args.to_string(), if c.name == "run_command" { 20_000 } else { 300 }));
            send(Event::ToolCall(summary));
            let needs_ok = job.needs_approval(&c.name);
            let verdict = if needs_ok { perm::verdict(&perm::load(&job.workdir), &job.workdir, &c.name, &c.args) } else { perm::Verdict::Allow };
            // Plan mode and deny rules beat everything, "approve all" included.
            let blocked = if job.plan && job.mutates(&c.name) {
                Some("Plan mode is on: this tool is disabled. Describe the change in your plan instead; the user will approve it before anything is changed.".to_string())
            } else if let perm::Verdict::Deny(rule) = &verdict {
                Some(format!("Blocked by the user's permission rule '{rule}'."))
            } else {
                None
            };
            let allowed = blocked.is_none()
                && (!needs_ok || job.auto_approve || verdict == perm::Verdict::Allow || {
                    let rule = perm::suggest(&c.name, &c.args);
                    let diff = proposed_diff(&job.workdir, &job.extra_dirs, &c);
                    let (otx, orx): (Sender<Approval>, Receiver<Approval>) = std::sync::mpsc::channel();
                    send(Event::Confirm(format!("{prefix}{}", describe(&c)), diff, rule.clone(), otx));
                    match orx.recv().unwrap_or(Approval::No) {
                        Approval::Always => {
                            job.auto_approve = true;
                            true
                        }
                        Approval::Remember => {
                            if let Some(rule) = rule {
                                match perm::add(&job.workdir, true, &rule) {
                                    Ok(()) => send(Event::Notice(crate::trf!("Aturan izin disimpan: {rule}", "Permission rule saved: {rule}"))),
                                    Err(e) => send(Event::Notice(crate::trf!("Gagal menyimpan aturan izin: {e}", "Could not save the permission rule: {e}"))),
                                }
                            }
                            true
                        }
                        a => a == Approval::Yes,
                    }
                });
            let result = if job.cancel.load(Ordering::Relaxed) {
                Err("Dihentikan oleh pengguna.".into())
            } else if let Some(why) = blocked {
                Err(why)
            } else if !allowed {
                Err("The user denied this action.".into())
            } else if c.name == "task" && !sub {
                Ok(run_subagent(agent, job, &c, send))
            } else if c.name.starts_with("mcp__") {
                mcp::call(&job.workdir, &job.disabled, &c.name, &c.args, &job.cancel)
            } else if c.name == "mcp_list_resources" {
                Ok(mcp::resources(&job.workdir, &job.disabled).iter().map(|r| format!("{} | {} | {} | {}", r.server, r.uri, r.name, r.description)).collect::<Vec<_>>().join("\n"))
            } else if c.name == "mcp_read_resource" {
                let a = |k: &str| c.args.get(k).and_then(Value::as_str).unwrap_or("");
                mcp::read_resource(&job.workdir, &job.disabled, a("server"), a("uri"), &job.cancel)
            } else if c.name == "load_skill" {
                load_skill(job, c.args.get("name").and_then(Value::as_str).unwrap_or(""))
            } else {
                if matches!(c.name.as_str(), "write_file" | "edit_file" | "run_command") {
                    mcp::mark_dirty(&job.workdir); // the code graph is stale now
                }
                exec_tool(&job.workdir, &job.extra_dirs, &c.name, &c.args, &job.cancel)
            };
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

/// Total size of tool results kept in the history sent to the model (characters).
const HISTORY_BUDGET: usize = 300_000;
const DROPPED: &str = "[hasil lama dihapus untuk menghemat konteks]";

/// Keeps the conversation under the model's context limit: the oldest tool results are replaced
/// by a short note until the rest fits in `HISTORY_BUDGET`. Messages and tool calls stay intact.
fn compact(history: &mut [Msg]) {
    let size = |m: &Msg| if let Msg::ToolResult { output, .. } = m { output.len() } else { 0 };
    let mut total: usize = history.iter().map(size).sum();
    for m in history.iter_mut() {
        if total <= HISTORY_BUDGET {
            break;
        }
        if let Msg::ToolResult { output, .. } = m
            && output != DROPPED
        {
            total -= output.len();
            total += DROPPED.len();
            *output = DROPPED.into();
        }
    }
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
        cancel: parent.cancel.clone(),
        plan: parent.plan,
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
        n if n.starts_with("mcp__") => format!("Panggil tool MCP {n}\n{}", short(&serde_json::to_string_pretty(&c.args).unwrap_or_default(), 1500)),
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
fn for_each_sse(r: impl BufRead, cancel: &AtomicBool, mut on: impl FnMut(Value) -> Result<(), String>) -> Result<(), String> {
    for line in r.lines() {
        if cancel.load(Ordering::Relaxed) {
            return Err("Dihentikan.".into());
        }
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
    if job.chat_only() {
        return SYSTEM_CHAT.to_string();
    }
    let mut p = format!("{SYSTEM}{}\nOS: {}", job.workdir.display(), std::env::consts::OS);
    if !job.extra_dirs.is_empty() {
        let dirs: Vec<String> = job.extra_dirs.iter().map(|d| d.display().to_string()).collect();
        p.push_str(&format!("\nYou may also read and write in these extra folders (use absolute paths): {}", dirs.join(", ")));
    }
    if !job.sub {
        p.push_str("\nFor large or separable sub-tasks (e.g. researching a part of the codebase), use the task tool to keep your own context small.");
    }
    if job.plan {
        p.push_str(
            "\n\nPLAN MODE is on: you can only read and search (no file changes, no commands). Investigate the code as needed, \
then reply with a concrete plan: the goal, the files to change and how, the commands to run afterwards, and risks or open questions. \
Do not claim to have changed anything. The user will approve the plan before you act.",
        );
    }
    if let Some(extra) = &job.agent_prompt {
        p.push_str("\n\n");
        p.push_str(extra);
    }
    for (label, text) in ext::instructions(&job.workdir) {
        p.push_str(&format!("\n\nProject instructions (from {label}; follow them):\n{text}"));
    }
    for (server, text) in mcp::instructions(&job.workdir, &job.disabled) {
        p.push_str(&format!("\n\nInstructions of MCP server '{server}':\n{}", short(&text, 2000)));
    }
    if let Some(project) = mcp::indexed_project(&job.workdir) {
        p.push_str(&format!(
            "\n\nThis working directory is indexed in the code knowledge graph as project \"{project}\" (refreshed automatically before each prompt). \
Pass it as the `project` argument of the graph tools. Prefer them to grep for finding definitions, callers, structure and impact; use read_file/grep for exact text and small files."
        ));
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


/// Marks a content block as a prompt-cache breakpoint.
fn cache_mark(block: &mut Value) {
    block["cache_control"] = json!({"type":"ephemeral"});
}

fn call_anthropic(agent: &ureq::Agent, job: &Job, on_text: &mut dyn FnMut(&str), on_think: &mut dyn FnMut(&str), usage: &mut Usage) -> Result<Msg, String> {
    let body = anthropic_body(job);
    let url = format!("{}/v1/messages", job.provider.base_url.trim_end_matches('/'));
    let r = post_stream(agent, &url, &[("x-api-key", &job.provider.api_key), ("anthropic-version", "2026-10-21")], &body)?;
    parse_anthropic_stream(r, &job.cancel, on_text, on_think, usage)
}

/// The Messages API request: history, tools, system prompt with cache breakpoints, optional thinking.
fn anthropic_body(job: &Job) -> Value {
    let mut messages: Vec<Value> = vec![];
    for m in &job.history {
        match m {
            Msg::User(t) => messages.push(json!({"role":"user","content":t})),
            Msg::UserImg { text, images } => {
                let mut blocks: Vec<Value> = images.iter().map(|i| json!({"type":"image","source":{"type":"base64","media_type":i.mime,"data":i.data}})).collect();
                blocks.push(json!({"type":"text","text": if text.trim().is_empty() { "(see the attached image)" } else { text }}));
                messages.push(json!({"role":"user","content":blocks}));
            }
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
    let tools: Vec<Value> = job
        .tool_specs()
        .into_iter()
        .map(|(n, d, s)| json!({"name":n,"description":d,"input_schema":s}))
        .collect();
    // Prompt caching: one breakpoint after tools + system prompt (they come first in the cache order),
    // one on the newest message, so every step of the tool loop re-reads the whole earlier conversation from cache.
    let mut system = json!({"type":"text","text":system_prompt(job)});
    cache_mark(&mut system);
    if let Some(last) = messages.last_mut() {
        if let Some(t) = last["content"].as_str().map(String::from) {
            last["content"] = json!([{"type":"text","text":t}]);
        }
        if let Some(b) = last["content"].as_array_mut().and_then(|a| a.last_mut()) {
            cache_mark(b);
        }
    }
    let mut body = json!({
        "model": job.provider.model,
        "max_tokens": 64000,
        "stream": true,
        "system": [system],
        "messages": messages,
    });
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
    }
    if job.provider.thinking_budget > 0 {
        body["thinking"] = json!({"type":"enabled","budget_tokens": job.provider.thinking_budget.clamp(1024, 60_000)});
    }
    body
}

/// Rebuilds the assistant message from Anthropic stream events, keeping every content
/// block (thinking + signature included) so it can be replayed unchanged.
fn parse_anthropic_stream(r: impl BufRead, cancel: &AtomicBool, on_text: &mut dyn FnMut(&str), on_think: &mut dyn FnMut(&str), usage: &mut Usage) -> Result<Msg, String> {
    let mut blocks: Vec<Value> = vec![];
    let mut partial_json: Vec<String> = vec![];
    let mut stop = Value::Null;
    let mut stop_details = Value::Null;
    for_each_sse(r, cancel, |ev| {
        let i = ev["index"].as_u64().unwrap_or(0) as usize;
        match ev["type"].as_str().unwrap_or("") {
            "message_start" => {
                let u = &ev["message"]["usage"];
                let n = |k: &str| u[k].as_u64().unwrap_or(0);
                (usage.cache_read, usage.cache_write) = (n("cache_read_input_tokens"), n("cache_creation_input_tokens"));
                usage.input = n("input_tokens") + usage.cache_write + usage.cache_read;
                usage.output = n("output_tokens");
            }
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
                        let t = s("thinking");
                        on_think(&t);
                        b["thinking"] = json!(format!("{}{t}", b["thinking"].as_str().unwrap_or("")))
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
                if let Some(o) = ev["usage"]["output_tokens"].as_u64() {
                    usage.output = o; // cumulative for the message
                }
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

fn call_openai(agent: &ureq::Agent, job: &Job, on_text: &mut dyn FnMut(&str), on_think: &mut dyn FnMut(&str), usage: &mut Usage) -> Result<Msg, String> {
    let mut messages = vec![json!({"role":"system","content":system_prompt(job)})];
    for m in &job.history {
        messages.push(match m {
            Msg::User(t) => json!({"role":"user","content":t}),
            Msg::UserImg { text, images } => {
                let mut parts = vec![json!({"type":"text","text": if text.trim().is_empty() { "(see the attached image)" } else { text }})];
                parts.extend(images.iter().map(|i| json!({"type":"image_url","image_url":{"url":format!("data:{};base64,{}", i.mime, i.data)}})));
                json!({"role":"user","content":parts})
            }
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
    let tools: Vec<Value> = job
        .tool_specs()
        .into_iter()
        .map(|(n, d, s)| json!({"type":"function","function":{"name":n,"description":d,"parameters":s}}))
        .collect();
    let mut body = json!({"model": job.provider.model, "messages": messages, "stream": true});
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
    }
    let url = format!("{}/chat/completions", job.provider.base_url.trim_end_matches('/'));
    let auth = format!("Bearer {}", job.provider.api_key);
    // Ask for token usage, unless this server already rejected the option.
    let want_usage = !NO_STREAM_OPTIONS.lock().unwrap().contains(&url);
    if want_usage {
        body["stream_options"] = json!({"include_usage": true});
    }
    let r = match post_stream(agent, &url, &[("Authorization", &auth)], &body) {
        Err(e) if want_usage && (e.starts_with("HTTP 400") || e.starts_with("HTTP 422")) && e.contains("stream_options") => {
            NO_STREAM_OPTIONS.lock().unwrap().insert(url.clone());
            body.as_object_mut().map(|b| b.remove("stream_options"));
            post_stream(agent, &url, &[("Authorization", &auth)], &body)?
        }
        r => r?,
    };
    parse_openai_stream(r, &job.cancel, on_text, on_think, usage)
}

/// Servers (by request URL) that answered 400 to `stream_options`; they get no token counts.
static NO_STREAM_OPTIONS: std::sync::LazyLock<Mutex<std::collections::HashSet<String>>> = std::sync::LazyLock::new(Default::default);

fn parse_openai_stream(r: impl BufRead, cancel: &AtomicBool, on_text: &mut dyn FnMut(&str), on_think: &mut dyn FnMut(&str), usage: &mut Usage) -> Result<Msg, String> {
    let mut text = String::new();
    // (id, name, arguments-so-far)
    let mut calls: Vec<(String, String, String)> = vec![];
    for_each_sse(r, cancel, |ev| {
        if !ev["error"].is_null() {
            return Err(format!("API error: {}", short(&ev["error"].to_string(), 1000)));
        }
        if let Some(u) = ev["usage"].as_object() {
            let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
            (usage.input, usage.output) = (n("prompt_tokens"), n("completion_tokens"));
        }
        let d = &ev["choices"][0]["delta"];
        // Reasoning models (DeepSeek, OpenRouter, ...) stream their thoughts in a separate field.
        if let Some(t) = d["reasoning_content"].as_str().or_else(|| d["reasoning"].as_str()).filter(|t| !t.is_empty()) {
            on_think(t);
        }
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

/// Resolve a path inside the working directory or an extra folder; refuse anything that escapes it,
/// including through a symlink (the real location of the deepest existing part must be inside).
pub(crate) fn resolve(workdir: &Path, extra: &[PathBuf], p: &str) -> Result<PathBuf, String> {
    let path = lexical(workdir, extra, p)?;
    let real = path.ancestors().find_map(|a| a.canonicalize().ok()).ok_or("path tidak valid")?;
    let inside = |d: &Path| d.canonicalize().is_ok_and(|d| real.starts_with(d));
    if inside(workdir) || extra.iter().any(|d| inside(d)) {
        Ok(path)
    } else {
        Err("path menuju lokasi di luar working directory (symlink?)".into())
    }
}

/// Text-only check: relative paths stay inside `workdir`; absolute ones must be inside `workdir` or one of `extra`.
fn lexical(workdir: &Path, extra: &[PathBuf], p: &str) -> Result<PathBuf, String> {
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

/// A command that runs longer than this is killed (the model is told, so it can run it differently).
const COMMAND_TIMEOUT: Duration = Duration::from_secs(300);

/// Runs `cmd` in a shell, returns "exit: N" plus stdout and stderr. Killed (with its child processes)
/// on timeout or when the Stop button sets `cancel`; the output so far is still returned.
fn run_shell(workdir: &Path, cmd: &str, cancel: &AtomicBool) -> Result<String, String> {
    use std::process::{Command, Stdio};
    let mut c = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", cmd]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", cmd]);
        c
    };
    c.current_dir(workdir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut c, 0); // own group, so the whole tree can be killed
    let mut child = c.spawn().map_err(|e| e.to_string())?;
    // Both pipes are drained on threads so a chatty command can't fill the pipe and stall.
    let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let readers: Vec<_> = [
        child.stdout.take().map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
        child.stderr.take().map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
    ]
    .into_iter()
    .flatten()
    .map(|mut p| {
        let buf = buf.clone();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            while let Ok(n) = std::io::Read::read(&mut p, &mut chunk) {
                if n == 0 {
                    break;
                }
                buf.lock().unwrap().extend_from_slice(&chunk[..n]);
            }
        })
    })
    .collect();
    let start = std::time::Instant::now();
    let mut note = "";
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {}
            Err(e) => return Err(e.to_string()),
        }
        if cancel.load(Ordering::Relaxed) {
            note = "\n[perintah dihentikan oleh pengguna]";
        } else if start.elapsed() > COMMAND_TIMEOUT {
            note = "\n[perintah dihentikan: melewati batas 5 menit. Jalankan di background atau pecah jadi langkah lebih kecil]";
        }
        if !note.is_empty() {
            kill_tree(&mut child);
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // A background process may keep the pipes open after the shell exits; don't wait for it for long.
    let grace = std::time::Instant::now();
    while readers.iter().any(|r| !r.is_finished()) && grace.elapsed() < Duration::from_millis(500) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = String::from_utf8_lossy(&buf.lock().unwrap()).into_owned();
    let code = status.and_then(|s| s.code()).map_or("?".to_string(), |c| c.to_string());
    Ok(format!("exit: {code}\n{out}{note}"))
}

/// Kills the shell and everything it started.
fn kill_tree(child: &mut std::process::Child) {
    let pid = child.id().to_string();
    #[cfg(unix)]
    let _ = std::process::Command::new("kill").args(["-KILL", &format!("-{pid}")]).output();
    #[cfg(windows)]
    let _ = std::process::Command::new("taskkill").args(["/T", "/F", "/PID", &pid]).output();
    let _ = child.kill();
}

pub fn exec_tool(workdir: &Path, extra: &[PathBuf], name: &str, args: &Value, cancel: &AtomicBool) -> Result<String, String> {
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
        "run_command" => run_shell(workdir, arg("command")?, cancel),
        "grep" => crate::search::grep(workdir, extra, args),
        "glob" => crate::search::glob(workdir, extra, args),
        _ => Err(format!("tool tidak dikenal: {name}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static NO: AtomicBool = AtomicBool::new(false);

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
        exec_tool(&dir, &[], "write_file", &json!({"path":"x/a.txt","content":"hello world"}), &NO).unwrap();
        exec_tool(&dir, &[], "edit_file", &json!({"path":"x/a.txt","old_text":"world","new_text":"rust"}), &NO).unwrap();
        assert_eq!(exec_tool(&dir, &[], "read_file", &json!({"path":"x/a.txt"}), &NO).unwrap(), "hello rust");
        assert!(exec_tool(&dir, &[], "run_command", &json!({"command":"echo hi"}), &NO).unwrap().contains("hi"));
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
data: {"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":90,"output_tokens":1}}}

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
data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":42}}
data: {"type":"message_stop"}
"#;
        let mut streamed = String::new();
        let mut usage = Usage::default();
        let mut thought = String::new();
        let m = parse_anthropic_stream(sse.as_bytes(), &AtomicBool::new(false), &mut |t| streamed.push_str(t), &mut |t| thought.push_str(t), &mut usage).unwrap();
        assert_eq!(thought, "hmm");
        assert_eq!(usage, Usage { input: 100, output: 42, cache_read: 90, cache_write: 0 });
        let Msg::Assistant { text, calls, raw } = m else { panic!() };
        assert_eq!((text.as_str(), streamed.as_str()), ("Hai dunia", "Hai dunia"));
        assert_eq!(calls[0].args["path"], "a.txt");
        assert_eq!(raw.unwrap()[0], json!({"type":"thinking","thinking":"hmm","signature":"sig"}));
        let refusal = "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"}}\n";
        assert!(parse_anthropic_stream(refusal.as_bytes(), &AtomicBool::new(false), &mut |_| {}, &mut |_| {}, &mut Usage::default()).is_err());
    }

    #[test]
    fn parses_openai_stream() {
        let sse = r#"data: {"choices":[{"delta":{"content":"Ok"}}]}
data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"list_dir","arguments":"{\"pa"}}]}}]}
data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"src\"}"}}]}}]}
data: {"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3}}
data: [DONE]
"#;
        let mut usage = Usage::default();
        let m = parse_openai_stream(sse.as_bytes(), &AtomicBool::new(false), &mut |_| {}, &mut |_| {}, &mut usage).unwrap();
        assert_eq!(usage, Usage { input: 7, output: 3, ..Default::default() });
        let Msg::Assistant { text, calls, .. } = m else { panic!() };
        assert_eq!(text, "Ok");
        assert_eq!((calls[0].id.as_str(), calls[0].name.as_str()), ("c1", "list_dir"));
        assert_eq!(calls[0].args["path"], "src");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_cannot_escape_workdir() {
        let base = std::env::temp_dir().join("kodagen_symlink_test");
        let _ = std::fs::remove_dir_all(&base);
        let (work, outside) = (base.join("work"), base.join("outside"));
        std::fs::create_dir_all(work.join("real")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "s").unwrap();
        std::os::unix::fs::symlink(&outside, work.join("docs")).unwrap();
        std::os::unix::fs::symlink(work.join("real"), work.join("alias")).unwrap();
        assert!(resolve(&work, &[], "docs/secret.txt").is_err());
        assert!(resolve(&work, &[], "docs/new.txt").is_err());
        assert!(resolve(&work, &[], "docs").is_err());
        assert!(resolve(&work, &[], "alias/new.txt").is_ok()); // symlink that stays inside is fine
        assert!(resolve(&work, &[outside.clone()], "docs/secret.txt").is_ok()); // allowed as an extra folder
    }

    #[cfg(unix)]
    #[test]
    fn stop_kills_command_and_children() {
        let flag = Arc::new(AtomicBool::new(false));
        let f = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            f.store(true, Ordering::Relaxed);
        });
        let t = std::time::Instant::now();
        let out = run_shell(&std::env::temp_dir(), "echo start; sleep 30 & sleep 30", &flag).unwrap();
        assert!(t.elapsed() < Duration::from_secs(5), "took {:?}", t.elapsed());
        assert!(out.contains("start") && out.contains("dihentikan"), "{out}");
    }

    #[cfg(unix)]
    #[test]
    fn command_with_background_child_returns() {
        let t = std::time::Instant::now();
        let out = run_shell(&std::env::temp_dir(), "echo hi; sleep 30 >/dev/null 2>&1 &", &NO).unwrap();
        assert!(out.starts_with("exit: 0") && out.contains("hi"), "{out}");
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn compact_drops_oldest_tool_results_only() {
        let big = "x".repeat(HISTORY_BUDGET / 2 + 1);
        let tr = |id: &str| Msg::ToolResult { id: id.into(), output: big.clone() };
        let mut h = vec![Msg::User("hi".into()), tr("a"), tr("b"), tr("c")];
        compact(&mut h);
        let outs: Vec<&str> = h.iter().filter_map(|m| if let Msg::ToolResult { output, .. } = m { Some(output.as_str()) } else { None }).collect();
        assert_eq!(outs[0], DROPPED);
        assert_eq!(outs[1], DROPPED);
        assert_eq!(outs[2], big);
        assert!(matches!(&h[0], Msg::User(t) if t == "hi"));
    }

    #[test]
    fn key_needed_only_for_hosted_apis() {
        let p = |protocol, url: &str| Provider { base_url: url.into(), protocol, ..default_providers().remove(0) };
        for url in ["http://localhost:11434/v1", "http://127.0.0.1:1234/v1", "http://192.168.1.5:11434/v1", "http://[::1]:8080/v1", "http://10.0.0.2/v1", "http://mac.local:1234/v1"] {
            assert!(!p(Protocol::OpenAi, url).needs_key(), "{url}");
        }
        for url in ["https://api.openai.com/v1", "https://openrouter.ai/api/v1", "http://8.8.8.8/v1", "http://localhost.evil.com/v1"] {
            assert!(p(Protocol::OpenAi, url).needs_key(), "{url}");
        }
        assert!(p(Protocol::Anthropic, "http://localhost:9000").needs_key());
    }

    #[test]
    fn chat_only_has_no_tools_and_no_project_prompt() {
        let job = |workdir: &str| Job {
            provider: default_providers().remove(0),
            workdir: PathBuf::from(workdir),
            extra_dirs: vec![],
            history: vec![],
            auto_approve: false,
            sub: false,
            disabled: vec![],
            agent_prompt: None,
            cancel: Default::default(),
            plan: false,
        };
        let chat = job("");
        assert!(chat.chat_only() && chat.tool_specs().is_empty());
        assert!(!system_prompt(&chat).contains("Working directory"));
        let project = job("/tmp");
        assert!(!project.chat_only() && !project.tool_specs().is_empty());
        assert!(system_prompt(&project).contains("Working directory"));
    }

    #[test]
    fn project_instructions_reach_system_prompt() {
        let dir = std::env::temp_dir().join("kodagen_prompt_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("KODAGEN.md"), "Selalu pakai tab.").unwrap();
        let job = Job {
            provider: default_providers().remove(0),
            workdir: dir,
            extra_dirs: vec![],
            history: vec![],
            auto_approve: false,
            sub: false,
            disabled: vec![],
            agent_prompt: None,
            cancel: Default::default(),
            plan: false,
        };
        let p = system_prompt(&job);
        assert!(p.contains("Project instructions (from KODAGEN.md") && p.contains("Selalu pakai tab."));
        assert!(tool_specs(false).iter().any(|t| t.0 == "grep") && tool_specs(true).iter().any(|t| t.0 == "glob"));
    }

    #[test]
    fn transcript_is_plain_text_and_keeps_the_tail() {
        let h = vec![
            Msg::User("buat fitur".into()),
            Msg::Assistant { text: "oke".into(), calls: vec![Call { id: "1".into(), name: "read_file".into(), args: json!({"path":"a.rs"}) }], raw: None },
            Msg::ToolResult { id: "1".into(), output: "isi file".into() },
        ];
        let t = transcript(&h, 10_000);
        assert_eq!(t, "USER: buat fitur\nASSISTANT: oke\n[tool read_file {\"path\":\"a.rs\"}]\n[result] isi file");
        let cut = transcript(&h, 10);
        assert!(cut.starts_with("[bagian awal dipotong]") && cut.ends_with("isi file"));
    }

    fn test_job(history: Vec<Msg>) -> Job {
        Job {
            provider: default_providers().remove(0),
            workdir: PathBuf::from("/tmp"),
            extra_dirs: vec![],
            history,
            auto_approve: false,
            sub: false,
            disabled: vec![],
            agent_prompt: None,
            cancel: Default::default(),
            plan: false,
        }
    }

    #[test]
    fn plan_mode_is_read_only() {
        let mut job = test_job(vec![]);
        let names = |j: &Job| j.tool_specs().into_iter().map(|t| t.0).collect::<Vec<_>>();
        assert!(names(&job).contains(&"run_command".to_string()) && names(&job).contains(&"edit_file".to_string()));
        job.plan = true;
        let n = names(&job);
        assert!(!n.contains(&"run_command".to_string()) && !n.contains(&"write_file".to_string()) && !n.contains(&"edit_file".to_string()));
        assert!(n.contains(&"read_file".to_string()) && n.contains(&"grep".to_string()) && n.contains(&"task".to_string()));
        assert!(system_prompt(&job).contains("PLAN MODE"));
    }

    #[test]
    fn anthropic_request_has_cache_breakpoints_images_and_thinking() {
        let history = vec![Msg::UserImg { text: "lihat".into(), images: vec![Image { mime: "image/png".into(), data: "QUJD".into() }] }];
        let mut job = test_job(history);
        let body = anthropic_body(&job);
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        let blocks = &body["messages"][0]["content"];
        assert_eq!(blocks[0]["type"], "image");
        assert_eq!(blocks[0]["source"], json!({"type":"base64","media_type":"image/png","data":"QUJD"}));
        assert_eq!(blocks[1]["cache_control"]["type"], "ephemeral"); // newest message
        assert!(blocks[0].get("cache_control").is_none() && body.get("thinking").is_none());

        // A plain string user message is turned into a block so it can carry the breakpoint.
        job.history = vec![Msg::User("hai".into())];
        job.provider.thinking_budget = 5000;
        let body = anthropic_body(&job);
        assert_eq!(body["messages"][0]["content"][0]["text"], "hai");
        assert_eq!(body["messages"][0]["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["thinking"], json!({"type":"enabled","budget_tokens":5000}));
    }

    #[test]
    fn openai_stream_reports_reasoning() {
        let sse = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hmm \"}}]}\ndata: {\"choices\":[{\"delta\":{\"content\":\"jawab\"}}]}\ndata: [DONE]\n";
        let mut thought = String::new();
        let m = parse_openai_stream(sse.as_bytes(), &AtomicBool::new(false), &mut |_| {}, &mut |t| thought.push_str(t), &mut Usage::default()).unwrap();
        assert_eq!(thought, "hmm ");
        assert!(matches!(m, Msg::Assistant { text, .. } if text == "jawab"));
    }

    #[test]
    fn task_tool_only_for_main_agent() {
        assert!(tool_specs(false).iter().any(|t| t.0 == "task") && !tool_specs(true).iter().any(|t| t.0 == "task"));
    }
}
