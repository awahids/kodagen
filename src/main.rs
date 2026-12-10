#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")] // no console window on Windows release builds
mod agent;
mod attach;
mod ext;
mod i18n;
mod mcp;
mod mention;
mod perm;
mod search;
mod update;

use agent::{Approval, Event, Msg, Provider, Usage};
use i18n::tr;
use eframe::egui;
use egui_phosphor::regular as ph;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};

#[derive(Serialize, Deserialize)]
struct Settings {
    providers: Vec<Provider>,
    selected: usize,
    workdir: String,
    auto_approve: bool,
    // `default` keeps settings saved by older versions loadable.
    #[serde(default)]
    recent_dirs: Vec<String>,
    /// Turned-off skills/agents ("skill:name" / "agent:name").
    #[serde(default)]
    disabled: Vec<String>,
    #[serde(default)]
    no_update_check: bool,
    /// Project folders shown in the sidebar, in order.
    #[serde(default)]
    projects: Vec<String>,
    /// Projects whose session list is unfolded.
    #[serde(default)]
    expanded: Vec<String>,
    /// Sidebar shown in full (false = narrow icon rail).
    #[serde(default = "yes")]
    sidebar_open: bool,
    /// Light theme (false = dark).
    #[serde(default)]
    light: bool,
    /// English UI (false = Indonesian).
    #[serde(default)]
    english: bool,
    /// Whole-UI zoom factor (font size included).
    #[serde(default = "one")]
    ui_scale: f32,
    /// Show the model's reasoning ("Berpikir") blocks in the chat (off by default).
    #[serde(default)]
    show_thinking: bool,
}

fn yes() -> bool {
    true
}

fn one() -> f32 {
    1.0
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            providers: agent::default_providers(),
            selected: 0,
            workdir: std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default(),
            auto_approve: false,
            recent_dirs: vec![],
            disabled: vec![],
            no_update_check: false,
            projects: vec![],
            expanded: vec![],
            sidebar_open: true,
            light: false,
            english: false,
            ui_scale: 1.0,
            show_thinking: false,
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Line {
    User(String),
    Assistant(String),
    Tool(String),
    Output(String),
    /// Only in sessions saved by older versions; no longer shown or created (diffs are only in the approval card).
    Diff(String),
    Error(String),
    /// The model's reasoning (extended thinking); shown folded.
    Thinking(String),
    /// Local note (slash command output); never sent to the model.
    Notice(String),
}

/// One saved conversation: `<data dir>/sessions/<id>.json`.
#[derive(Serialize, Deserialize)]
struct Session {
    id: u64,
    title: String,
    workdir: String,
    #[serde(default)]
    extra_dirs: Vec<String>,
    history: Vec<Msg>,
    log: Vec<Line>,
    #[serde(default)]
    tokens: Usage,
    #[serde(default)]
    context: u64,
    #[serde(default)]
    plan: bool,
}

/// Saved session as listed in the sidebar.
struct SessionInfo {
    id: u64,
    title: String,
    workdir: String,
}

/// Folder paths compare equal regardless of a trailing separator.
fn same_dir(a: &str, b: &str) -> bool {
    a.trim_end_matches(['/', '\\']) == b.trim_end_matches(['/', '\\'])
}

fn dir_name(d: &str) -> String {
    std::path::Path::new(d).file_name().map_or(d.to_string(), |n| n.to_string_lossy().to_string())
}

fn sessions_dir() -> Option<PathBuf> {
    eframe::storage_dir("Kodagen").map(|d| d.join("sessions"))
}

/// Newest first.
// ponytail: parses every session file at startup; fine for hundreds, add an index file if it grows to thousands.
fn list_sessions() -> Vec<SessionInfo> {
    let Some(dir) = sessions_dir() else { return vec![] };
    let mut out: Vec<SessionInfo> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| serde_json::from_slice::<Session>(&std::fs::read(e.path()).ok()?).ok())
        .map(|s| SessionInfo { id: s.id, title: s.title, workdir: s.workdir })
        .collect();
    out.sort_by_key(|s| std::cmp::Reverse(s.id));
    out
}

struct Pending {
    question: String,
    diff: Option<String>,
    /// Rule the "always allow" button would save.
    rule: Option<String>,
    tx: Sender<Approval>,
}

/// One open chat tab: its own agent thread, folder, input and pending approval.
/// Tabs in the background keep running; `poll_all` drains every tab each frame.
#[derive(Default)]
struct Chat {
    /// Saved-session id, set on first save.
    id: Option<u64>,
    title: String,
    workdir: String,
    extra_dirs: Vec<String>,
    history: Vec<Msg>,
    log: Vec<Line>,
    input: String,
    rx: Option<Receiver<Event>>,
    confirm: Option<Pending>,
    /// Stop button: shared with the agent thread of the current run.
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Tokens used by this conversation so far, and the size of the last request (= current context).
    tokens: Usage,
    context: u64,
    /// Plan mode: the agent only reads and proposes a plan.
    plan: bool,
    /// Images waiting to be sent with the next message.
    attachments: Vec<attach::Attachment>,
    /// The last run ended with an error (shown as a red dot in the sidebar until the next message).
    failed: bool,
}

impl Chat {
    fn new(workdir: String) -> Self {
        Self { workdir, ..Default::default() }
    }

    fn busy(&self) -> bool {
        self.rx.is_some()
    }

    fn is_blank(&self) -> bool {
        self.log.is_empty() && !self.busy()
    }

    fn title(&self) -> &str {
        if self.title.is_empty() { "Percakapan baru" } else { &self.title }
    }

    /// Drains agent events. Returns true when the agent finished (session saved).
    fn poll(&mut self) -> bool {
        let Some(rx) = &self.rx else { return false };
        let mut done = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                Event::TextDelta(t) => match self.log.last_mut() {
                    Some(Line::Assistant(s)) => s.push_str(&t),
                    _ => self.log.push(Line::Assistant(t)),
                },
                Event::ToolCall(t) => self.log.push(Line::Tool(t)),
                Event::ToolOutput(t) => self.log.push(Line::Output(t)),
                Event::Thinking(t) => match self.log.last_mut() {
                    Some(Line::Thinking(s)) => s.push_str(&t),
                    _ => self.log.push(Line::Thinking(t)),
                },
                Event::Error(e) => {
                    // A Stop is not a failure.
                    if !e.ends_with("Dihentikan.") {
                        self.failed = true;
                    }
                    self.log.push(Line::Error(e));
                }
                Event::Notice(t) => self.log.push(Line::Notice(t)),
                Event::Usage(u, main) => {
                    self.tokens.input += u.input;
                    self.tokens.output += u.output;
                    self.tokens.cache_read += u.cache_read;
                    self.tokens.cache_write += u.cache_write;
                    if main && u.input > 0 {
                        self.context = u.input;
                    }
                }
                Event::Confirm(question, diff, rule, tx) => self.confirm = Some(Pending { question, diff, rule, tx }),
                Event::History(h) => self.history = h,
                Event::Done => done = true,
            }
        }
        if done {
            self.rx = None;
            self.confirm = None;
            self.save();
        }
        done
    }

    fn save(&mut self) {
        let Some(dir) = sessions_dir() else { return };
        let Some(first) = self.history.first().and_then(Msg::user_text) else { return };
        if self.title.is_empty() {
            self.title = first.lines().next().unwrap_or("").chars().take(60).collect();
        }
        let id = *self.id.get_or_insert_with(|| {
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
        });
        let s = Session {
            id,
            title: self.title.clone(),
            workdir: self.workdir.clone(),
            extra_dirs: self.extra_dirs.clone(),
            history: std::mem::take(&mut self.history),
            log: std::mem::take(&mut self.log),
            tokens: self.tokens,
            context: self.context,
            plan: self.plan,
        };
        let res = std::fs::create_dir_all(&dir)
            .and_then(|_| std::fs::write(dir.join(format!("{id}.json")), serde_json::to_vec(&s).unwrap_or_default()));
        (self.history, self.log) = (s.history, s.log);
        if let Err(e) = res {
            self.log.push(Line::Error(format!("Gagal menyimpan riwayat: {e}")));
        }
    }

    fn load(id: u64) -> Option<Chat> {
        let b = std::fs::read(sessions_dir()?.join(format!("{id}.json"))).ok()?;
        let s: Session = serde_json::from_slice(&b).ok()?;
        Some(Chat { id: Some(s.id), title: s.title, workdir: s.workdir, extra_dirs: s.extra_dirs, history: s.history, log: s.log, tokens: s.tokens, context: s.context, plan: s.plan, ..Default::default() })
    }
}

/// One completion offered under the input box; `fill` replaces the whole input when picked.
struct Suggestion {
    fill: String,
    label: String,
    hint: String,
    desc: String,
}

enum Slash {
    /// Handled locally.
    Done,
    /// Send this prompt to the agent (the typed text is shown in the log).
    Prompt(String),
}

/// Built-in slash commands: (name, description, argument hint).
fn builtin_commands() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        ("help", tr("Daftar perintah", "List the commands"), ""),
        ("clear", tr("Mulai percakapan baru di folder ini", "Start a new conversation in this folder"), ""),
        ("compact", tr("Ringkas percakapan untuk menghemat konteks", "Summarize the conversation to save context"), tr("[fokus]", "[focus]")),
        ("cost", tr("Pemakaian token dan biaya sesi ini", "Token usage and cost of this session"), ""),
        ("model", tr("Lihat atau ganti model", "Show or change the model"), tr("[nama]", "[name]")),
        ("add-dir", tr("Tambah folder yang boleh diakses agent", "Add a folder the agent may access"), tr("<folder>", "<folder>")),
        ("plan", tr("Mode Plan: agent hanya membaca lalu menyusun rencana", "Plan mode: the agent only reads, then drafts a plan"), ""),
        ("permissions", tr("Aturan izin (allow/deny) project ini", "Permission rules (allow/deny) of this project"), "[allow|deny|rm] …"),
        ("think", tr("Extended thinking (Anthropic): jumlah token atau off", "Extended thinking (Anthropic): token budget or off"), "[token|off]"),
        ("mcp", tr("Kelola server MCP (tool tambahan)", "Manage MCP servers (extra tools)"), ""),
        ("init", tr("Buat KODAGEN.md untuk project ini", "Create KODAGEN.md for this project"), ""),
    ]
}

const INIT_PROMPT: &str = "Analyze this project (use list_dir, glob, grep and read key files such as the README and build config) \
and create a KODAGEN.md in the project root for future agent sessions. Include: what the project is, the exact commands to build/run/test, \
the main directories and architecture, and code conventions worth following. Keep it under 60 lines and factual (nothing you did not verify). \
If KODAGEN.md, AGENTS.md or CLAUDE.md already exists, improve it instead of starting over.";

/// 950 -> "950", 12_340 -> "12.3k", 1_200_000 -> "1.2M".
fn fmt_tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// Estimated USD cost; None while no price is set for the provider.
/// Prompt-cache reads cost 10% of the input price, cache writes 125% (Anthropic).
fn cost(p: &Provider, u: Usage) -> Option<f64> {
    let fresh = u.input.saturating_sub(u.cache_read + u.cache_write) as f64;
    let input = fresh + u.cache_write as f64 * 1.25 + u.cache_read as f64 * 0.1;
    (p.price_in > 0.0 || p.price_out > 0.0).then(|| input * p.price_in / 1e6 + u.output as f64 * p.price_out / 1e6)
}

struct App {
    s: Settings,
    chats: Vec<Chat>,
    active: usize,
    show_settings: bool,
    sessions: Vec<SessionInfo>,
    ext: ExtPanel,
    mcp: McpPanel,
    md: std::cell::RefCell<egui_commonmark::CommonMarkCache>,
    update: update::State,
    /// File list for `@` mentions.
    files: mention::FileIndex,
    /// Theme last applied, and zoom last seen (to tell settings changes from Ctrl+/- changes).
    applied_light: bool,
    zoom_seen: f32,
    /// A deleted session that can still be restored: (session id, when it was deleted).
    pending_delete: Option<(u64, std::time::Instant)>,
}

/// How long a deleted session can be restored with "Urungkan".
const UNDO_DELETE: std::time::Duration = std::time::Duration::from_secs(5);

