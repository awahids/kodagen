// MCP client: tools of external Model Context Protocol servers, over stdio or streamable HTTP.
// Servers are configured in `mcp.json` files, started lazily, shared by all chats and kept until
// the app exits (or "Muat ulang"). Supported: tools, resources (read) and prompts (as slash commands);
// not supported: sampling, roots, subscriptions.
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::ext;

/// First start may download the server (npx, uvx), so be generous.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(90);
const CALL_TIMEOUT: Duration = Duration::from_secs(300);

// ---------- configuration ----------

#[derive(Clone, Debug, PartialEq)]
pub enum Spec {
    Stdio { command: String, args: Vec<String>, env: Vec<(String, String)> },
    Http { url: String, headers: Vec<(String, String)> },
}

#[derive(Clone, Debug)]
pub struct Cfg {
    pub name: String,
    pub global: bool,
    /// The mcp.json this server is defined in.
    pub file: PathBuf,
    pub spec: Spec,
}

impl Cfg {
    /// Key in the settings' disabled list.
    pub fn key(&self) -> String {
        format!("mcp:{}", self.name)
    }

    pub fn summary(&self) -> String {
        match &self.spec {
            Spec::Stdio { command, args, .. } => std::iter::once(command.as_str()).chain(args.iter().map(String::as_str)).collect::<Vec<_>>().join(" "),
            Spec::Http { url, .. } => url.clone(),
        }
    }
}

/// `${VAR}` becomes the environment variable (empty if unset), so keys needn't be written into the file.
fn expand(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        let Some(len) = rest[start..].find('}') else { break };
        out.push_str(&rest[..start]);
        out.push_str(&std::env::var(&rest[start + 2..start + len]).unwrap_or_default());
        rest = &rest[start + len + 1..];
    }
    out.push_str(rest);
    out
}

/// Servers of one file: `{"mcpServers": {"name": {"command","args","env"} | {"url","headers"}}}`.
fn parse_servers(text: &str, file: &Path, global: bool) -> Vec<Cfg> {
    let Ok(v) = serde_json::from_str::<Value>(text) else { return vec![] };
    let Some(map) = v["mcpServers"].as_object() else { return vec![] };
    map.iter()
        .filter_map(|(name, s)| {
            let pairs = |k: &str| -> Vec<(String, String)> {
                s[k].as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), expand(v.as_str().unwrap_or("")))).collect()).unwrap_or_default()
            };
            let spec = if let Some(url) = s["url"].as_str() {
                Spec::Http { url: expand(url), headers: pairs("headers") }
            } else if let Some(command) = s["command"].as_str() {
                let args = s["args"].as_array().map(|a| a.iter().filter_map(Value::as_str).map(expand).collect()).unwrap_or_default();
                Spec::Stdio { command: expand(command), args, env: pairs("env") }
            } else {
                return None;
            };
            Some(Cfg { name: name.clone(), global, file: file.to_path_buf(), spec })
        })
        .collect()
}