/// State of the "Skill & Agent" window.
#[derive(Default)]
struct ExtPanel {
    open: bool,
    items: Vec<ext::Item>,
    source: String,
    global: bool,
    status: String,
    installing: Option<Receiver<Result<String, String>>>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut s: Settings = cc.storage.and_then(|st| eframe::get_value(st, "settings")).unwrap_or_default();
        if s.projects.is_empty() {
            // First start with projects: seed from the folders used before.
            s.projects = std::iter::once(s.workdir.clone())
                .chain(s.recent_dirs.iter().cloned())
                .filter(|d| std::path::Path::new(d).is_dir())
                .fold(vec![], |mut v, d| {
                    if !v.iter().any(|x| same_dir(x, &d)) {
                        v.push(d);
                    }
                    v
                });
        }
        i18n::set_en(s.english);
        setup_fonts(&cc.egui_ctx);
        apply_theme(&cc.egui_ctx, s.light);
        s.ui_scale = s.ui_scale.clamp(0.7, 1.8);
        cc.egui_ctx.set_zoom_factor(s.ui_scale);
        let mut update = update::State::default();
        update::cleanup_old_exe();
        if !s.no_update_check {
            update.check(&cc.egui_ctx, false);
        }
        let (s_light, s_scale) = (s.light, s.ui_scale);
        Self {
            chats: vec![Chat::new(s.workdir.clone())],
            active: 0,
            s,
            show_settings: false,
            sessions: list_sessions(),
            ext: ExtPanel { global: true, ..Default::default() },
            mcp: McpPanel { global: true, ..Default::default() },
            md: Default::default(),
            update,
            files: Default::default(),
            applied_light: s_light,
            zoom_seen: s_scale,
            pending_delete: None,
        }
    }

    fn chat(&mut self) -> &mut Chat {
        &mut self.chats[self.active]
    }

    /// Provider of the active tab if it is ready to use; otherwise logs why not.
    fn ready_provider(&mut self) -> Option<Provider> {
        let p = self.s.providers[self.s.selected].clone();
        if p.api_key.is_empty() && p.needs_key() {
            self.chat().log.push(Line::Error(trf!("API key untuk {} belum diisi (buka Pengaturan provider).", "No API key for {} yet (open Provider settings).", p.name)));
            return None;
        }
        Some(p)
    }

    fn send(&mut self, ctx: &egui::Context) {
        let c = &self.chats[self.active];
        let text = c.input.trim().to_string();
        if (text.is_empty() && c.attachments.is_empty()) || c.busy() {
            return;
        }
        let first = text.split_whitespace().next().unwrap_or("");
        // "/usr/bin/x ..." is a path, not a command.
        if first.starts_with('/') && !first[1..].contains('/') {
            match self.slash(ctx, &text) {
                Slash::Done => self.chat().input.clear(),
                Slash::Prompt(prompt) => self.send_prompt(ctx, text, prompt),
            }
        } else {
            self.send_prompt(ctx, text.clone(), text);
        }
    }

    /// Starts an agent run. `shown` is what the chat log displays, `prompt` what the model receives.
    fn send_prompt(&mut self, ctx: &egui::Context, shown: String, prompt: String) {
        let Some(p) = self.ready_provider() else { return };
        let (auto_approve, disabled) = (self.s.auto_approve, self.s.disabled.clone());
        let c = &mut self.chats[self.active];
        let workdir = PathBuf::from(&c.workdir);
        if !c.workdir.is_empty() && !workdir.is_dir() {
            c.log.push(Line::Error(tr("Working folder tidak ditemukan.", "Working folder not found.").into()));
            return;
        }
        let wd = c.workdir.clone();
        let extra_dirs: Vec<PathBuf> = c.extra_dirs.iter().filter(|_| !wd.is_empty()).filter_map(|d| PathBuf::from(d).canonicalize().ok()).filter(|d| d.is_dir()).collect();
        let root = if wd.is_empty() { workdir } else { workdir.canonicalize().unwrap_or(workdir) };
        c.input.clear();
        if c.title.is_empty() {
            c.title = shown.lines().next().unwrap_or("").chars().take(60).collect();
        }
        // @file mentions: the contents go to the model, the log keeps what was typed.
        let (prompt, mentioned) = if wd.is_empty() { (prompt, vec![]) } else { mention::expand(&root, &extra_dirs, &prompt) };
        let attachments = std::mem::take(&mut c.attachments);
        let mut shown = shown;
        if !attachments.is_empty() {
            let names: Vec<&str> = attachments.iter().map(|a| a.name.as_str()).collect();
            shown = format!("{shown}\n{} {}", ph::IMAGE, names.join(", ")).trim_start().to_string();
            if c.title.is_empty() {
                c.title = tr("Gambar", "Image").into();
            }
        }
        c.log.push(Line::User(shown));
        if !mentioned.is_empty() {
            c.log.push(Line::Notice(trf!("File dilampirkan: {}", "Attached files: {}", mentioned.join(", "))));
        }
        let images: Vec<agent::Image> = attachments.into_iter().map(|a| a.image).collect();
        c.history.push(if images.is_empty() { Msg::User(prompt) } else { Msg::UserImg { text: prompt, images } });
        c.cancel = Default::default();
        c.failed = false;
        let job = agent::Job {
            provider: p,
            workdir: root,
            extra_dirs,
            history: c.history.clone(),
            auto_approve,
            sub: false,
            disabled,
            agent_prompt: None,
            cancel: c.cancel.clone(),
            plan: c.plan,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        c.rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || agent::run(job, tx, move || ctx.request_repaint()));
        if !wd.is_empty() {
            self.add_project(wd);
        }
    }

    fn notice(&mut self, t: impl Into<String>) {
        self.chat().log.push(Line::Notice(t.into()));
    }

    /// (name, description, argument hint) of every slash command: built-in first, then custom ones.
    fn command_list(&self) -> Vec<(String, String, String)> {
        let wd = std::path::Path::new(&self.chats[self.active].workdir);
        let mut v: Vec<_> = builtin_commands().iter().map(|(n, d, a)| (n.to_string(), d.to_string(), a.to_string())).collect();
        for c in ext::commands(wd) {
            if !v.iter().any(|x| x.0 == c.name) {
                let d = if c.description.is_empty() { tr("Perintah kustom", "Custom command").to_string() } else { c.description };
                v.push((c.name, d, String::new()));
            }
        }
        // Prompts of connected MCP servers: /mcp__<server>__<prompt>.
        for p in mcp::prompts(wd, &self.s.disabled) {
            let hint: Vec<String> = p.args.iter().map(|a| if a.required { format!("<{}>", a.name) } else { format!("[{}]", a.name) }).collect();
            let d = if p.description.is_empty() { format!("MCP {}", p.server) } else { p.description };
            v.push((p.full, d, hint.join(" ")));
        }
        v
    }

    /// Runs a slash command typed in the input box (`text` starts with '/').
    fn slash(&mut self, ctx: &egui::Context, text: &str) -> Slash {
        let body = &text[1..];
        let (cmd, args) = match body.split_once(char::is_whitespace) {
            Some((c, a)) => (c, a.trim()),
            None => (body, ""),
        };
        let wd = self.chats[self.active].workdir.clone();
        match cmd {
            "help" => {
                let mut t = tr("Perintah:", "Commands:").to_string();
                for (n, d, a) in self.command_list() {
                    t.push_str(&format!("\n/{n} {a}  —  {d}"));
                }
                t.push_str(tr(
                    "\n\nTab melengkapi perintah. Perintah kustom: <project>/.kodagen/commands/<nama>.md atau ~/.kodagen/commands/<nama>.md ($ARGUMENTS diganti argumen).\nKetik @ untuk menyebut file, Ctrl+V menempel screenshot, Shift+Tab mengganti mode Plan.",
                    "\n\nTab completes a command. Custom commands: <project>/.kodagen/commands/<name>.md or ~/.kodagen/commands/<name>.md ($ARGUMENTS is replaced by the arguments).\nType @ to mention a file, Ctrl+V pastes a screenshot, Shift+Tab toggles Plan mode.",
                ));
                self.notice(t);
            }
            "clear" => {
                let c = self.chat();
                let (extra, plan) = (std::mem::take(&mut c.extra_dirs), c.plan);
                *c = Chat::new(wd);
                (c.extra_dirs, c.plan) = (extra, plan);
            }
            "compact" => self.compact(ctx, args),
            "plan" => self.toggle_plan(),
            "mcp" => {
                self.mcp.open = true;
                self.mcp_refresh(ctx, false);
            }
            "permissions" | "perm" => self.permissions_cmd(args),
            "think" => {
                let p = &mut self.s.providers[self.s.selected];
                let msg = match args {
                    "" => trf!("Thinking: {} token (0 = mati). Ubah dengan /think <token> atau /think off.", "Thinking: {} tokens (0 = off). Change it with /think <tokens> or /think off.", p.thinking_budget),
                    "off" | "0" => {
                        p.thinking_budget = 0;
                        tr("Thinking dimatikan.", "Thinking turned off.").to_string()
                    }
                    n => match n.parse::<u64>() {
                        Ok(b) => {
                            p.thinking_budget = b.clamp(1024, 60_000);
                            trf!("Thinking aktif: {} token.", "Thinking on: {} tokens.", p.thinking_budget)
                        }
                        Err(_) => tr("Pakai: /think <token> atau /think off", "Use: /think <tokens> or /think off").to_string(),
                    },
                };
                let note = if p.protocol != agent::Protocol::Anthropic { tr("\n(Hanya provider Anthropic yang memakai ini; model lain menampilkan reasoning jika servernya mengirim.)", "\n(Only Anthropic providers use this; other models show reasoning if the server sends it.)") } else { "" };
                self.notice(format!("{msg}{note}"));
            }
            "cost" | "usage" => {
                let p = &self.s.providers[self.s.selected];
                let c = &self.chats[self.active];
                let mut t = trf!("Token sesi ini: masuk {} · keluar {}", "Tokens this session: in {} · out {}", fmt_tokens(c.tokens.input), fmt_tokens(c.tokens.output));
                if c.tokens.cache_read + c.tokens.cache_write > 0 {
                    t.push_str(&trf!(
                        "\nCache prompt: dibaca {} ({}% dari masukan) · ditulis {}",
                        "\nPrompt cache: read {} ({}% of input) · written {}",
                        fmt_tokens(c.tokens.cache_read),
                        c.tokens.cache_read * 100 / c.tokens.input.max(1),
                        fmt_tokens(c.tokens.cache_write)
                    ));
                }
                if c.context > 0 {
                    t.push_str(&trf!(
                        "\nKonteks saat ini: {} / {} ({}%)",
                        "\nCurrent context: {} / {} ({}%)",
                        fmt_tokens(c.context),
                        fmt_tokens(p.context_window),
                        c.context * 100 / p.context_window.max(1)
                    ));
                }
                match cost(p, c.tokens) {
                    Some(x) => t.push_str(&trf!("\nBiaya ≈ ${x:.4} (harga {} di Pengaturan provider)", "\nCost ≈ ${x:.4} (prices of {} in Provider settings)", p.name)),
                    None => t.push_str(tr("\nBiaya: isi harga per 1M token di Pengaturan provider untuk melihat estimasi.", "\nCost: set the price per 1M tokens in Provider settings to see an estimate.")),
                }
                self.notice(t);
            }
            "model" => {
                if args.is_empty() {
                    let p = &self.s.providers[self.s.selected];
                    let t = trf!("Model sekarang: {} ({}). Ganti dengan /model <nama>.", "Current model: {} ({}). Change it with /model <name>.", p.model, p.name);
                    self.notice(t);
                } else {
                    self.s.providers[self.s.selected].model = args.to_string();
                    self.notice(trf!("Model diganti ke {args}.", "Model changed to {args}."));
                }
            }
            "add-dir" => {
                let raw = args.trim_matches(|c| c == '"' || c == '\'');
                if wd.is_empty() {
                    self.notice(tr("Chat saja tidak punya folder; buka project dulu.", "A chat-only session has no folder; open a project first."));
                } else if raw.is_empty() {
                    self.notice(tr("Pakai: /add-dir <folder>", "Use: /add-dir <folder>"));
                } else {
                    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from);
                    let path = match (raw.strip_prefix("~/"), home) {
                        (Some(rest), Some(h)) => h.join(rest),
                        _ => PathBuf::from(&wd).join(raw), // an absolute `raw` replaces the base
                    };
                    match path.canonicalize() {
                        Ok(d) if d.is_dir() => {
                            let d = d.display().to_string();
                            let c = self.chat();
                            if same_dir(&d, &c.workdir) || c.extra_dirs.iter().any(|x| same_dir(x, &d)) {
                                self.notice(trf!("{d} sudah termasuk.", "{d} is already included."));
                            } else {
                                c.extra_dirs.push(d.clone());
                                self.notice(trf!("Folder tambahan: {d}", "Extra folder: {d}"));
                            }
                        }
                        _ => self.notice(trf!("Bukan folder: {raw}", "Not a folder: {raw}")),
                    }
                }
            }
            "init" => {
                if wd.is_empty() {
                    self.notice(tr("/init butuh project: buka folder dulu.", "/init needs a project: open a folder first."));
                } else {
                    return Slash::Prompt(INIT_PROMPT.into());
                }
            }
            name if name.starts_with("mcp__") => match mcp::get_prompt(std::path::Path::new(&wd), &self.s.disabled, name, args) {
                Ok(prompt) => return Slash::Prompt(prompt),
                Err(e) => self.notice(trf!("Prompt MCP gagal: {e} (server terhubung setelah pesan pertama di project ini atau lewat /mcp)", "MCP prompt failed: {e} (servers connect after the first message in this project, or via /mcp)")),
            },
            name => match ext::commands(std::path::Path::new(&wd)).into_iter().find(|c| c.name == name) {
                Some(c) => return Slash::Prompt(c.prompt(args)),
                None => self.notice(trf!("Perintah /{name} tidak dikenal. Ketik /help.", "Unknown command /{name}. Type /help.")),
            },
        }
        Slash::Done
    }

    /// Plan mode on/off for the active chat.
    fn toggle_plan(&mut self) {
        let c = self.chat();
        if c.workdir.is_empty() {
            self.notice(tr("Chat saja tidak punya tool, jadi mode Plan tidak berlaku.", "A chat-only session has no tools, so Plan mode does not apply."));
            return;
        }
        c.plan = !c.plan;
        let on = c.plan;
        self.notice(if on {
            tr("Mode Plan aktif: agent hanya membaca dan menyusun rencana. Tidak ada file yang diubah. Setelah rencana muncul, klik “Setujui & jalankan”.", "Plan mode on: the agent only reads and drafts a plan. Nothing is changed. When the plan appears, click “Approve & run”.")
        } else {
            tr("Mode Plan mati: agent boleh mengubah file dan menjalankan perintah (dengan izin).", "Plan mode off: the agent may change files and run commands (with your approval).")
        });
    }

    /// `/permissions`: list, add and remove the project's permission rules.
    fn permissions_cmd(&mut self, args: &str) {
        let wd = PathBuf::from(&self.chats[self.active].workdir);
        if wd.as_os_str().is_empty() {
            self.notice(tr("Chat saja tidak punya tool, jadi tidak ada aturan izin.", "A chat-only session has no tools, so there are no permission rules."));
            return;
        }
        let (sub, rest) = args.split_once(char::is_whitespace).map_or((args, ""), |(a, b)| (a, b.trim()));
        let note = match sub {
            "allow" | "deny" => match perm::add(&wd, sub == "allow", rest) {
                Ok(()) => trf!("Aturan {sub} ditambahkan: {rest}", "{sub} rule added: {rest}"),
                Err(e) => e,
            },
            "rm" | "remove" => match rest.parse::<usize>().map_err(|e| e.to_string()).and_then(|n| perm::remove(&wd, n)) {
                Ok(r) => trf!("Aturan dihapus: {r}", "Rule removed: {r}"),
                Err(e) => e,
            },
            _ => String::new(),
        };
        let mut t = note;
        if !t.is_empty() {
            t.push_str("\n\n");
        }
        let rules = perm::list(&wd);
        if rules.is_empty() {
            t.push_str(tr("Belum ada aturan izin.", "No permission rules yet."));
        } else {
            for (i, (allow, rule, global)) in rules.iter().enumerate() {
                t.push_str(&format!("{}. {:5} {rule}  [{}]\n", i + 1, if *allow { "allow" } else { "deny" }, if *global { "global" } else { "project" }));
            }
        }
        t.push_str(tr(
            "\nTambah: /permissions allow <aturan> · /permissions deny <aturan> · /permissions rm <nomor>\nAturan: tool atau tool:pola, mis. run_command:{cargo test,cargo test *}  edit_file:src/**  mcp__github__*  (deny menang atas allow; perintah berantai tidak lolos allow).\nFile: .kodagen/permissions.json (project), ~/.kodagen/permissions.json (global).",
            "\nAdd: /permissions allow <rule> · /permissions deny <rule> · /permissions rm <number>\nRules: tool or tool:pattern, e.g. run_command:{cargo test,cargo test *}  edit_file:src/**  mcp__github__*  (deny beats allow; chained commands do not pass an allow rule).\nFiles: .kodagen/permissions.json (project), ~/.kodagen/permissions.json (global).",
        ));
        self.notice(t.trim_end().to_string());
    }

    /// `/compact`: replace the history by a model-written summary, in the background.
    fn compact(&mut self, ctx: &egui::Context, focus: &str) {
        if self.chats[self.active].history.is_empty() {
            self.notice(tr("Belum ada percakapan untuk diringkas.", "Nothing to summarize yet."));
            return;
        }
        let Some(p) = self.ready_provider() else { return };
        let c = self.chat();
        c.cancel = Default::default();
        c.context = 0;
        c.log.push(Line::Notice(tr("Meringkas percakapan…", "Summarizing the conversation…").into()));
        let (tx, rx) = std::sync::mpsc::channel();
        c.rx = Some(rx);
        let (history, cancel, focus, ctx) = (c.history.clone(), c.cancel.clone(), focus.to_string(), ctx.clone());
        std::thread::spawn(move || agent::compact_history(p, history, focus, cancel, tx, move || ctx.request_repaint()));
    }

    fn poll_all(&mut self) {
        let mut saved = false;
        for c in &mut self.chats {
            saved |= c.poll();
        }
        if saved {
            self.sessions = list_sessions();
        }
    }

    /// Opens a saved session: switches to its tab if open, reuses a blank active tab, else opens a new tab.
    fn open_session(&mut self, id: u64) {
        if let Some(i) = self.chats.iter().position(|c| c.id == Some(id)) {
            self.active = i;
            return;
        }
        let Some(c) = Chat::load(id) else {
            self.chat().log.push(Line::Error(tr("Riwayat tidak bisa dibuka.", "The history could not be opened.").into()));
            return;
        };
        if self.chat().is_blank() {
            *self.chat() = c;
        } else {
            self.chats.push(c);
            self.active = self.chats.len() - 1;
        }
    }

    /// New chat in the active chat's folder (or chat-only if the active one is).
    fn new_chat(&mut self) {
        let wd = self.chat().workdir.clone();
        self.new_chat_in(wd);
    }

    /// New chat in `dir`; reuses the active tab if it is still blank.
    /// An empty `dir` opens a chat without a project (conversation only).
    fn new_chat_in(&mut self, dir: String) {
        if !dir.is_empty() && !self.s.expanded.iter().any(|d| same_dir(d, &dir)) {
            self.s.expanded.push(dir.clone());
        }
        if self.chat().is_blank() {
            self.chat().workdir = dir;
            return;
        }
        self.chats.push(Chat::new(dir));
        self.active = self.chats.len() - 1;
    }

    fn add_project(&mut self, dir: String) {
        if !self.s.projects.iter().any(|d| same_dir(d, &dir)) {
            self.s.projects.push(dir);
        }
    }

    /// Folder picker -> new project with a fresh chat in it.
    fn pick_project(&mut self) {
        let start = self.chats[self.active].workdir.clone();
        let dialog = rfd::FileDialog::new();
        let dialog = if start.is_empty() { dialog } else { dialog.set_directory(&start) };
        if let Some(p) = dialog.pick_folder() {
            let d = p.display().to_string();
            self.add_project(d.clone());
            self.new_chat_in(d);
        }
    }

    /// Closes an idle tab (a running one must finish first). The last tab is reset instead.
    fn close_chat(&mut self, i: usize) {
        if self.chats[i].busy() {
            return;
        }
        if self.chats.len() == 1 {
            let wd = self.chats[0].workdir.clone();
            self.chats[0] = Chat::new(wd);
            return;
        }
        self.chats.remove(i);
        if self.active > i || self.active == self.chats.len() {
            self.active -= 1;
        }
    }
}

impl App {
    fn ext_window(&mut self, ctx: &egui::Context) {
        let workdir = PathBuf::from(&self.chats[self.active].workdir);
        let e = &mut self.ext;
        if let Some(rx) = &e.installing
            && let Ok(r) = rx.try_recv()
        {
            e.status = r.unwrap_or_else(|err| format!("{} {err}", ph::WARNING));
            e.installing = None;
            e.items = ext::list(&workdir);
        }
        let mut open = e.open;
        egui::Window::new("Skill & Agent").open(&mut open).default_width(520.0).show(ctx, |ui| {
            ui.label(tr("Install dari URL git, owner/repo GitHub, link GitHub .../tree/..., atau path folder lokal:", "Install from a git URL, a GitHub owner/repo, a GitHub .../tree/... link, or a local folder path:"));
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut e.source).hint_text("anthropics/skills").desired_width(300.0));
                if ui.button(ph::FOLDER_OPEN).on_hover_text(tr("Pilih folder lokal", "Pick a local folder")).clicked()
                    && let Some(p) = rfd::FileDialog::new().pick_folder()
                {
                    e.source = p.display().to_string();
                }
                let can = e.installing.is_none() && !e.source.trim().is_empty();
                if ui.add_enabled(can, egui::Button::new(format!("{} Install", ph::DOWNLOAD_SIMPLE))).clicked() {
                    let root = if e.global { ext::global_root() } else { Some(&workdir).filter(|w| !w.as_os_str().is_empty()).map(|w| ext::project_root(w)) };
                    let (tx, rx) = std::sync::mpsc::channel();
                    let (src, ctx2) = (e.source.trim().to_string(), ctx.clone());
                    std::thread::spawn(move || {
                        let r = root.ok_or(tr("folder tujuan tidak ada (chat ini tanpa project: pilih Global)", "no target folder (this chat has no project: pick Global)").to_string()).and_then(|r| ext::install(&src, &r));
                        let _ = tx.send(r);
                        ctx2.request_repaint();
                    });
                    e.installing = Some(rx);
                    e.status = tr("Menginstall…", "Installing…").into();
                }
            });
            ui.horizontal(|ui| {
                ui.label(tr("Pasang ke:", "Install to:"));
                ui.radio_value(&mut e.global, true, tr("Global (~/.kodagen, semua project)", "Global (~/.kodagen, all projects)"));
                ui.radio_value(&mut e.global, false, tr("Project ini (.kodagen)", "This project (.kodagen)"));
            });
            if !e.status.is_empty() {
                ui.label(&e.status);
            }
            ui.separator();
            if e.items.is_empty() {
                ui.weak(tr("Belum ada skill atau agent.", "No skills or agents yet."));
            }
            let mut remove = None;
            egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                egui::Grid::new("ext_items").num_columns(4).striped(true).show(ui, |ui| {
                    for (idx, i) in e.items.iter().enumerate() {
                        let key = i.key();
                        let mut on = !self.s.disabled.contains(&key);
                        let kind = if i.kind == ext::Kind::Skill { "skill" } else { "agent" };
                        if ui.checkbox(&mut on, format!("{kind}: {}", i.name)).changed() {
                            if on {
                                self.s.disabled.retain(|k| *k != key);
                            } else {
                                self.s.disabled.push(key);
                            }
                        }
                        ui.weak(if i.global { "global" } else { "project" });
                        let d = &i.description;
                        let shown: String = d.chars().take(60).collect();
                        let label = ui.label(if shown.len() < d.len() { format!("{shown}…") } else { shown });
                        if d.chars().count() > 60 {
                            label.on_hover_text(d);
                        }
                        if ui.small_button(ph::TRASH).on_hover_text(i.path.display().to_string()).clicked() {
                            remove = Some(idx);
                        }
                        ui.end_row();
                    }
                });
            });
            if let Some(idx) = remove {
                let i = &e.items[idx];
                e.status = match i.remove() {
                    Ok(()) => trf!("Dihapus: {}", "Removed: {}", i.name),
                    Err(err) => format!("{} {}", ph::WARNING, trf!("Gagal menghapus {}: {err}", "Could not remove {}: {err}", i.name)),
                };
                e.items = ext::list(&workdir);
            }
            ui.separator();
            ui.weak(tr("Skill: <root>/skills/<nama>/SKILL.md · Agent: <root>/agents/<nama>.md (front matter name + description, isi = instruksi).", "Skill: <root>/skills/<name>/SKILL.md · Agent: <root>/agents/<name>.md (front matter name + description, body = instructions)."));
        });
        self.ext.open = open;
    }
}

/// State of the "MCP" window.
#[derive(Default)]
struct McpPanel {
    open: bool,
    cfgs: Vec<mcp::Cfg>,
    /// Per server: (tools, resources, prompts) or the connection error (from the last check).
    status: Vec<(String, Result<(usize, usize, usize), String>)>,
    checking: Option<Receiver<Vec<(String, Result<(usize, usize, usize), String>)>>>,
    name: String,
    line: String,
    global: bool,
    msg: String,
}