/// Global `~/.kodagen/mcp.json`, then the project's `.mcp.json` and `.kodagen/mcp.json`; later wins by name.
pub fn configs(workdir: &Path) -> Vec<Cfg> {
    let mut files: Vec<(PathBuf, bool)> = vec![];
    // Tests must not pick up the developer's real ~/.kodagen/mcp.json.
    if !cfg!(test)
        && let Some(r) = ext::global_root()
    {
        files.push((r.join("mcp.json"), true));
    }
    if !workdir.as_os_str().is_empty() {
        files.push((workdir.join(".mcp.json"), false));
        files.push((ext::project_root(workdir).join("mcp.json"), false));
    }
    let mut out: Vec<Cfg> = vec![];
    for (file, global) in files {
        if let Ok(text) = std::fs::read_to_string(&file) {
            for c in parse_servers(&text, &file, global) {
                out.retain(|x| x.name != c.name);
                out.push(c);
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Where new servers are written.
pub fn config_file(workdir: &Path, global: bool) -> Option<PathBuf> {
    let root = if global { ext::global_root() } else { Some(workdir).filter(|w| !w.as_os_str().is_empty()).map(ext::project_root) };
    root.map(|r| r.join("mcp.json"))
}

/// Splits a command line on spaces; "double" or 'single' quotes keep words together.
fn split_args(line: &str) -> Vec<String> {
    let (mut out, mut cur, mut quote, mut any) = (vec![], String::new(), None, false);
    for c in line.chars() {
        match (c, quote) {
            ('"' | '\'', None) => (quote, any) = (Some(c), true),
            (q, Some(open)) if q == open => quote = None,
            (c, None) if c.is_whitespace() => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            (c, _) => (cur.push(c), any = true).1,
        }
    }
    if any {
        out.push(cur);
    }
    out
}

/// Adds (or replaces) a server in `file`. `line` is an http(s) URL or a command line.
pub fn add(file: &Path, name: &str, line: &str) -> Result<(), String> {
    let (name, line) = (name.trim(), line.trim());
    if name.is_empty() || name.contains(char::is_whitespace) {
        return Err("nama server wajib dan tanpa spasi".into());
    }
    let spec = if line.starts_with("http://") || line.starts_with("https://") {
        json!({"url": line})
    } else {
        let parts = split_args(line);
        let (command, args) = parts.split_first().ok_or("isi perintah atau URL server")?;
        json!({"command": command, "args": args})
    };
    let mut root = read_root(file)?;
    root["mcpServers"][name] = spec;
    write_root(file, &root)
}

pub fn remove(file: &Path, name: &str) -> Result<(), String> {
    let mut root = read_root(file)?;
    if let Some(m) = root["mcpServers"].as_object_mut() {
        m.remove(name);
    }
    write_root(file, &root)
}

fn read_root(file: &Path) -> Result<Value, String> {
    match std::fs::read_to_string(file) {
        Ok(t) => serde_json::from_str(&t).ok().filter(Value::is_object).ok_or(format!("{} bukan JSON object yang valid", file.display())),
        Err(_) => Ok(json!({})),
    }
}

fn write_root(file: &Path, root: &Value) -> Result<(), String> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(file, serde_json::to_string_pretty(root).unwrap_or_default()).map_err(|e| e.to_string())
}

// ---------- JSON-RPC transports ----------

fn rpc_result(v: Value) -> Result<Value, String> {
    if v["error"].is_null() {
        Ok(v["result"].clone())
    } else {
        Err(v["error"]["message"].as_str().map_or_else(|| v["error"].to_string(), String::from))
    }
}

fn write_line(stdin: &Mutex<ChildStdin>, v: &Value) -> std::io::Result<()> {
    let mut g = stdin.lock().unwrap();
    g.write_all(format!("{v}\n").as_bytes())?;
    g.flush()
}

struct StdioT {
    child: Mutex<Child>,
    stdin: Arc<Mutex<ChildStdin>>,
    /// Responses from the reader thread. Held for a whole request, so calls to one server run one at a time.
    rx: Mutex<Receiver<Value>>,
    next_id: AtomicU64,
    /// Last bytes the server wrote to stderr, shown when it fails.
    stderr: Arc<Mutex<String>>,
    dead: AtomicBool,
}

impl StdioT {
    fn spawn(command: &str, args: &[String], env: &[(String, String)], cwd: &Path) -> Result<Self, String> {
        let mut c = if cfg!(windows) {
            let mut c = Command::new("cmd"); // npx & co. are .cmd files
            c.args(["/C", command]);
            c
        } else {
            Command::new(command)
        };
        c.args(args).envs(env.iter().cloned());
        if cwd.is_dir() {
            c.current_dir(cwd);
        }
        c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = c.spawn().map_err(|e| format!("tidak bisa menjalankan '{command}': {e} (sudah terinstall dan ada di PATH?)"))?;
        let stdin = Arc::new(Mutex::new(child.stdin.take().ok_or("stdin tidak tersedia")?));
        let stdout = child.stdout.take().ok_or("stdout tidak tersedia")?;
        let stderr = child.stderr.take().ok_or("stderr tidak tersedia")?;
        let tail = Arc::new(Mutex::new(String::new()));
        let t = tail.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let mut t = t.lock().unwrap();
                t.push_str(&line);
                t.push('\n');
                if t.len() > 2000 {
                    let from = (t.len() - 2000..).find(|i| t.is_char_boundary(*i)).unwrap_or(t.len());
                    t.drain(..from);
                }
            }
        });
        let (tx, rx) = channel::<Value>();
        let sin = stdin.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue }; // not JSON-RPC (logs)
                if v["method"].is_string() {
                    // A request from the server (ping, roots, sampling…); notifications need no answer.
                    if !v["id"].is_null() {
                        let reply = if v["method"] == "ping" {
                            json!({"jsonrpc":"2.0","id":v["id"],"result":{}})
                        } else {
                            json!({"jsonrpc":"2.0","id":v["id"],"error":{"code":-32601,"message":"not supported"}})
                        };
                        let _ = write_line(&sin, &reply);
                    }
                } else if tx.send(v).is_err() {
                    break;
                }
            }
        });
        Ok(Self { child: Mutex::new(child), stdin, rx: Mutex::new(rx), next_id: AtomicU64::new(1), stderr: tail, dead: AtomicBool::new(false) })
    }

    fn died(&self, msg: &str) -> String {
        self.dead.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(100)); // let the stderr thread catch up
        let tail = self.stderr.lock().unwrap().trim().to_string();
        if tail.is_empty() { msg.to_string() } else { format!("{msg}: {}", tail.lines().last().unwrap_or("")) }
    }

    fn request(&self, method: &str, params: Value, cancel: &AtomicBool, timeout: Duration) -> Result<Value, String> {
        let rx = self.rx.lock().unwrap();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        write_line(&self.stdin, &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})).map_err(|e| self.died(&format!("server tidak bisa ditulis ({e})")))?;
        let deadline = Instant::now() + timeout;
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(v) if v["id"] == id => return rpc_result(v),
                Ok(_) => {} // late answer to an earlier, abandoned request
                Err(RecvTimeoutError::Timeout) => {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("Dihentikan.".into());
                    }
                    if Instant::now() > deadline {
                        return Err(format!("timeout setelah {} detik", timeout.as_secs()));
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return Err(self.died("server berhenti")),
            }
        }
    }

    fn notify(&self, method: &str, params: Value) {
        let _ = write_line(&self.stdin, &json!({"jsonrpc":"2.0","method":method,"params":params}));
    }
}