impl App {
    /// Re-reads the config files and connects to the servers in the background. `reset` stops all servers first.
    fn mcp_refresh(&mut self, ctx: &egui::Context, reset: bool) {
        let wd = PathBuf::from(&self.chats[self.active].workdir);
        if reset {
            mcp::reset();
            self.mcp.status.clear();
        }
        self.mcp.cfgs = mcp::configs(&wd);
        let (disabled, ctx) = (self.s.disabled.clone(), ctx.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        self.mcp.checking = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(mcp::status(&wd, &disabled, &std::sync::atomic::AtomicBool::new(false)));
            ctx.request_repaint();
        });
    }

    fn toggle_mcp(&mut self, ctx: &egui::Context) {
        self.mcp.open = !self.mcp.open;
        if self.mcp.open {
            self.mcp_refresh(ctx, false);
        }
    }

    fn mcp_window(&mut self, ctx: &egui::Context) {
        let workdir = PathBuf::from(&self.chats[self.active].workdir);
        let m = &mut self.mcp;
        if let Some(rx) = &m.checking
            && let Ok(r) = rx.try_recv()
        {
            m.status = r;
            m.checking = None;
        }
        let (mut refresh, mut reload, mut remove) = (false, false, None);
        let mut open = m.open;
        egui::Window::new("MCP").open(&mut open).default_width(560.0).show(ctx, |ui| {
            ui.label(tr("Server MCP memberi agent tool tambahan (database, browser, GitHub, dll.), resource, dan prompt (jadi slash command). Tool yang tidak ditandai read-only akan minta izin.", "MCP servers give the agent extra tools (database, browser, GitHub, …), resources, and prompts (as slash commands). Tools not marked read-only ask for approval."));
            let mut auto = !self.s.disabled.iter().any(|d| d == mcp::AUTO_OFF);
            if ui
                .checkbox(&mut auto, tr("Auto-index project di server memori kode (codebase-memory) sebelum tiap prompt", "Auto-index the project in the code-memory server (codebase-memory) before each prompt"))
                .on_hover_text(tr("Sekali per project, lalu lagi setelah agent mengubah file atau tiap 10 menit. Agent diberi tahu nama project indeksnya.", "Once per project, then again after the agent changes files or every 10 minutes. The agent is told the index's project name."))
                .changed()
            {
                self.s.disabled.retain(|d| d != mcp::AUTO_OFF);
                if !auto {
                    self.s.disabled.push(mcp::AUTO_OFF.to_string());
                }
            }
            ui.horizontal(|ui| {
                if m.checking.is_some() {
                    ui.spinner();
                    ui.weak(tr("Menghubungkan…", "Connecting…"));
                }
                if ui.button(format!("{} {}", ph::ARROW_CLOCKWISE, tr("Muat ulang", "Reload"))).on_hover_text(tr("Hentikan semua server dan sambungkan lagi", "Stop all servers and connect again")).clicked() {
                    reload = true;
                }
            });
            ui.separator();
            if m.cfgs.is_empty() {
                ui.weak(tr("Belum ada server MCP. Tambahkan di bawah.", "No MCP servers yet. Add one below."));
            }
            egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                egui::Grid::new("mcp_items").num_columns(5).striped(true).show(ui, |ui| {
                    for (idx, c) in m.cfgs.iter().enumerate() {
                        let key = c.key();
                        let mut on = !self.s.disabled.contains(&key);
                        if ui.checkbox(&mut on, &c.name).changed() {
                            if on {
                                self.s.disabled.retain(|k| *k != key);
                            } else {
                                self.s.disabled.push(key);
                            }
                            refresh = true;
                        }
                        ui.weak(if c.global { "global" } else { "project" });
                        ui.label(egui::RichText::new(truncate(&c.summary(), 36)).monospace().small()).on_hover_text(c.summary());
                        if !on {
                            ui.weak(tr("nonaktif", "disabled"));
                        } else {
                            match m.status.iter().find(|s| s.0 == c.name) {
                                Some((_, Ok((t, r, p)))) => {
                                    let extra = [(*r, "resource"), (*p, "prompt")].iter().filter(|x| x.0 > 0).map(|x| format!(" · {} {}", x.0, x.1)).collect::<String>();
                                    ui.label(egui::RichText::new(format!("● {t} tool{extra}")).color(theme::green()))
                                }
                                Some((_, Err(e))) => ui.label(egui::RichText::new(format!("{} {}", ph::WARNING, truncate(e, 40))).color(theme::red())).on_hover_text(e),
                                None => ui.weak("…"),
                            };
                        }
                        if ui.small_button(ph::TRASH).on_hover_text(trf!("Hapus dari {}", "Remove from {}", c.file.display())).clicked() {
                            remove = Some(idx);
                        }
                        ui.end_row();
                    }
                });
            });
            ui.separator();
            ui.label(tr("Tambah server: perintah (stdio) atau URL http(s):", "Add a server: a command (stdio) or an http(s) URL:"));
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut m.name).hint_text(tr("nama", "name")).desired_width(110.0));
                ui.add(egui::TextEdit::singleline(&mut m.line).hint_text("npx -y @modelcontextprotocol/server-filesystem .   atau   https://…/mcp").desired_width(340.0));
            });
            ui.horizontal(|ui| {
                ui.radio_value(&mut m.global, true, tr("Global (~/.kodagen/mcp.json)", "Global (~/.kodagen/mcp.json)"));
                ui.radio_value(&mut m.global, false, tr("Project ini (.kodagen/mcp.json)", "This project (.kodagen/mcp.json)"));
                if ui.add_enabled(!m.name.trim().is_empty() && !m.line.trim().is_empty(), egui::Button::new(format!("{} {}", ph::PLUS, tr("Tambah", "Add")))).clicked() {
                    m.msg = match mcp::config_file(&workdir, m.global).ok_or(tr("chat ini tanpa project: pilih Global", "this chat has no project: pick Global").to_string()).and_then(|f| mcp::add(&f, &m.name, &m.line)) {
                        Ok(()) => {
                            (m.name, m.line) = Default::default();
                            refresh = true;
                            tr("Server ditambahkan.", "Server added.").into()
                        }
                        Err(e) => format!("{} {e}", ph::WARNING),
                    };
                }
            });
            if !m.msg.is_empty() {
                ui.label(&m.msg);
            }
            ui.separator();
            ui.weak(tr("Format file: {\"mcpServers\": {\"nama\": {\"command\": \"npx\", \"args\": [...], \"env\": {\"KEY\": \"${KEY}\"}}}} atau {\"url\": ..., \"headers\": {...}}. File .mcp.json di folder project (format Claude Code) juga dibaca. Server dijalankan dengan perintah di PATH; tool tampil ke agent sebagai mcp__server__tool; prompt jadi /mcp__server__prompt.", "File format: {\"mcpServers\": {\"name\": {\"command\": \"npx\", \"args\": [...], \"env\": {\"KEY\": \"${KEY}\"}}}} or {\"url\": ..., \"headers\": {...}}. A .mcp.json in the project folder (Claude Code format) is read too. Servers run with a command on PATH; tools reach the agent as mcp__server__tool; prompts become /mcp__server__prompt."));
        });
        if let Some(i) = remove {
            let c = &m.cfgs[i];
            m.msg = match mcp::remove(&c.file, &c.name) {
                Ok(()) => trf!("Dihapus: {}", "Removed: {}", c.name),
                Err(e) => format!("{} {e}", ph::WARNING),
            };
            reload = true;
        }
        m.open = open;
        if reload || refresh {
            self.mcp_refresh(ctx, reload);
        }
    }
}

// ---------- look & feel ----------

mod theme {
    use eframe::egui::Color32;
    use std::sync::atomic::{AtomicBool, Ordering};

    static LIGHT: AtomicBool = AtomicBool::new(false);

    pub fn set_light(on: bool) {
        LIGHT.store(on, Ordering::Relaxed);
    }

    pub fn light() -> bool {
        LIGHT.load(Ordering::Relaxed)
    }

    /// `name = (dark rgb), (light rgb);` becomes `fn name() -> Color32` for the current theme.
    macro_rules! colors {
        ($($name:ident = $dark:expr, $light:expr;)*) => {
            $(pub fn $name() -> Color32 {
                let (r, g, b): (u8, u8, u8) = if light() { $light } else { $dark };
                Color32::from_rgb(r, g, b)
            })*
        };
    }

    colors! {
        bg = (0x0b, 0x15, 0x17), (0xf6, 0xf9, 0xf9);
        panel = (0x0f, 0x1d, 0x20), (0xe9, 0xf0, 0xf0);
        card = (0x16, 0x28, 0x2c), (0xff, 0xff, 0xff);
        code = (0x08, 0x11, 0x13), (0xee, 0xf3, 0xf3);
        border = (0x25, 0x3c, 0x41), (0xcf, 0xdc, 0xdc);
        text = (0xcd, 0xdc, 0xdc), (0x1c, 0x2f, 0x31);
        muted = (0x80, 0x9c, 0x9f), (0x5d, 0x76, 0x79);
        accent = (0x2d, 0xd4, 0xbf), (0x0d, 0x94, 0x88);
        // Button fill: darker than the dark theme's accent so white text stays readable.
        accent_strong = (0x0d, 0x94, 0x88), (0x0d, 0x94, 0x88);
        accent_bg = (0x0f, 0x4a, 0x46), (0xc9, 0xec, 0xe8);
        green = (0x6e, 0xe7, 0x9a), (0x15, 0x80, 0x3d);
        red = (0xf2, 0x7a, 0x7a), (0xdc, 0x26, 0x26);
        amber = (0xf0, 0xb4, 0x4c), (0xb4, 0x53, 0x09);
        add_bg = (0x12, 0x3a, 0x26), (0xd4, 0xf5, 0xdf);
        del_bg = (0x40, 0x1e, 0x22), (0xfb, 0xd9, 0xdb);
        // Emphasized text on plain surfaces / text on accent_bg fills.
        strong = (0xff, 0xff, 0xff), (0x0b, 0x1b, 0x1d);
        on_accent = (0xff, 0xff, 0xff), (0x0b, 0x1b, 0x1d);
    }
}

fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
    // Icons inside monospace text (the shell command lines) need the icon font as a fallback too.
    fonts.families.entry(egui::FontFamily::Monospace).or_default().push("phosphor".into());
    ctx.set_fonts(fonts);
}

fn apply_theme(ctx: &egui::Context, light: bool) {
    use egui::{CornerRadius, FontFamily::*, FontId, Stroke, TextStyle};
    theme::set_light(light);
    ctx.set_theme(if light { egui::Theme::Light } else { egui::Theme::Dark });
    ctx.all_styles_mut(|s| {
        s.text_styles = [
            (TextStyle::Small, FontId::new(11.5, Proportional)),
            (TextStyle::Body, FontId::new(14.5, Proportional)),
            (TextStyle::Button, FontId::new(14.0, Proportional)),
            (TextStyle::Heading, FontId::new(20.0, Proportional)),
            (TextStyle::Monospace, FontId::new(13.0, Monospace)),
        ]
        .into();
        s.spacing.item_spacing = egui::vec2(8.0, 8.0);
        s.spacing.button_padding = egui::vec2(10.0, 5.0);
        s.spacing.interact_size.y = 28.0;
        let v = &mut s.visuals;
        v.dark_mode = !light;
        v.panel_fill = theme::bg();
        v.window_fill = theme::panel();
        v.window_stroke = Stroke::new(1.0, theme::border());
        v.window_corner_radius = CornerRadius::same(12);
        v.menu_corner_radius = CornerRadius::same(10);
        v.extreme_bg_color = theme::code();
        v.faint_bg_color = theme::card();
        v.hyperlink_color = theme::accent();
        v.selection.bg_fill = theme::accent_bg();
        v.selection.stroke = Stroke::new(1.0, theme::accent());
        for (w, fill) in [
            (&mut v.widgets.noninteractive, theme::panel()),
            (&mut v.widgets.inactive, lighten(theme::card())),
            (&mut v.widgets.hovered, lighten(lighten(theme::card()))),
            (&mut v.widgets.active, theme::accent_bg()),
            (&mut v.widgets.open, theme::card()),
        ] {
            w.corner_radius = CornerRadius::same(8);
            w.weak_bg_fill = fill;
            w.bg_fill = fill;
        }
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, theme::border());
        // Body text vs. **strong** text (egui has no bold face; strong = brighter color).
        v.widgets.noninteractive.fg_stroke.color = theme::text();
        v.widgets.inactive.fg_stroke.color = theme::text();
        v.widgets.hovered.fg_stroke.color = theme::strong();
        v.widgets.active.fg_stroke.color = theme::on_accent();
        v.widgets.inactive.bg_stroke = if light { Stroke::new(1.0, theme::border()) } else { Stroke::NONE };
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, theme::border());
    });
}

/// A step towards "raised": lighter in the dark theme, darker in the light one.
fn lighten(c: egui::Color32) -> egui::Color32 {
    if theme::light() {
        egui::Color32::from_rgb(c.r().saturating_sub(18), c.g().saturating_sub(12), c.b().saturating_sub(10))
    } else {
        egui::Color32::from_rgb(c.r().saturating_add(14), c.g().saturating_add(14), c.b().saturating_add(18))
    }
}

fn card(fill: egui::Color32) -> egui::Frame {
    egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, theme::border()))
        .corner_radius(10)
        .inner_margin(egui::Margin::symmetric(12, 10))
}

/// Square icon-only button without a frame (shows a tinted background on hover).
fn icon_btn(ui: &mut egui::Ui, icon: &str, tip: &str) -> egui::Response {
    ui.add(egui::Button::new(egui::RichText::new(icon).size(18.0)).frame(false).min_size(egui::vec2(36.0, 36.0)))
        .on_hover_text(tip)
}

fn accent_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(egui::RichText::new(text).color(egui::Color32::WHITE).strong()).fill(theme::accent_strong())
}

fn section_label(ui: &mut egui::Ui, text: &str) {
    ui.add_space(6.0);
    ui.label(egui::RichText::new(text).small().color(theme::muted()).strong());
}

/// Time group of a saved session from its id (creation time in ms since the Unix epoch).
fn age_label(id_ms: u64) -> &'static str {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let day = 86_400_000u64;
    let today = now - now % day; // UTC midnight; close enough for grouping
    if id_ms >= today {
        tr("Hari ini", "Today")
    } else if id_ms + day >= today {
        tr("Kemarin", "Yesterday")
    } else if id_ms + 7 * day >= today {
        tr("7 hari terakhir", "Previous 7 days")
    } else if id_ms + 30 * day >= today {
        tr("30 hari terakhir", "Previous 30 days")
    } else {
        tr("Lebih lama", "Older")
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_string() } else { format!("{}…", s.chars().take(n).collect::<String>()) }
}

/// Code block on a dark background.
fn code_block(ui: &mut egui::Ui, text: &str) {
    egui::Frame::new()
        .fill(theme::code())
        .stroke(egui::Stroke::new(1.0, theme::border()))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(egui::Label::new(egui::RichText::new(text.trim_end()).monospace().color(theme::text())).selectable(true));
        });
}

/// Line diff: first line is the path, then "- " / "+ " / "  " lines with tinted backgrounds.
fn diff_view(ui: &mut egui::Ui, d: &str) {
    let mut lines = d.lines();
    let path = lines.next().unwrap_or("");
    egui::Frame::new()
        .fill(theme::code())
        .stroke(egui::Stroke::new(1.0, theme::border()))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (add, del) = d.lines().skip(1).fold((0, 0), |(a, r), l| match l.chars().next() {
                Some('+') => (a + 1, r),
                Some('-') => (a, r + 1),
                _ => (a, r),
            });
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(path).monospace().strong());
                ui.label(egui::RichText::new(format!("+{add}")).color(theme::green()).small());
                ui.label(egui::RichText::new(format!("−{del}")).color(theme::red()).small());
            });
            let mut job = egui::text::LayoutJob::default();
            let font = egui::FontId::monospace(13.0);
            for line in lines {
                let (color, background) = match line.chars().next() {
                    Some('+') => (theme::green(), theme::add_bg()),
                    Some('-') => (theme::red(), theme::del_bg()),
                    _ => (theme::muted(), egui::Color32::TRANSPARENT),
                };
                let fmt = egui::TextFormat { font_id: font.clone(), color, background, ..Default::default() };
                job.append(&format!("{line}\n"), 0.0, fmt);
            }
            ui.add(egui::Label::new(job).selectable(true));
        });
}

enum RowAct {
    Open,
    Add,
    Remove,
}

enum SideAct {
    Toggle(String),
    NewIn(String),
    RemoveProject(usize),
    Switch(usize),
    Close(usize),
    Load(u64),
    Delete(u64),
}

/// Clickable sidebar row with up to two icon buttons on the right that show on hover.
/// Returns (row clicked, index of icon clicked, response).
fn side_row(ui: &mut egui::Ui, selected: bool, icons: &[&str]) -> (bool, Option<usize>, egui::Response) {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 30.0), egui::Sense::click());
    let p = ui.painter();
    if selected || resp.hovered() {
        p.rect_filled(rect, 8, if selected { theme::accent_bg() } else { theme::card() });
    }
    let mut hit = None;
    if resp.hovered() {
        for (i, icon) in icons.iter().enumerate() {
            let r = egui::Rect::from_min_size(rect.right_top() - egui::vec2(26.0 * (i + 1) as f32, 0.0), egui::vec2(26.0, 30.0));
            let over = resp.hover_pos().is_some_and(|pos| r.contains(pos));
            let c = if over { if *icon == ph::TRASH || *icon == ph::X { theme::red() } else { theme::strong() } } else { theme::muted() };
            p.text(r.center(), egui::Align2::CENTER_CENTER, *icon, egui::FontId::proportional(13.0), c);
            if over {
                hit = Some(i);
            }
        }
    }
    let clicked = resp.clicked();
    (clicked && hit.is_none(), hit.filter(|_| clicked), resp)
}

/// "name ›" (or "name ⌄" when unfolded), like Claude Code's project list.
fn project_row(ui: &mut egui::Ui, dir: &str, open: bool, has_active: bool) -> Option<RowAct> {
    let (main, icon, resp) = side_row(ui, false, &[ph::X, ph::PLUS]);
    let rect = resp.rect;
    let p = ui.painter();
    let name = dir_name(dir);
    let color = if has_active { theme::strong() } else { theme::text() };
    let galley = p.layout_no_wrap(truncate(&name, 22), egui::FontId::proportional(14.5), color);
    let pos = rect.left_center() + egui::vec2(8.0, -galley.size().y / 2.0);
    let end = pos.x + galley.size().x;
    p.galley(pos, galley, color);
    // Chevron, drawn with lines so it doesn't depend on font glyphs.
    let c = egui::pos2(end + 12.0, rect.center().y);
    let st = egui::Stroke::new(1.6, theme::muted());
    if open {
        p.line_segment([c + egui::vec2(-4.0, -2.0), c + egui::vec2(0.0, 2.0)], st);
        p.line_segment([c + egui::vec2(0.0, 2.0), c + egui::vec2(4.0, -2.0)], st);
    } else {
        p.line_segment([c + egui::vec2(-2.0, -4.0), c + egui::vec2(2.0, 0.0)], st);
        p.line_segment([c + egui::vec2(2.0, 0.0), c + egui::vec2(-2.0, 4.0)], st);
    }
    resp.on_hover_text(format!("{dir}\n{}", tr("Ikon + : sesi baru · ikon x : hapus dari daftar (file tidak dihapus)", "Icon + : new session · icon x : remove from the list (files are not deleted)")));
    match (main, icon) {
        (true, _) => Some(RowAct::Open),
        (_, Some(0)) => Some(RowAct::Remove),
        (_, Some(1)) => Some(RowAct::Add),
        _ => None,
    }
}

impl App {
    /// Open tabs, then saved sessions, whose folder matches `filter`; indented under a project.
    fn session_rows(&self, ui: &mut egui::Ui, filter: impl Fn(&str) -> bool, act: &mut Option<SideAct>) {
        let mut any = false;
        for (i, c) in self.chats.iter().enumerate() {
            if !filter(&c.workdir) || (c.is_blank() && i != self.active) {
                continue;
            }
            any = true;
            let can_close = !c.busy() && (self.chats.len() > 1 || !c.is_blank());
            let (main, icon, resp) = side_row(ui, i == self.active, if can_close { &[ph::X] } else { &[] });
            let p = ui.painter();
            // Status: ! = waiting for approval, spinner = running, dot = open & idle.
            let dot = resp.rect.left_center() + egui::vec2(24.0, 0.0);
            if c.confirm.is_some() {
                p.circle_filled(dot, 7.0, theme::amber());
                p.text(dot, egui::Align2::CENTER_CENTER, "!", egui::FontId::proportional(11.0), theme::bg());
            } else if c.busy() {
                let t = ui.input(|i| i.time) as f32 * 4.0;
                p.circle_stroke(dot, 5.5, egui::Stroke::new(1.0, theme::border()));
                p.line_segment([dot, dot + 5.5 * egui::vec2(t.cos(), t.sin())], egui::Stroke::new(2.0, theme::accent()));
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
            } else if c.failed {
                p.circle_filled(dot, 4.0, theme::red());
            } else {
                p.circle_filled(dot, 3.5, if c.log.is_empty() { theme::border() } else { theme::green() });
            }
            let color = if i == self.active { theme::on_accent() } else { theme::text() };
            p.text(resp.rect.left_center() + egui::vec2(36.0, 0.0), egui::Align2::LEFT_CENTER, truncate(c.title(), 22), egui::FontId::proportional(13.5), color);
            let tip = if c.confirm.is_some() {
                tr("Menunggu izin Anda", "Waiting for your approval")
            } else if c.busy() {
                tr("Agent sedang bekerja", "Agent is working")
            } else if c.failed {
                tr("Gagal: run terakhir berakhir dengan error", "Failed: the last run ended with an error")
            } else {
                tr("Terbuka", "Open")
            };
            let key = if i < 9 { format!(" · Ctrl+{}", i + 1) } else { String::new() };
            resp.on_hover_text(format!("{}\n{tip}{key}", c.title()));
            if main {
                *act = Some(SideAct::Switch(i));
            } else if icon == Some(0) {
                *act = Some(SideAct::Close(i));
            }
        }
        let mut bucket = None;
        for s in &self.sessions {
            if !filter(&s.workdir) || self.chats.iter().any(|c| c.id == Some(s.id)) || self.pending_delete.is_some_and(|(id, _)| id == s.id) {
                continue;
            }
            // Saved sessions are grouped by when they were started (the id is its creation time in ms).
            let b = age_label(s.id);
            if bucket != Some(b) {
                bucket = Some(b);
                ui.horizontal(|ui| {
                    ui.add_space(14.0);
                    ui.label(egui::RichText::new(b).small().color(theme::muted()));
                });
            }
            any = true;
            let (main, icon, resp) = side_row(ui, false, &[ph::TRASH]);
            ui.painter().text(resp.rect.left_center() + egui::vec2(36.0, 0.0), egui::Align2::LEFT_CENTER, truncate(&s.title, 22), egui::FontId::proportional(13.5), theme::muted());
            resp.on_hover_text(s.title.as_str());
            if main {
                *act = Some(SideAct::Load(s.id));
            } else if icon == Some(0) {
                *act = Some(SideAct::Delete(s.id));
            }
        }
        if !any {
            ui.horizontal(|ui| {
                ui.add_space(30.0);
                ui.label(egui::RichText::new(tr("Belum ada sesi", "No sessions yet")).small().color(theme::muted()));
            });
        }
    }

    fn toggle_ext(&mut self) {
        self.ext.open = !self.ext.open;
        self.ext.items = ext::list(std::path::Path::new(&self.chats[self.active].workdir));
    }