impl Drop for StdioT {
    fn drop(&mut self) {
        if let Ok(mut c) = self.child.lock() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Streamable HTTP: every message is a POST; the answer is JSON or an SSE stream containing it.
struct HttpT {
    agent: ureq::Agent,
    url: String,
    headers: Vec<(String, String)>,
    session: Mutex<Option<String>>,
    version: Mutex<String>,
    next_id: AtomicU64,
}

impl HttpT {
    fn new(url: &str, headers: &[(String, String)]) -> Self {
        let agent = ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(CALL_TIMEOUT)).build().into();
        Self { agent, url: url.into(), headers: headers.to_vec(), session: Mutex::new(None), version: Mutex::new(String::new()), next_id: AtomicU64::new(1) }
    }

    /// Sends `body`; with `want_id` returns the response message with that id.
    fn post(&self, body: &Value, want_id: Option<u64>) -> Result<Option<Value>, String> {
        let mut req = self.agent.post(&self.url).header("Content-Type", "application/json").header("Accept", "application/json, text/event-stream");
        for (k, v) in &self.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(s) = self.session.lock().unwrap().as_deref() {
            req = req.header("Mcp-Session-Id", s);
        }
        let version = self.version.lock().unwrap().clone();
        if !version.is_empty() {
            req = req.header("MCP-Protocol-Version", version.as_str());
        }
        let mut resp = req.send_json(body).map_err(|e| format!("koneksi gagal: {e}"))?;
        if let Some(sid) = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
            *self.session.lock().unwrap() = Some(sid.to_string());
        }
        let status = resp.status();
        if !status.is_success() {
            let text = resp.body_mut().read_to_string().unwrap_or_default();
            return Err(format!("HTTP {status}: {}", text.chars().take(300).collect::<String>()));
        }
        let Some(id) = want_id else { return Ok(None) };
        let ctype = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
        if ctype.contains("text/event-stream") {
            for line in BufReader::new(resp.into_body().into_reader()).lines() {
                let line = line.map_err(|e| format!("stream terputus: {e}"))?;
                if let Some(v) = line.strip_prefix("data:").and_then(|d| serde_json::from_str::<Value>(d.trim()).ok())
                    && v["id"] == id
                {
                    return Ok(Some(v));
                }
            }
            return Err("stream selesai tanpa jawaban".into());
        }
        let v: Value = resp.body_mut().read_json().map_err(|e| format!("jawaban bukan JSON: {e}"))?;
        Ok(match v {
            Value::Array(items) => items.into_iter().find(|m| m["id"] == id),
            v => Some(v),
        })
    }

    fn request(&self, method: &str, params: Value, cancel: &AtomicBool) -> Result<Value, String> {
        if cancel.load(Ordering::Relaxed) {
            return Err("Dihentikan.".into());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let v = self.post(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}), Some(id))?;
        rpc_result(v.ok_or("tidak ada jawaban")?)
    }
}

enum Transport {
    Stdio(StdioT),
    Http(HttpT),
}

impl Transport {
    fn request(&self, method: &str, params: Value, cancel: &AtomicBool, timeout: Duration) -> Result<Value, String> {
        match self {
            Transport::Stdio(s) => s.request(method, params, cancel, timeout),
            Transport::Http(h) => h.request(method, params, cancel),
        }
    }

    fn notify(&self, method: &str, params: Value) {
        match self {
            Transport::Stdio(s) => s.notify(method, params),
            Transport::Http(h) => {
                let _ = h.post(&json!({"jsonrpc":"2.0","method":method,"params":params}), None);
            }
        }
    }
}

// ---------- connections ----------

#[derive(Clone, Debug)]
pub struct ToolInfo {
    /// `mcp__<server>__<tool>`: the name the model sees.
    pub full: String,
    pub server: String,
    pub name: String,
    pub description: String,
    pub schema: Value,
    /// Server says it does not change anything: runs without asking.
    pub read_only: bool,
}

/// Something a server offers to read (a file, a document, a record).
#[derive(Clone, Debug)]
pub struct ResourceInfo {
    pub server: String,
    pub uri: String,
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug)]
pub struct PromptArg {
    pub name: String,
    pub required: bool,
}

/// A prompt template of a server; it becomes the slash command `/<full>`.
#[derive(Clone, Debug)]
pub struct PromptInfo {
    /// `mcp__<server>__<prompt>`
    pub full: String,
    pub server: String,
    pub name: String,
    pub description: String,
    pub args: Vec<PromptArg>,
}

struct Conn {
    transport: Transport,
    tools: Vec<ToolInfo>,
    resources: Vec<ResourceInfo>,
    prompts: Vec<PromptInfo>,
    /// What the server says about how to use it (`instructions` of the initialize answer).
    instructions: String,
}

impl Conn {
    fn dead(&self) -> bool {
        matches!(&self.transport, Transport::Stdio(s) if s.dead.load(Ordering::Relaxed))
    }
}

type Shared = Arc<Result<Conn, String>>;

static HUB: LazyLock<Mutex<HashMap<String, Shared>>> = LazyLock::new(Default::default);

fn clean(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

/// Tool names must match `[a-zA-Z0-9_-]{1,64}` on the Anthropic API.
fn full_name(server: &str, tool: &str) -> String {
    format!("mcp__{}__{}", clean(server), clean(tool)).chars().take(64).collect()
}

fn hub_id(cfg: &Cfg, workdir: &Path) -> String {
    format!("{}|{}|{:?}", workdir.display(), cfg.name, cfg.spec)
}

fn connect(cfg: &Cfg, workdir: &Path, cancel: &AtomicBool) -> Result<Conn, String> {
    let transport = match &cfg.spec {
        Spec::Stdio { command, args, env } => {
            let cwd = if workdir.as_os_str().is_empty() { std::env::current_dir().unwrap_or_default() } else { workdir.to_path_buf() };
            Transport::Stdio(StdioT::spawn(command, args, env, &cwd)?)
        }
        Spec::Http { url, headers } => Transport::Http(HttpT::new(url, headers)),
    };
    let init = transport.request(
        "initialize",
        json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"kodagen","version":env!("CARGO_PKG_VERSION")}}),
        cancel,
        CONNECT_TIMEOUT,
    )?;
    if let (Transport::Http(h), Some(v)) = (&transport, init["protocolVersion"].as_str()) {
        *h.version.lock().unwrap() = v.to_string();
    }
    transport.notify("notifications/initialized", json!({}));
    let mut tools = vec![];
    for t in list_all(&transport, "tools/list", "tools", cancel)? {
        let Some(name) = t["name"].as_str() else { continue };
        let mut schema = t["inputSchema"].clone();
        if !schema.is_object() {
            schema = json!({});
        }
        schema["type"] = json!("object");
        tools.push(ToolInfo {
            full: full_name(&cfg.name, name),
            server: cfg.name.clone(),
            name: name.to_string(),
            description: t["description"].as_str().unwrap_or("").to_string(),
            schema,
            read_only: t["annotations"]["readOnlyHint"].as_bool().unwrap_or(false),
        });
    }
    // Resources and prompts are optional extras: a server that fails to list them still works for tools.
    let caps = &init["capabilities"];
    let text = |v: &Value, k: &str| v[k].as_str().unwrap_or("").to_string();
    let resources = if caps["resources"].is_object() {
        list_all(&transport, "resources/list", "resources", cancel)
            .unwrap_or_default()
            .iter()
            .filter(|r| r["uri"].is_string())
            .map(|r| ResourceInfo { server: cfg.name.clone(), uri: text(r, "uri"), name: text(r, "name"), description: text(r, "description") })
            .collect()
    } else {
        vec![]
    };
    let prompts = if caps["prompts"].is_object() {
        list_all(&transport, "prompts/list", "prompts", cancel)
            .unwrap_or_default()
            .iter()
            .filter(|p| p["name"].is_string())
            .map(|p| PromptInfo {
                full: full_name(&cfg.name, p["name"].as_str().unwrap_or("")),
                server: cfg.name.clone(),
                name: text(p, "name"),
                description: text(p, "description"),
                args: p["arguments"].as_array().into_iter().flatten().map(|a| PromptArg { name: text(a, "name"), required: a["required"].as_bool().unwrap_or(false) }).collect(),
            })
            .collect()
    } else {
        vec![]
    };
    let instructions = init["instructions"].as_str().unwrap_or("").trim().to_string();
    Ok(Conn { transport, tools, resources, prompts, instructions })
}

/// All items of a paginated `*/list` call (`key` names the array in the result); at most 500.
fn list_all(transport: &Transport, method: &str, key: &str, cancel: &AtomicBool) -> Result<Vec<Value>, String> {
    let mut items: Vec<Value> = vec![];
    let mut cursor: Option<String> = None;
    loop {
        let params = cursor.as_ref().map_or(json!({}), |c| json!({"cursor": c}));
        let page = transport.request(method, params, cancel, CONNECT_TIMEOUT)?;
        items.extend(page[key].as_array().cloned().unwrap_or_default());
        cursor = page["nextCursor"].as_str().filter(|c| !c.is_empty()).map(String::from);
        if cursor.is_none() || items.len() >= 500 {
            return Ok(items);
        }
    }
}

/// The cached connection for `cfg`, connecting first if needed. The flag is true when it was just made.
fn connection(cfg: &Cfg, workdir: &Path, cancel: &AtomicBool) -> (Shared, bool) {
    let id = hub_id(cfg, workdir);
    let cached = HUB.lock().unwrap().get(&id).cloned();
    if let Some(c) = cached
        && !matches!(&*c, Ok(c) if c.dead())
    {
        return (c, false);
    }
    let conn = Arc::new(connect(cfg, workdir, cancel));
    // A connect aborted by the Stop button is not a real failure; don't remember it.
    if !(conn.is_err() && cancel.load(Ordering::Relaxed)) {
        HUB.lock().unwrap().insert(id, conn.clone());
    }
    (conn, true)
}

fn enabled(workdir: &Path, disabled: &[String]) -> Vec<Cfg> {
    configs(workdir).into_iter().filter(|c| !disabled.contains(&c.key())).collect()
}