    /// Collapsed sidebar: a narrow strip of icon buttons.
    fn sidebar_rail(&mut self, ui: &mut egui::Ui) {
        ui.add_space(10.0);
        ui.vertical_centered(|ui| {
            if icon_btn(ui, ph::SIDEBAR_SIMPLE, &format!("Kodagen v{}\n{}", update::CURRENT, tr("Buka sidebar (Ctrl+B)", "Open sidebar (Ctrl+B)"))).clicked() {
                self.s.sidebar_open = true;
            }
            ui.add_space(4.0);
            if ui.add(accent_button(ph::PLUS).min_size(egui::vec2(36.0, 36.0))).on_hover_text(tr("Chat baru (Ctrl+T)", "New chat (Ctrl+T)")).clicked() {
                self.new_chat();
            }
            if icon_btn(ui, ph::CHAT_CIRCLE_TEXT, tr("Chat baru tanpa project", "New chat without a project")).clicked() {
                self.new_chat_in(String::new());
            }
        });
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
            ui.add_space(8.0);
            if icon_btn(ui, ph::GEAR, tr("Pengaturan provider", "Provider settings")).clicked() {
                self.show_settings = !self.show_settings;
            }
            if icon_btn(ui, ph::PUZZLE_PIECE, "Skill & Agent").clicked() {
                self.toggle_ext();
            }
            if icon_btn(ui, ph::PLUGS, "MCP").clicked() {
                let ctx = ui.ctx().clone();
                self.toggle_mcp(&ctx);
            }
            let waiting = self.chats.iter().filter(|c| c.confirm.is_some()).count();
            if waiting > 0 && icon_btn(ui, ph::SHIELD_WARNING, &trf!("{waiting} sesi menunggu izin", "{waiting} session(s) waiting for approval")).clicked() {
                self.s.sidebar_open = true;
            }
        });
    }

    fn sidebar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(ph::SPARKLE).size(22.0).color(theme::accent()));
            ui.label(egui::RichText::new("Kodagen").size(20.0).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if icon_btn(ui, ph::SIDEBAR_SIMPLE, tr("Ciutkan sidebar (Ctrl+B)", "Collapse sidebar (Ctrl+B)")).clicked() {
                    self.s.sidebar_open = false;
                }
            });
        });
        ui.label(egui::RichText::new(format!("v{} · coding agent", update::CURRENT)).small().color(theme::muted()));
        ui.add_space(8.0);
        let w = ui.available_width();
        if ui.add(accent_button(&format!("{}  {}", ph::PLUS, tr("Chat baru", "New chat"))).min_size(egui::vec2(w, 34.0))).on_hover_text("Ctrl+T").clicked() {
            self.new_chat();
        }
        self.update.banner(ui, ctx);
        if let Some((_, at)) = self.pending_delete {
            let left = UNDO_DELETE.saturating_sub(at.elapsed()).as_secs() + 1;
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(trf!("Sesi dihapus ({left} dtk)", "Session deleted ({left}s)")).small().color(theme::muted()));
                if ui.small_button(tr("Urungkan", "Undo")).clicked() {
                    self.undo_delete();
                }
            });
        }

        ui.horizontal(|ui| {
            section_label(ui, "PROJECT");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button(ph::PLUS).on_hover_text(tr("Tambah project (pilih folder)", "Add a project (pick a folder)")).clicked() {
                    self.pick_project();
                }
            });
        });
        let bottom_h = 148.0;
        let mut act = None;
        egui::ScrollArea::vertical().max_height((ui.available_height() - bottom_h).max(60.0)).show(ui, |ui| {
            if self.s.projects.is_empty() {
                ui.label(egui::RichText::new(tr("Belum ada project. Klik tombol + untuk memilih folder.", "No projects yet. Click + to pick a folder.")).color(theme::muted()));
            }
            for (pi, dir) in self.s.projects.iter().enumerate() {
                let open = self.s.expanded.iter().any(|d| same_dir(d, dir));
                let has_active = same_dir(&self.chats[self.active].workdir, dir);
                if let Some(a) = project_row(ui, dir, open, has_active) {
                    act = Some(match a {
                        RowAct::Open => SideAct::Toggle(dir.clone()),
                        RowAct::Add => SideAct::NewIn(dir.clone()),
                        RowAct::Remove => SideAct::RemoveProject(pi),
                    });
                }
                if open {
                    self.session_rows(ui, |d| same_dir(d, dir), &mut act);
                }
            }
            // Chats without a project.
            ui.horizontal(|ui| {
                section_label(ui, tr("CHAT SAJA", "CHAT ONLY"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button(ph::PLUS).on_hover_text(tr("Chat baru tanpa project", "New chat without a project")).clicked() {
                        act = Some(SideAct::NewIn(String::new()));
                    }
                });
            });
            self.session_rows(ui, |d| d.is_empty(), &mut act);
            // Sessions whose folder is not (or no longer) a project.
            let projects = &self.s.projects;
            let orphan = |d: &str| !d.is_empty() && !projects.iter().any(|p| same_dir(p, d));
            if self.chats.iter().any(|c| orphan(&c.workdir) && !c.is_blank()) || self.sessions.iter().any(|s| orphan(&s.workdir)) {
                section_label(ui, tr("LAINNYA", "OTHER"));
                self.session_rows(ui, orphan, &mut act);
            }
        });
        match act {
            Some(SideAct::Toggle(d)) => {
                if let Some(i) = self.s.expanded.iter().position(|x| same_dir(x, &d)) {
                    self.s.expanded.remove(i);
                } else {
                    self.s.expanded.push(d);
                }
            }
            Some(SideAct::NewIn(d)) => self.new_chat_in(d),
            Some(SideAct::RemoveProject(i)) => {
                let d = self.s.projects.remove(i);
                self.s.expanded.retain(|x| !same_dir(x, &d));
            }
            Some(SideAct::Switch(i)) => self.active = i,
            Some(SideAct::Close(i)) => self.close_chat(i),
            Some(SideAct::Load(id)) => self.open_session(id),
            Some(SideAct::Delete(id)) => self.delete_session(id),
            None => {}
        }

        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            ui.add_space(8.0);
            let w = ui.available_width();
            if ui.add(egui::Button::new(format!("{}  {}", ph::GEAR, tr("Pengaturan provider", "Provider settings"))).min_size(egui::vec2(w, 30.0))).clicked() {
                self.show_settings = !self.show_settings;
            }
            if ui.add(egui::Button::new(format!("{}  Skill & Agent", ph::PUZZLE_PIECE)).min_size(egui::vec2(w, 30.0))).clicked() {
                self.toggle_ext();
            }
            if ui.add(egui::Button::new(format!("{}  MCP", ph::PLUGS)).min_size(egui::vec2(w, 30.0))).clicked() {
                self.toggle_mcp(ctx);
            }
            ui.checkbox(&mut self.s.auto_approve, tr("Auto-setujui semua aksi", "Auto-approve all actions"))
                .on_hover_text(tr("Tulis file dan perintah shell dijalankan tanpa bertanya (aturan deny tetap berlaku)", "File writes and shell commands run without asking (deny rules still apply)"));
        });
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(truncate(self.chats[self.active].title(), 50)).size(16.0).strong());
            // Folder of this session + extra folders (like Claude Code's /add-dir).
            let c = &mut self.chats[self.active];
            let n = c.extra_dirs.len();
            let label = if n == 0 { format!("{} {}", ph::FOLDER_SIMPLE, dir_name(&c.workdir)) } else { format!("{} {} +{n}", ph::FOLDER_SIMPLE, dir_name(&c.workdir)) };
            if c.workdir.is_empty() {
                ui.label(egui::RichText::new(format!("{} {}", ph::CHAT_CIRCLE_TEXT, tr("Chat saja", "Chat only"))).color(theme::muted()))
                    .on_hover_text(tr("Tanpa project: agent tidak bisa membaca file atau menjalankan perintah", "No project: the agent cannot read files or run commands"));
            } else {
                ui.add_enabled_ui(!c.busy(), |ui| {
                    ui.menu_button(egui::RichText::new(label).color(theme::muted()), |ui| {
                        ui.label(egui::RichText::new(tr("Folder kerja", "Working folder")).small().color(theme::muted()));
                        ui.label(egui::RichText::new(&c.workdir).monospace());
                        ui.separator();
                        ui.label(egui::RichText::new(tr("Folder tambahan (agent boleh baca/tulis di sini juga)", "Extra folders (the agent may read/write here too)")).small().color(theme::muted()));
                        let mut remove = None;
                        for (i, d) in c.extra_dirs.iter().enumerate() {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(d).monospace());
                                if ui.small_button(ph::X).clicked() {
                                    remove = Some(i);
                                }
                            });
                        }
                        if let Some(i) = remove {
                            c.extra_dirs.remove(i);
                        }
                        if ui.button(format!("{} {}", ph::PLUS, tr("Tambah folder…", "Add folder…"))).clicked()
                            && let Some(p) = rfd::FileDialog::new().set_directory(&c.workdir).pick_folder()
                        {
                            let d = p.display().to_string();
                            if !same_dir(&d, &c.workdir) && !c.extra_dirs.iter().any(|x| same_dir(x, &d)) {
                                c.extra_dirs.push(d);
                            }
                        }
                    });
                });
            }
            // Background tabs waiting for approval: one click jumps there.
            let waiting: Vec<usize> = (0..self.chats.len()).filter(|&i| i != self.active && self.chats[i].confirm.is_some()).collect();
            if let Some(&i) = waiting.first() {
                let label = egui::RichText::new(format!("{} {}", ph::SHIELD_WARNING, trf!("{} sesi menunggu izin", "{} session(s) waiting for approval", waiting.len()))).color(theme::bg()).strong();
                if ui.add(egui::Button::new(label).fill(theme::amber())).on_hover_text(self.chats[i].title()).clicked() {
                    self.active = i;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add(egui::TextEdit::singleline(&mut self.s.providers[self.s.selected].model).desired_width(170.0))
                    .on_hover_text(tr("Model", "Model"));
                let names: Vec<String> = self.s.providers.iter().map(|p| p.name.clone()).collect();
                egui::ComboBox::from_id_salt("provider")
                    .selected_text(&names[self.s.selected])
                    .show_ui(ui, |ui| {
                        for (i, n) in names.iter().enumerate() {
                            ui.selectable_value(&mut self.s.selected, i, n);
                        }
                    });
            });
        });
    }

    /// Completions for what is being typed: slash commands at the start, `@file` at the end.
    fn suggestions(&mut self) -> Vec<Suggestion> {
        let c = &self.chats[self.active];
        let (t, wd) = (c.input.clone(), c.workdir.clone());
        if t.starts_with('/') && !t.contains(char::is_whitespace) {
            return self
                .command_list()
                .into_iter()
                .filter(|c| c.0.starts_with(&t[1..]))
                .map(|(n, d, a)| Suggestion { fill: format!("/{n} "), label: format!("/{n}"), hint: a, desc: d })
                .collect();
        }
        if !wd.is_empty()
            && let Some((start, q)) = mention::active_mention(&t)
        {
            return self
                .files
                .search(std::path::Path::new(&wd), q, 8)
                .into_iter()
                .map(|f| Suggestion { fill: format!("{}@{f} ", &t[..start]), label: format!("@{f}"), hint: String::new(), desc: String::new() })
                .collect();
        }
        vec![]
    }

    /// Adds a picked, dropped or pasted file: images become attachments, other files an `@mention`.
    fn attach_path(&mut self, path: &std::path::Path) {
        if attach::is_image(path) {
            match attach::from_file(path) {
                Ok(a) => self.chat().attachments.push(a),
                Err(e) => self.notice(trf!("Gambar ditolak: {e}", "Image rejected: {e}")),
            }
            return;
        }
        let c = self.chat();
        let rel = path.strip_prefix(&c.workdir).ok().map(|p| p.to_string_lossy().replace('\\', "/"));
        match rel {
            Some(r) if !c.workdir.is_empty() => {
                if !c.input.is_empty() && !c.input.ends_with(char::is_whitespace) {
                    c.input.push(' ');
                }
                c.input.push_str(&format!("@{r} "));
            }
            _ => self.notice(trf!("{} bukan gambar dan ada di luar folder project.", "{} is not an image and is outside the project folder.", path.display())),
        }
    }

    fn input_area(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let busy = self.chats[self.active].busy();
        if self.chats[self.active].confirm.is_some() {
            self.approval_card(ui, ctx);
            return;
        }
        ui.add_space(6.0);
        let mut send = false;
        let input_id = egui::Id::unique(("chat_input", self.active));
        let sugg = if busy { vec![] } else { self.suggestions() };
        let mut pick: Option<String> = None;
        if !sugg.is_empty() {
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Tab)) {
                pick = Some(sugg[0].fill.clone());
            }
            card(theme::card()).inner_margin(egui::Margin::symmetric(10, 4)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                for s in sugg.iter().take(8) {
                    ui.horizontal(|ui| {
                        let name = egui::RichText::new(&s.label).monospace().color(theme::accent());
                        if ui.add(egui::Button::new(name).frame(false)).clicked() {
                            pick = Some(s.fill.clone());
                        }
                        ui.label(egui::RichText::new(&s.hint).small().monospace().color(theme::muted()));
                        ui.label(egui::RichText::new(&s.desc).small().color(theme::muted()));
                    });
                }
                ui.label(egui::RichText::new(tr("Tab: lengkapi", "Tab: complete")).small().color(theme::muted()));
            });
        }
        if let Some(fill) = pick {
            let c = self.chat();
            c.input = fill;
            let end = egui::text::CCursor::new(c.input.chars().count());
            if let Some(mut st) = egui::TextEdit::load_state(ctx, input_id) {
                st.cursor.set_char_range(Some(egui::text::CCursorRange::one(end)));
                st.store(ctx, input_id);
            }
            ctx.memory_mut(|m| m.request_focus(input_id));
        }
        // Plan mode: once the agent has answered, offer to carry the plan out.
        let mut approve_plan = false;
        {
            let c = &self.chats[self.active];
            if c.plan && !busy && matches!(c.log.last(), Some(Line::Assistant(_))) {
                card(theme::card()).stroke(egui::Stroke::new(1.0, theme::amber())).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(format!("{} {}", ph::LIST_CHECKS, tr("Rencana siap. Setujui untuk mulai bekerja, atau ketik revisi di bawah.", "Plan ready. Approve to start working, or type a revision below."))).color(theme::amber()));
                        if ui.add(accent_button(tr("Setujui & jalankan", "Approve & run"))).clicked() {
                            approve_plan = true;
                        }
                    });
                });
            }
        }
        // Attached images.
        let mut remove_att = None;
        if !self.chats[self.active].attachments.is_empty() {
            ui.horizontal_wrapped(|ui| {
                for (i, a) in self.chats[self.active].attachments.iter().enumerate() {
                    card(theme::card()).inner_margin(egui::Margin::symmetric(8, 3)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(format!("{} {}", ph::IMAGE, truncate(&a.name, 28))).small());
                            if ui.small_button(ph::X).on_hover_text(tr("Lepas lampiran", "Remove attachment")).clicked() {
                                remove_att = Some(i);
                            }
                        });
                    });
                }
            });
        }
        if let Some(i) = remove_att {
            self.chat().attachments.remove(i);
        }
        let plan = self.chats[self.active].plan;
        let mut attach_click = false;
        egui::Frame::new()
            .fill(theme::card())
            .stroke(egui::Stroke::new(1.0, if busy { theme::border() } else if plan { theme::amber() } else { theme::accent_bg() }))
            .corner_radius(14)
            .inner_margin(egui::Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let hint = if plan {
                        tr("Mode Plan: jelaskan tugasnya, agent akan menyusun rencana tanpa mengubah apa pun…", "Plan mode: describe the task, the agent will draft a plan without changing anything…")
                    } else {
                        tr("Minta agent melakukan sesuatu…  (/ perintah · @ file · Ctrl+V gambar)", "Ask the agent to do something…  (/ commands · @ files · Ctrl+V image)")
                    };
                    let edit = ui.add(
                        egui::TextEdit::multiline(&mut self.chats[self.active].input)
                            .id(input_id)
                            .hint_text(hint)
                            .frame(egui::Frame::NONE)
                            .desired_rows(2)
                            .desired_width(ui.available_width() - 92.0),
                    );
                    send |= edit.has_focus() && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::Enter));
                    let size = egui::vec2(40.0, 40.0);
                    attach_click = icon_btn(ui, ph::PAPERCLIP, tr("Lampirkan gambar", "Attach an image")).clicked();
                    if busy {
                        let stop = egui::Button::new(egui::RichText::new(ph::STOP).size(18.0).color(theme::red())).min_size(size).corner_radius(20);
                        if ui.add(stop).on_hover_text(tr("Hentikan agent", "Stop the agent")).clicked() {
                            self.chats[self.active].cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    } else {
                        send |= ui.add(accent_button(ph::ARROW_UP).min_size(size).corner_radius(20)).on_hover_text(tr("Kirim (Ctrl+Enter)", "Send (Ctrl+Enter)")).clicked();
                    }
                });
            });
        if attach_click
            && let Some(files) = rfd::FileDialog::new().add_filter(tr("Gambar", "Images"), &["png", "jpg", "jpeg", "gif", "webp"]).pick_files()
        {
            for f in files {
                self.attach_path(&f);
            }
        }
        ui.horizontal(|ui| {
            if busy {
                ui.spinner();
                ui.label(egui::RichText::new(tr("Agent bekerja…", "Agent working…")).small().color(theme::accent()));
            } else {
                ui.label(egui::RichText::new(ph::CHECK_CIRCLE).small().color(theme::green()));
                ui.label(egui::RichText::new(tr("Siap", "Ready")).small().color(theme::muted()));
            }
            let (pname, pmodel) = {
                let p = &self.s.providers[self.s.selected];
                (p.name.clone(), p.model.clone())
            };
            ui.label(egui::RichText::new(format!("·  {pname} · {pmodel}")).small().color(theme::muted()));
            if !self.chats[self.active].workdir.is_empty() {
                let label = egui::RichText::new(format!("{} Plan", ph::LIST_CHECKS)).small().color(if plan { theme::amber() } else { theme::muted() });
                if ui
                    .add(egui::Button::new(label).frame(plan))
                    .on_hover_text(tr("Mode Plan: agent hanya membaca dan menyusun rencana (Shift+Tab / /plan)", "Plan mode: the agent only reads and drafts a plan (Shift+Tab / /plan)"))
                    .clicked()
                {
                    self.toggle_plan();
                }
            }
            let p = &self.s.providers[self.s.selected];
            if p.thinking_budget > 0 && p.protocol == agent::Protocol::Anthropic {
                ui.label(egui::RichText::new(format!("·  {} {}", ph::BRAIN, fmt_tokens(p.thinking_budget))).small().color(theme::muted())).on_hover_text(tr("Extended thinking aktif (/think)", "Extended thinking on (/think)"));
            }
            if self.s.auto_approve {
                ui.label(egui::RichText::new(tr("·  auto-setujui aktif", "·  auto-approve on")).small().color(theme::amber()));
            }
            let c = &self.chats[self.active];
            let p = &self.s.providers[self.s.selected];
            if c.context > 0 {
                let pct = c.context * 100 / p.context_window.max(1);
                let color = if pct >= 85 { theme::amber() } else { theme::muted() };
                ui.label(egui::RichText::new(trf!("·  konteks {} ({pct}%)", "·  context {} ({pct}%)", fmt_tokens(c.context))).small().color(color))
                    .on_hover_text(trf!("Dari {} token. Ketik /compact untuk meringkas.", "Of {} tokens. Type /compact to summarize.", fmt_tokens(p.context_window)));
            }
            if c.tokens.input + c.tokens.output > 0 {
                let price = cost(p, c.tokens).map_or(String::new(), |x| format!(" · ${x:.3}"));
                let cache = if c.tokens.cache_read > 0 { format!(" · {} {}%", ph::LIGHTNING, c.tokens.cache_read * 100 / c.tokens.input.max(1)) } else { String::new() };
                ui.label(egui::RichText::new(format!("·  ↑{} ↓{}{cache}{price}", fmt_tokens(c.tokens.input), fmt_tokens(c.tokens.output))).small().color(theme::muted()))
                    .on_hover_text(tr("Token masuk / keluar sesi ini; ⚡ = bagian masukan yang dibaca dari cache (/cost untuk detail)", "Input / output tokens of this session; ⚡ = share of input read from the cache (/cost for details)"));
            }
            let files = ext::instruction_files(std::path::Path::new(&c.workdir));
            if !files.is_empty() {
                let names: Vec<&str> = files.iter().map(|f| f.0.as_str()).collect();
                ui.label(egui::RichText::new(format!("·  {} {}", ph::FILE_TEXT, names.join(" + "))).small().color(theme::muted()))
                    .on_hover_text(tr("Instruksi project yang dimuat ke agent", "Project instructions loaded into the agent"));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new(tr("Ctrl+Enter untuk kirim", "Ctrl+Enter to send")).small().color(theme::muted()));
            });
        });
        if approve_plan {
            let c = self.chat();
            c.plan = false;
            let draft = std::mem::take(&mut c.input);
            self.send_prompt(
                ctx,
                tr("Setujui rencana, silakan kerjakan.", "Plan approved, go ahead.").to_string(),
                "The plan is approved. Carry it out now. Plan mode is off, so you can change files and run commands (the user still approves each action).".to_string(),
            );
            self.chat().input = draft;
        } else if send && !busy {
            self.send(ctx);
        }
    }

    /// Approval request of the active tab, shown in place of the input (not modal, so other tabs stay reachable).
    fn approval_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut answer = None;
        let Some(p) = &self.chats[self.active].confirm else { return };
        egui::Frame::new()
            .fill(theme::card())
            .stroke(egui::Stroke::new(1.5, theme::amber()))
            .corner_radius(14)
            .inner_margin(egui::Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(ph::SHIELD_WARNING).size(22.0).color(theme::amber()));
                    ui.label(egui::RichText::new(tr("Izinkan aksi ini?", "Allow this action?")).size(17.0).strong());
                });
                ui.label(egui::RichText::new(&p.question).monospace().color(theme::text()));
                if let Some(d) = &p.diff {
                    egui::ScrollArea::vertical().max_height(ctx.content_rect().height() * 0.45).show(ui, |ui| diff_view(ui, d));
                }
                ui.horizontal(|ui| {
                    if ui.add(accent_button(tr("Izinkan", "Allow"))).clicked() {
                        answer = Some(Approval::Yes);
                    }
                    if let Some(rule) = &p.rule
                        && ui.button(tr("Selalu izinkan", "Always allow")).on_hover_text(trf!("Simpan aturan di .kodagen/permissions.json:\n{rule}", "Save a rule in .kodagen/permissions.json:\n{rule}")).clicked()
                    {
                        answer = Some(Approval::Remember);
                    }
                    if ui.button(tr("Izinkan semua (tugas ini)", "Allow all (this task)")).on_hover_text(tr("Tidak bertanya lagi sampai agent selesai", "Stop asking until the agent finishes")).clicked() {
                        answer = Some(Approval::Always);
                    }
                    if ui.add(egui::Button::new(egui::RichText::new(tr("Tolak", "Deny")).color(theme::red()))).clicked() {
                        answer = Some(Approval::No);
                    }
                });
            });
        if let Some(a) = answer {
            let _ = self.chat().confirm.take().unwrap().tx.send(a);
        }
    }

    fn empty_state(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.25);
            ui.label(egui::RichText::new(ph::SPARKLE).size(40.0).color(theme::accent()));
            let chat_only = self.chats[self.active].workdir.is_empty();
            ui.label(egui::RichText::new(if chat_only { tr("Mau ngobrol apa hari ini?", "What shall we talk about today?") } else { tr("Mau mengerjakan apa hari ini?", "What shall we work on today?") }).size(24.0).strong());
            let sub = if chat_only { tr("Chat saja: tanpa akses file atau perintah", "Chat only: no file or command access").to_string() } else { trf!("Agent bekerja di {}", "The agent works in {}", self.chats[self.active].workdir) };
            ui.label(egui::RichText::new(sub).color(theme::muted()));
            ui.add_space(16.0);
            let ideas: [&str; 3] = if chat_only {
                [tr("Jelaskan konsep ini dengan sederhana", "Explain this concept simply"), tr("Bantu saya menyusun rencana", "Help me draft a plan"), tr("Review tulisan saya", "Review my writing")]
            } else {
                [tr("Jelaskan struktur project ini", "Explain the structure of this project"), tr("Cari bug di file utama", "Find bugs in the main file"), tr("Tulis tes untuk fungsi yang ada", "Write tests for the existing functions")]
            };
            for s in ideas {
                if ui.add(egui::Button::new(s).min_size(egui::vec2(300.0, 34.0)).stroke(egui::Stroke::new(1.0, theme::border()))).clicked() {
                    self.chat().input = s.to_string();
                }
            }
            ui.add_space(16.0);
            // The composer itself, centered and narrower than the window.
            ui.allocate_ui_with_layout(egui::vec2(ui.available_width().min(640.0), 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                self.input_area(ui, ctx);
            });
        });
    }

    fn messages(&self, ui: &mut egui::Ui) {
        let chat = &self.chats[self.active];
        for (idx, line) in chat.log.iter().enumerate() {
            let (sub, line_text) = match line {
                Line::Tool(t) | Line::Output(t) => (t.starts_with("↳ "), t.trim_start_matches("↳ ")),
                _ => (false, ""),
            };
            let indent = if sub { 24.0 } else { 0.0 };
            match line {
                Line::User(t) => {
                    ui.add_space(6.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        let max = ui.available_width() * 0.75;
                        egui::Frame::new().fill(theme::accent_bg()).corner_radius(14).inner_margin(egui::Margin::symmetric(14, 10)).show(ui, |ui| {
                            ui.set_max_width(max);
                            ui.add(egui::Label::new(egui::RichText::new(t).color(theme::on_accent())).selectable(true).wrap());
                        });
                    });
                }
                Line::Assistant(t) => {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(format!("{} Kodagen", ph::SPARKLE)).small().strong().color(theme::accent()));
                    egui_commonmark::CommonMarkViewer::new().show_with_id(
                        egui::Id::unique(("md", self.active, idx)),
                        ui,
                        &mut self.md.borrow_mut(),
                        t,
                    );
                }
                Line::Tool(_) if line_text.starts_with("run_command ") => {
                    // Shell commands stay folded: one quiet line, click to see the command and its output.
                    let args = line_text.trim_start_matches("run_command ");
                    let cmd = serde_json::from_str::<serde_json::Value>(args)
                        .ok()
                        .and_then(|v| v["command"].as_str().map(String::from))
                        .unwrap_or_else(|| args.to_string());
                    let out = match chat.log.get(idx + 1) {
                        Some(Line::Output(o)) => Some(o.trim_start_matches("↳ ")),
                        _ => None,
                    };
                    let status = match out.and_then(|o| o.lines().next()) {
                        Some("exit: 0") => String::new(),
                        Some(first) if first.starts_with("exit: ") => format!("  ·  {first}"),
                        Some(_) => String::new(),
                        None if chat.busy() => tr("  ·  berjalan…", "  ·  running…").into(),
        None => String::new(),
                    };
                    let failed = !status.is_empty() && out.is_some();
                    let title = format!("{} {}{status}", ph::TERMINAL_WINDOW, truncate(cmd.lines().next().unwrap_or(""), 80));
                    let color = if failed { theme::red() } else { theme::muted() };
                    ui.horizontal(|ui| {
                        ui.add_space(indent);
                        ui.vertical(|ui| {
                            egui::CollapsingHeader::new(egui::RichText::new(title).small().monospace().color(color))
                                .id_salt(("cmd", self.active, idx))
                                .default_open(false)
                                .show(ui, |ui| {
                                    code_block(ui, &format!("$ {cmd}"));
                                    if let Some(o) = out {
                                        code_block(ui, o);
                                    }
                                });
                        });
                    });
                }
                Line::Output(_) if idx > 0 && matches!(&chat.log[idx - 1], Line::Tool(t) if t.trim_start_matches("↳ ").starts_with("run_command ")) => {}
                Line::Tool(_) => {
                    let (name, args) = line_text.split_once(' ').unwrap_or((line_text, ""));
                    ui.horizontal(|ui| {
                        ui.add_space(indent);
                        card(theme::card()).inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| {
                            ui.set_max_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                if sub {
                                    ui.label(egui::RichText::new("subagent").small().color(theme::accent()));
                                }
                                ui.label(egui::RichText::new(format!("{} {name}", ph::WRENCH)).strong().color(theme::amber()));
                                ui.label(egui::RichText::new(truncate(args, 90)).monospace().color(theme::muted())).on_hover_text(args);
                            });
                        });
                    });
                }
                Line::Output(_) => {
                    let n = line_text.lines().count();
                    ui.horizontal(|ui| {
                        ui.add_space(indent + 12.0);
                        ui.vertical(|ui| {
                            egui::CollapsingHeader::new(egui::RichText::new(trf!("Hasil · {n} baris", "Result · {n} lines")).small().color(theme::muted()))
                                .id_salt(("out", self.active, idx))
                                .default_open(n <= 4)
                                .show(ui, |ui| code_block(ui, line_text));
                        });
                    });
                }
                Line::Diff(_) => {}
                Line::Thinking(t) if !self.s.show_thinking || t.trim().is_empty() => {}
                Line::Thinking(t) => {
                    egui::CollapsingHeader::new(egui::RichText::new(format!("{} {}", ph::BRAIN, tr("Berpikir", "Thinking"))).small().color(theme::muted()))
                        .id_salt(("think", self.active, idx))
                        .default_open(false)
                        .show(ui, |ui| {
                            ui.add(egui::Label::new(egui::RichText::new(t.trim()).small().italics().color(theme::muted())).selectable(true));
                        });
                }
                Line::Notice(t) => {
                    card(theme::card()).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(egui::Label::new(egui::RichText::new(format!("{}  {t}", ph::INFO)).color(theme::muted())).selectable(true));
                    });
                }
                Line::Error(t) => {
                    egui::Frame::new()
                        .fill(theme::del_bg())
                        .stroke(egui::Stroke::new(1.0, theme::red()))
                        .corner_radius(10)
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(egui::RichText::new(format!("{}  {t}", ph::WARNING)).color(theme::red()));
                        });
                }
            }
        }
    }
}