/// Connects every enabled server in parallel.
fn connect_all(workdir: &Path, disabled: &[String], cancel: &AtomicBool) -> Vec<(Cfg, Shared, bool)> {
    let cfgs = enabled(workdir, disabled);
    std::thread::scope(|s| {
        let handles: Vec<_> = cfgs.iter().map(|cfg| s.spawn(move || connection(cfg, workdir, cancel))).collect();
        cfgs.iter().cloned().zip(handles).filter_map(|(cfg, h)| h.join().ok().map(|(c, fresh)| (cfg, c, fresh))).collect()
    })
}

/// Connects the servers before a run; returns a warning for each one that newly failed.
pub fn prepare(workdir: &Path, disabled: &[String], cancel: &AtomicBool) -> Vec<String> {
    connect_all(workdir, disabled, cancel)
        .into_iter()
        .filter_map(|(cfg, conn, fresh)| match &*conn {
            Err(e) if fresh => Some(crate::trf!("MCP '{}' gagal: {e}", "MCP '{}' failed: {e}", cfg.name)),
            _ => None,
        })
        .collect()
}

/// Per server: (tools, resources, prompts) counts, or why it failed. Connects what is not connected yet.
pub fn status(workdir: &Path, disabled: &[String], cancel: &AtomicBool) -> Vec<(String, Result<(usize, usize, usize), String>)> {
    connect_all(workdir, disabled, cancel)
        .into_iter()
        .map(|(cfg, c, _)| (cfg.name, c.as_ref().as_ref().map(|c| (c.tools.len(), c.resources.len(), c.prompts.len())).map_err(|e| e.clone())))
        .collect()
}

/// The live connections of the enabled servers (does not connect).
fn live(workdir: &Path, disabled: &[String]) -> Vec<Shared> {
    let hub = HUB.lock().unwrap();
    enabled(workdir, disabled)
        .iter()
        .filter_map(|cfg| hub.get(&hub_id(cfg, workdir)).cloned())
        .filter(|c| matches!(&**c, Ok(c) if !c.dead()))
        .collect()
}

/// Tools of the connected, enabled servers (does not connect).
pub fn tools(workdir: &Path, disabled: &[String]) -> Vec<ToolInfo> {
    live(workdir, disabled).iter().filter_map(|c| c.as_ref().as_ref().ok()).flat_map(|c| c.tools.clone()).collect()
}

/// Resources of the connected, enabled servers.
pub fn resources(workdir: &Path, disabled: &[String]) -> Vec<ResourceInfo> {
    live(workdir, disabled).iter().filter_map(|c| c.as_ref().as_ref().ok()).flat_map(|c| c.resources.clone()).collect()
}

/// Prompts of the connected, enabled servers.
pub fn prompts(workdir: &Path, disabled: &[String]) -> Vec<PromptInfo> {
    live(workdir, disabled).iter().filter_map(|c| c.as_ref().as_ref().ok()).flat_map(|c| c.prompts.clone()).collect()
}

/// (server, instructions) of the connected, enabled servers that have any.
pub fn instructions(workdir: &Path, disabled: &[String]) -> Vec<(String, String)> {
    let hub = HUB.lock().unwrap();
    enabled(workdir, disabled)
        .iter()
        .filter_map(|cfg| {
            let c = hub.get(&hub_id(cfg, workdir))?;
            let c = c.as_ref().as_ref().ok().filter(|c| !c.dead() && !c.instructions.is_empty())?;
            Some((cfg.name.clone(), c.instructions.clone()))
        })
        .collect()
}

// ---------- automatic project index ----------
// A server with an `index_repository` tool (codebase-memory-mcp) gets the project indexed before a prompt runs:
// once per project, again only after the agent changed files, or when the index is old. The model is told
// the index's project name so it can use the graph tools straight away.

/// Settings key that turns the automatic indexing off.
pub const AUTO_OFF: &str = "mcp-auto";
const REINDEX_AFTER: Duration = Duration::from_secs(600);

struct Indexed {
    /// Empty when the last attempt failed (retried after `REINDEX_AFTER`).
    project: String,
    at: Instant,
    dirty: bool,
}

static INDEXED: LazyLock<Mutex<HashMap<PathBuf, Indexed>>> = LazyLock::new(Default::default);

/// Indexes the project if needed. None = nothing to do; Some(Ok(info)) = indexed; Some(Err) = failed.
pub fn auto_index(workdir: &Path, disabled: &[String], cancel: &AtomicBool) -> Option<Result<String, String>> {
    if disabled.iter().any(|d| d == AUTO_OFF) {
        return None;
    }
    let tool = tools(workdir, disabled).into_iter().find(|t| t.name == "index_repository")?;
    if INDEXED.lock().unwrap().get(workdir).is_some_and(|i| !i.dirty && i.at.elapsed() < REINDEX_AFTER) {
        return None;
    }
    let start = Instant::now();
    let res = call(workdir, disabled, &tool.full, &json!({"repo_path": workdir.to_string_lossy(), "mode": "fast"}), cancel);
    let project = res.as_ref().ok().and_then(|t| serde_json::from_str::<Value>(t).ok()).and_then(|v| v["project"].as_str().map(String::from)).unwrap_or_default();
    INDEXED.lock().unwrap().insert(workdir.to_path_buf(), Indexed { project: project.clone(), at: Instant::now(), dirty: false });
    Some(res.map(|_| format!("{project} ({:.1}s)", start.elapsed().as_secs_f32())))
}