impl App {
    /// Deletes the file of the pending session once its undo window has passed.
    fn finish_pending_delete(&mut self, ctx: &egui::Context) {
        let Some((id, at)) = self.pending_delete else { return };
        if at.elapsed() < UNDO_DELETE {
            ctx.request_repaint_after(UNDO_DELETE - at.elapsed());
            return;
        }
        self.pending_delete = None;
        if let Some(d) = sessions_dir() {
            let _ = std::fs::remove_file(d.join(format!("{id}.json")));
        }
        self.sessions = list_sessions();
    }

    /// Hides a session now; it is removed for good after the undo window (an older pending one is removed first).
    fn delete_session(&mut self, id: u64) {
        if let Some((old, _)) = self.pending_delete.take() {
            if let Some(d) = sessions_dir() {
                let _ = std::fs::remove_file(d.join(format!("{old}.json")));
            }
        }
        self.pending_delete = Some((id, std::time::Instant::now()));
    }

    fn undo_delete(&mut self) {
        self.pending_delete = None;
    }

    /// Applies theme, language and zoom from the settings (the zoom also follows Ctrl+/- changes).
    fn sync_look(&mut self, ctx: &egui::Context) {
        i18n::set_en(self.s.english);
        if self.s.light != self.applied_light {
            apply_theme(ctx, self.s.light);
            self.applied_light = self.s.light;
        }
        let z = ctx.zoom_factor();
        if (z - self.zoom_seen).abs() > 1e-3 {
            (self.s.ui_scale, self.zoom_seen) = (z, z); // changed by the keyboard
        } else if (self.s.ui_scale - z).abs() > 1e-3 {
            self.s.ui_scale = self.s.ui_scale.clamp(0.7, 1.8);
            ctx.set_zoom_factor(self.s.ui_scale);
            self.zoom_seen = self.s.ui_scale;
        }
    }
}