/// The agent changed files: the next prompt indexes again.
pub fn mark_dirty(workdir: &Path) {
    if let Some(i) = INDEXED.lock().unwrap().get_mut(workdir) {
        i.dirty = true;
    }
}

/// Name of the project's index, once it has been indexed.
pub fn indexed_project(workdir: &Path) -> Option<String> {
    INDEXED.lock().unwrap().get(workdir).map(|i| i.project.clone()).filter(|p| !p.is_empty())
}

/// Text of an MCP content block (or a list of them).
fn content_text(c: &Value) -> String {
    match c {
        Value::Array(a) => a.iter().map(content_text).collect::<Vec<_>>().join("\n"),
        c => match c["type"].as_str() {
            Some("text") => c["text"].as_str().unwrap_or("").to_string(),
            Some("resource") => c["resource"]["text"].as_str().unwrap_or("").to_string(),
            Some(t) => format!("[{t} tidak ditampilkan]"),
            None => String::new(),
        },
    }
}

fn connection_of(workdir: &Path, disabled: &[String], server: &str) -> Result<Shared, String> {
    let cfg = enabled(workdir, disabled).into_iter().find(|c| c.name == server).ok_or(format!("server MCP '{server}' tidak ada atau nonaktif"))?;
    let conn = HUB.lock().unwrap().get(&hub_id(&cfg, workdir)).cloned().ok_or(format!("server MCP '{server}' belum terhubung"))?;
    match &*conn {
        Ok(c) if !c.dead() => Ok(conn),
        Ok(_) => Err(format!("server MCP '{server}' berhenti")),
        Err(e) => Err(format!("server MCP '{server}' tidak terhubung: {e}")),
    }
}

/// Reads one resource (`resources/read`); text is returned as is, binary content is only mentioned.
pub fn read_resource(workdir: &Path, disabled: &[String], server: &str, uri: &str, cancel: &AtomicBool) -> Result<String, String> {
    let conn = connection_of(workdir, disabled, server)?;
    let Ok(c) = &*conn else { unreachable!() };
    let res = c.transport.request("resources/read", json!({"uri": uri}), cancel, CALL_TIMEOUT)?;
    let parts: Vec<String> = res["contents"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|x| x["text"].as_str().map_or_else(|| format!("[biner {} tidak ditampilkan]", x["mimeType"].as_str().unwrap_or("")), String::from))
        .collect();
    Ok(if parts.is_empty() { "(kosong)".into() } else { parts.join("\n") })
}

/// Runs `prompts/get` for the slash command `/<full>` and returns the prompt text to send to the model.
/// `raw` are the typed arguments: positional (quotes group words); a prompt with a single argument takes the whole text.
pub fn get_prompt(workdir: &Path, disabled: &[String], full: &str, raw: &str) -> Result<String, String> {
    let info = prompts(workdir, disabled).into_iter().find(|p| p.full == full).ok_or(format!("prompt MCP '{full}' tidak ada"))?;
    let values = if info.args.len() == 1 && !raw.trim().is_empty() { vec![raw.trim().to_string()] } else { split_args(raw) };
    let mut arguments = serde_json::Map::new();
    for (i, a) in info.args.iter().enumerate() {
        match values.get(i) {
            Some(v) => {
                arguments.insert(a.name.clone(), json!(v));
            }
            None if a.required => {
                let usage: Vec<String> = info.args.iter().map(|a| if a.required { format!("<{}>", a.name) } else { format!("[{}]", a.name) }).collect();
                return Err(format!("argumen '{}' wajib. Pakai: /{full} {}", a.name, usage.join(" ")));
            }
            None => {}
        }
    }
    let conn = connection_of(workdir, disabled, &info.server)?;
    let Ok(c) = &*conn else { unreachable!() };
    let res = c.transport.request("prompts/get", json!({"name": info.name, "arguments": arguments}), &AtomicBool::new(false), Duration::from_secs(20))?;
    let text: Vec<String> = res["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            let t = content_text(&m["content"]);
            if m["role"] == "assistant" { format!("[assistant]: {t}") } else { t }
        })
        .collect();
    if text.iter().all(|t| t.trim().is_empty()) { Err("prompt kosong".into()) } else { Ok(text.join("\n\n")) }
}

/// Forgets (and so stops) all servers; the next run connects again.
pub fn reset() {
    HUB.lock().unwrap().clear();
}

/// Text of a `tools/call` result; an `isError` result becomes Err so the model sees it failed.
fn format_result(res: &Value) -> Result<String, String> {
    let mut parts: Vec<String> = vec![];
    for c in res["content"].as_array().into_iter().flatten() {
        parts.push(match c["type"].as_str() {
            Some("text") => c["text"].as_str().unwrap_or("").to_string(),
            Some("resource") => c["resource"]["text"].as_str().map_or_else(|| format!("[resource {}]", c["resource"]["uri"].as_str().unwrap_or("")), String::from),
            Some(t) => format!("[{t} tidak ditampilkan]"),
            None => continue,
        });
    }
    if parts.is_empty() && !res["structuredContent"].is_null() {
        parts.push(res["structuredContent"].to_string());
    }
    let text = if parts.is_empty() { "(kosong)".to_string() } else { parts.join("\n") };
    if res["isError"].as_bool().unwrap_or(false) { Err(text) } else { Ok(text) }
}