impl eframe::App for App {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        self.s.workdir = self.chats[self.active].workdir.clone();
        eframe::set_value(storage, "settings", &self.s);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_all();
        self.sync_look(&ctx);
        self.finish_pending_delete(&ctx);
        let busy = self.chats[self.active].busy();
        // Ctrl+T: new chat, Ctrl+1..9: switch tab, Ctrl+B: collapse sidebar.
        use egui::{Key, Modifiers};
        let (new_tab, tab, toggle_side, toggle_plan) = ui.input_mut(|i| {
            let keys = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8, Key::Num9];
            (
                i.consume_key(Modifiers::COMMAND, Key::T),
                keys.iter().position(|k| i.consume_key(Modifiers::COMMAND, *k)),
                i.consume_key(Modifiers::COMMAND, Key::B),
                i.consume_key(Modifiers::SHIFT, Key::Tab),
            )
        });
        if new_tab {
            self.new_chat();
        }
        if toggle_plan {
            self.toggle_plan();
        }
        // Pasted screenshots (Ctrl+V) and dropped files.
        let (pasted, dropped) = ctx.input(|i| {
            let pasted: Vec<_> = i.events.iter().filter_map(|e| if let egui::Event::PasteImage(img) = e { Some(img.clone()) } else { None }).collect();
            (pasted, i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect::<Vec<_>>())
        });
        for img in pasted {
            let rgba: Vec<u8> = img.pixels().iter().flat_map(|p| p.to_srgba_unmultiplied()).collect();
            let n = self.chats[self.active].attachments.len() + 1;
            match attach::from_rgba(rgba, img.width(), img.height(), &format!("screenshot-{n}.png")) {
                Ok(a) => self.chat().attachments.push(a),
                Err(e) => self.notice(trf!("Gambar ditolak: {e}", "Image rejected: {e}")),
            }
        }
        for path in dropped {
            self.attach_path(&path);
        }
        if toggle_side {
            self.s.sidebar_open = !self.s.sidebar_open;
        }
        if let Some(n) = tab.filter(|&n| n < self.chats.len()) {
            self.active = n;
        }

        let empty = self.chats[self.active].log.is_empty();
        let open = self.s.sidebar_open;
        egui::Panel::left("sidebar")
            .exact_size(if open { 270.0 } else { 56.0 })
            .resizable(false)
            .frame(egui::Frame::new().fill(theme::panel()).inner_margin(egui::Margin::symmetric(if open { 14 } else { 8 }, 8)))
            .show(ui, |ui| if open { self.sidebar(ui, &ctx) } else { self.sidebar_rail(ui) });

        egui::Panel::top("top")
            .frame(egui::Frame::new().fill(theme::bg()).inner_margin(egui::Margin::symmetric(20, 10)))
            .show(ui, |ui| self.top_bar(ui));

        // Empty chat: the composer sits in the middle of the screen; otherwise it is docked at the bottom.
        if !empty {
            egui::Panel::bottom("input")
                .frame(egui::Frame::new().fill(theme::bg()).inner_margin(egui::Margin { left: 20, right: 20, top: 4, bottom: 10 }))
                .show_separator_line(false)
                .show(ui, |ui| self.input_area(ui, &ctx));
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::bg()).inner_margin(egui::Margin::symmetric(20, 8)))
            .show(ui, |ui| {
                if empty {
                    self.empty_state(ui, &ctx);
                    return;
                }
                egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink(false).show(ui, |ui| {
                    // Keep long lines readable on wide windows.
                    let w = (ui.available_width() - 24.0).min(860.0);
                    let pad = (ui.available_width() - w) / 2.0;
                    ui.horizontal(|ui| {
                        ui.add_space(pad);
                        ui.vertical(|ui| {
                            ui.set_width(w);
                            self.messages(ui);
                            if busy && self.chats[self.active].confirm.is_none() {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(egui::RichText::new(tr("berpikir…", "thinking…")).color(theme::muted()));
                                });
                            }
                            ui.add_space(12.0);
                        });
                    });
                });
            });

        if self.show_settings {
            let mut open = true;
            egui::Window::new(tr("Pengaturan provider", "Provider settings")).open(&mut open).default_width(460.0).show(&ctx, |ui| {
                card(theme::card()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(egui::RichText::new(tr("Tampilan", "Appearance")).strong());
                    ui.horizontal(|ui| {
                        ui.label(tr("Tema", "Theme"));
                        ui.selectable_value(&mut self.s.light, false, format!("{} {}", ph::MOON, tr("Gelap", "Dark")));
                        ui.selectable_value(&mut self.s.light, true, format!("{} {}", ph::SUN, tr("Terang", "Light")));
                    });
                    ui.horizontal(|ui| {
                        ui.label(tr("Bahasa", "Language"));
                        ui.selectable_value(&mut self.s.english, false, "Indonesia");
                        ui.selectable_value(&mut self.s.english, true, "English");
                    });
                    ui.horizontal(|ui| {
                        ui.label(tr("Ukuran font / UI", "Font / UI size"));
                        ui.add(egui::Slider::new(&mut self.s.ui_scale, 0.7..=1.8).fixed_decimals(2).suffix("×"));
                        if ui.small_button(tr("Reset", "Reset")).clicked() {
                            self.s.ui_scale = 1.0;
                        }
                    });
                    ui.label(egui::RichText::new(tr("Ctrl + / Ctrl − / Ctrl 0 juga mengubah ukuran.", "Ctrl + / Ctrl − / Ctrl 0 also change the size.")).small().color(theme::muted()));
                    ui.checkbox(&mut self.s.show_thinking, tr("Tampilkan blok “Berpikir” (reasoning model)", "Show “Thinking” blocks (model reasoning)"));
                });
                ui.label(egui::RichText::new(tr("API key disimpan di file pengaturan lokal aplikasi (teks biasa).", "API keys are stored in the app's local settings file (plain text).")).color(theme::muted()));
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for p in &mut self.s.providers {
                        card(theme::card()).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(egui::RichText::new(&p.name).strong());
                            ui.label(egui::RichText::new(format!("{:?}", p.protocol)).small().color(theme::muted()));
                            egui::Grid::new(&p.name).num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                                ui.label("Base URL");
                                ui.add(egui::TextEdit::singleline(&mut p.base_url).desired_width(300.0));
                                ui.end_row();
                                ui.label("API key");
                                ui.add(egui::TextEdit::singleline(&mut p.api_key).password(true).desired_width(300.0));
                                ui.end_row();
                                ui.label("Model");
                                ui.add(egui::TextEdit::singleline(&mut p.model).desired_width(300.0));
                                ui.end_row();
                                ui.label(tr("Harga input / 1M token", "Input price / 1M tokens"));
                                ui.add(egui::DragValue::new(&mut p.price_in).speed(0.05).range(0.0..=10_000.0).prefix("$ "));
                                ui.end_row();
                                ui.label(tr("Harga output / 1M token", "Output price / 1M tokens"));
                                ui.add(egui::DragValue::new(&mut p.price_out).speed(0.05).range(0.0..=10_000.0).prefix("$ "));
                                ui.end_row();
                                ui.label(tr("Jendela konteks (token)", "Context window (tokens)"));
                                ui.add(egui::DragValue::new(&mut p.context_window).speed(1000).range(1_000..=10_000_000));
                                ui.end_row();
                                if p.protocol == agent::Protocol::Anthropic {
                                    ui.label("Extended thinking");
                                    ui.add(egui::DragValue::new(&mut p.thinking_budget).speed(250).range(0..=60_000).custom_formatter(|v, _| if v == 0.0 { tr("mati", "off").to_string() } else { format!("{v:.0}") }))
                                        .on_hover_text(tr("Anggaran token berpikir (min. 1024; 0 = mati). Juga: /think", "Thinking token budget (min. 1024; 0 = off). Also: /think"));
                                    ui.end_row();
                                }
                            });
                        });
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(format!("Kodagen v{}", update::CURRENT)).color(theme::muted()));
                    ui.checkbox(&mut self.s.no_update_check, tr("Jangan cek update saat dibuka", "Do not check for updates on start"));
                    if ui.button(tr("Cek update", "Check for updates")).clicked() {
                        self.update.check(&ctx, true);
                    }
                });
                if ui.button(tr("Reset ke default", "Reset to defaults")).clicked() {
                    let keep: Vec<_> = self.s.providers.iter().map(|p| (p.api_key.clone(), p.price_in, p.price_out, p.context_window, p.thinking_budget)).collect();
                    self.s.providers = agent::default_providers();
                    for (p, (k, pi, po, cw, tb)) in self.s.providers.iter_mut().zip(keep) {
                        (p.api_key, p.price_in, p.price_out, p.context_window, p.thinking_budget) = (k, pi, po, cw, tb);
                    }
                }
            });
            self.show_settings = open;
        }

        if self.ext.open {
            self.ext_window(&ctx);
        }
        if self.mcp.open {
            self.mcp_window(&ctx);
        }

    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([820.0, 520.0])
            .with_title(format!("Kodagen v{}", update::CURRENT)),
        ..Default::default()
    };
    eframe::run_native(
        "Kodagen",
        options,
        Box::new(|cc| {
            Ok(Box::new(App::new(cc)))
        }),
    )
}