pub fn call(workdir: &Path, disabled: &[String], full: &str, args: &Value, cancel: &AtomicBool) -> Result<String, String> {
    let found = tools(workdir, disabled).into_iter().find(|t| t.full == full);
    let conn = found.as_ref().and_then(|t| {
        let cfg = enabled(workdir, disabled).into_iter().find(|c| c.name == t.server)?;
        HUB.lock().unwrap().get(&hub_id(&cfg, workdir)).cloned()
    });
    let (Some(t), Some(conn)) = (found, conn) else {
        return Err(format!("tool MCP '{full}' tidak tersedia (server mati atau dinonaktifkan)"));
    };
    let Ok(c) = &*conn else { return Err("server MCP tidak terhubung".into()) };
    let arguments = if args.is_object() { args.clone() } else { json!({}) };
    format_result(&c.transport.request("tools/call", json!({"name": t.name, "arguments": arguments}), cancel, CALL_TIMEOUT)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn config_parsing_and_editing() {
        let dir = std::env::temp_dir().join("kodagen_mcp_cfg_test");
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join(".kodagen/mcp.json");
        add(&file, "fs", r#"npx -y @mcp/server-filesystem "/my dir""#).unwrap();
        add(&file, "web", "https://example.com/mcp").unwrap();
        assert!(add(&file, "bad name", "x").is_err() && add(&file, "x", "  ").is_err());
        std::fs::write(dir.join(".mcp.json"), r#"{"mcpServers":{"web":{"command":"override"},"env":{"command":"x","env":{"K":"${KODAGEN_TEST_NOPE}v"}}}}"#).unwrap();
        let cfgs: Vec<_> = configs(&dir).into_iter().filter(|c| !c.global).collect();
        let by = |n: &str| cfgs.iter().find(|c| c.name == n).unwrap().spec.clone();
        assert_eq!(by("fs"), Spec::Stdio { command: "npx".into(), args: vec!["-y".into(), "@mcp/server-filesystem".into(), "/my dir".into()], env: vec![] });
        assert_eq!(by("web"), Spec::Http { url: "https://example.com/mcp".into(), headers: vec![] }); // .kodagen/mcp.json is read after .mcp.json
        assert_eq!(by("env"), Spec::Stdio { command: "x".into(), args: vec![], env: vec![("K".into(), "v".into())] });
        remove(&file, "web").unwrap();
        assert!(!configs(&dir).iter().any(|c| c.name == "web" && c.file == file));
        assert_eq!(full_name("my server", "do.it"), "mcp__my_server__do_it");
        assert!(full_name(&"a".repeat(80), "b").len() <= 64);
    }

    #[test]
    fn formats_tool_results() {
        let ok = json!({"content":[{"type":"text","text":"a"},{"type":"image","data":"x"},{"type":"resource","resource":{"uri":"file:///x","text":"body"}}]});
        assert_eq!(format_result(&ok).unwrap(), "a\n[image tidak ditampilkan]\nbody");
        assert_eq!(format_result(&json!({"isError":true,"content":[{"type":"text","text":"boom"}]})), Err("boom".into()));
        assert_eq!(format_result(&json!({})).unwrap(), "(kosong)");
    }

    const FAKE_SERVER: &str = r#"
import sys, json
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        continue
    r = None
    if m["method"] == "initialize":
        r = {"protocolVersion": "2025-03-26", "capabilities": {"tools": {}, "resources": {}, "prompts": {}}, "serverInfo": {"name": "fake", "version": "1"}, "instructions": "Use the graph first."}
    elif m["method"] == "tools/list":
        r = {"tools": [{"name": "echo", "description": "Echo", "inputSchema": {"properties": {"text": {"type": "string"}}}, "annotations": {"readOnlyHint": True}},
                       {"name": "write.it", "inputSchema": {"type": "object"}},
                       {"name": "index_repository", "inputSchema": {"type": "object"}}]}
    elif m["method"] == "resources/list":
        r = {"resources": [{"uri": "mem://notes", "name": "notes", "description": "My notes"}]}
    elif m["method"] == "resources/read":
        r = {"contents": [{"uri": m["params"]["uri"], "text": "contents of " + m["params"]["uri"]}]}
    elif m["method"] == "prompts/list":
        r = {"prompts": [{"name": "review.code", "description": "Review", "arguments": [{"name": "file", "required": True}]}]}
    elif m["method"] == "prompts/get":
        r = {"messages": [{"role": "user", "content": {"type": "text", "text": "Please review " + m["params"]["arguments"]["file"]}}]}
    elif m["method"] == "tools/call" and m["params"]["name"] == "index_repository":
        r = {"content": [{"type": "text", "text": json.dumps({"project": "proj-" + m["params"]["arguments"]["repo_path"].split("/")[-1], "mode": m["params"]["arguments"]["mode"]})}]}
    elif m["method"] == "tools/call":
        r = {"content": [{"type": "text", "text": "echo: " + m["params"]["arguments"].get("text", "")}]}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#;

    #[test]
    fn stdio_server_end_to_end() {
        if Command::new("python3").arg("--version").output().is_err() {
            return; // no python here
        }
        let dir = std::env::temp_dir().join("kodagen_mcp_stdio_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("fake.py"), FAKE_SERVER).unwrap();
        std::fs::write(dir.join(".mcp.json"), r#"{"mcpServers":{"fake":{"command":"python3","args":["fake.py"]},"nope":{"command":"definitely-not-a-command"}}}"#).unwrap();
        let no = AtomicBool::new(false);

        let warnings = prepare(&dir, &[], &no);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("'nope'"));
        assert!(prepare(&dir, &[], &no).is_empty()); // failure is reported once

        let tools = tools(&dir, &[]);
        let names: Vec<_> = tools.iter().map(|t| t.full.as_str()).collect();
        assert_eq!(names, ["mcp__fake__echo", "mcp__fake__write_it", "mcp__fake__index_repository"]);
        assert!(tools[0].read_only && !tools[1].read_only);
        assert_eq!(tools[0].schema["type"], "object");

        assert_eq!(call(&dir, &[], "mcp__fake__echo", &json!({"text":"hi"}), &no).unwrap(), "echo: hi");
        assert!(call(&dir, &["mcp:fake".into()], "mcp__fake__echo", &json!({}), &no).is_err()); // disabled
        let st = status(&dir, &[], &no);
        assert_eq!(st.iter().find(|s| s.0 == "fake").unwrap().1, Ok((3, 1, 1)));

        // Server instructions, and the automatic project index (once, then again after a change).
        assert_eq!(instructions(&dir, &[]), [("fake".to_string(), "Use the graph first.".to_string())]);
        let off = [AUTO_OFF.to_string()];
        assert!(auto_index(&dir, &off, &no).is_none());
        let first = auto_index(&dir, &[], &no).unwrap().unwrap();
        assert!(first.starts_with("proj-kodagen_mcp_stdio_test "), "{first}");
        assert_eq!(indexed_project(&dir).as_deref(), Some("proj-kodagen_mcp_stdio_test"));
        assert!(auto_index(&dir, &[], &no).is_none()); // still fresh
        mark_dirty(&dir);
        assert!(auto_index(&dir, &[], &no).is_some()); // changed files: indexed again

        // Resources and prompts.
        assert_eq!(resources(&dir, &[])[0].uri, "mem://notes");
        assert_eq!(read_resource(&dir, &[], "fake", "mem://notes", &no).unwrap(), "contents of mem://notes");
        assert!(read_resource(&dir, &[], "ghost", "x", &no).is_err());
        let p = prompts(&dir, &[]);
        assert_eq!((p[0].full.as_str(), p[0].args[0].required), ("mcp__fake__review_code", true));
        assert_eq!(get_prompt(&dir, &[], "mcp__fake__review_code", "src/main.rs").unwrap(), "Please review src/main.rs");
        assert!(get_prompt(&dir, &[], "mcp__fake__review_code", "").unwrap_err().contains("wajib"));
        assert!(st.iter().find(|s| s.0 == "nope").unwrap().1.is_err());
    }

    /// Tiny HTTP MCP server: JSON answers, SSE answer for tools/call, session id required after initialize.
    fn http_server() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = vec![];
                let mut byte = [0u8; 1];
                while !buf.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    buf.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&buf).to_lowercase();
                let len: usize = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
                let mut body = vec![0u8; len];
                stream.read_exact(&mut body).unwrap();
                let m: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
                let has_session = head.contains("mcp-session-id: s1");
                let (ctype, payload) = if m["id"].is_null() {
                    ("text/plain", String::new())
                } else {
                    let result = match m["method"].as_str().unwrap_or("") {
                        "initialize" => json!({"protocolVersion":"2025-03-26","capabilities":{}}),
                        "tools/list" => json!({"tools":[{"name":"ping","inputSchema":{"type":"object"}}]}),
                        _ => json!({"content":[{"type":"text","text":format!("pong session={has_session}")}]}),
                    };
                    let msg = json!({"jsonrpc":"2.0","id":m["id"],"result":result});
                    if m["method"] == "tools/call" {
                        ("text/event-stream", format!("event: message\ndata: {msg}\n\n"))
                    } else {
                        ("application/json", msg.to_string())
                    }
                };
                let status = if m["id"].is_null() { "202 Accepted" } else { "200 OK" };
                let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nMcp-Session-Id: s1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len());
            }
        });
        url
    }

    #[test]
    fn http_server_end_to_end() {
        let url = http_server();
        let dir = std::env::temp_dir().join("kodagen_mcp_http_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".mcp.json"), format!(r#"{{"mcpServers":{{"remote":{{"url":"{url}"}}}}}}"#)).unwrap();
        let no = AtomicBool::new(false);
        assert!(prepare(&dir, &[], &no).is_empty());
        assert_eq!(tools(&dir, &[])[0].full, "mcp__remote__ping");
        assert_eq!(call(&dir, &[], "mcp__remote__ping", &json!({}), &no).unwrap(), "pong session=true");
    }
}
