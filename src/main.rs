#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")] // no console window on Windows release builds
mod agent;
mod ext;
mod update;

use agent::{Approval, Event, Msg, Provider};
use eframe::egui;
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
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Line {
    User(String),
    Assistant(String),
    Tool(String),
    Output(String),
    Diff(String),
    Error(String),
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
                Event::Diff(d) => self.log.push(Line::Diff(d)),
                Event::Error(e) => self.log.push(Line::Error(e)),
                Event::Confirm(question, diff, tx) => self.confirm = Some(Pending { question, diff, tx }),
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
        let Some(Msg::User(first)) = self.history.first() else { return };
        self.title = first.lines().next().unwrap_or("").chars().take(60).collect();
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
        Some(Chat { id: Some(s.id), title: s.title, workdir: s.workdir, extra_dirs: s.extra_dirs, history: s.history, log: s.log, ..Default::default() })
    }
}

struct App {
    s: Settings,
    chats: Vec<Chat>,
    active: usize,
    show_settings: bool,
    sessions: Vec<SessionInfo>,
    ext: ExtPanel,
    md: std::cell::RefCell<egui_commonmark::CommonMarkCache>,
    update: update::State,
}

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
        let mut update = update::State::default();
        update::cleanup_old_exe();
        if !s.no_update_check {
            update.check(&cc.egui_ctx, false);
        }
        Self {
            chats: vec![Chat::new(s.workdir.clone())],
            active: 0,
            s,
            show_settings: false,
            sessions: list_sessions(),
            ext: ExtPanel { global: true, ..Default::default() },
            md: Default::default(),
            update,
        }
    }

    fn chat(&mut self) -> &mut Chat {
        &mut self.chats[self.active]
    }

    fn send(&mut self, ctx: &egui::Context) {
        let p = self.s.providers[self.s.selected].clone();
        let (auto_approve, disabled) = (self.s.auto_approve, self.s.disabled.clone());
        let c = &mut self.chats[self.active];
        let text = c.input.trim().to_string();
        if text.is_empty() || c.busy() {
            return;
        }
        if p.api_key.is_empty() && !p.base_url.contains("localhost") {
            c.log.push(Line::Error(format!("API key untuk {} belum diisi (buka ⚙ Pengaturan).", p.name)));
            return;
        }
        let workdir = PathBuf::from(&c.workdir);
        if !workdir.is_dir() {
            c.log.push(Line::Error("Working folder tidak ditemukan.".into()));
            return;
        }
        let wd = c.workdir.clone();
        let extra_dirs = c.extra_dirs.iter().map(PathBuf::from).filter(|d| d.is_dir()).collect();
        c.input.clear();
        if c.title.is_empty() {
            c.title = text.lines().next().unwrap_or("").chars().take(60).collect();
        }
        c.log.push(Line::User(text.clone()));
        c.history.push(Msg::User(text));
        let job = agent::Job {
            provider: p,
            workdir: workdir.canonicalize().unwrap_or(workdir),
            extra_dirs,
            history: c.history.clone(),
            auto_approve,
            sub: false,
            disabled,
            agent_prompt: None,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        c.rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || agent::run(job, tx, move || ctx.request_repaint()));
        self.add_project(wd);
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
            self.chat().log.push(Line::Error("Riwayat tidak bisa dibuka.".into()));
            return;
        };
        if self.chat().is_blank() {
            *self.chat() = c;
        } else {
            self.chats.push(c);
            self.active = self.chats.len() - 1;
        }
    }

    /// New chat in the active chat's folder.
    fn new_chat(&mut self) {
        let wd = self.chat().workdir.clone();
        self.new_chat_in(wd);
    }

    /// New chat in `dir`; reuses the active tab if it is still blank.
    fn new_chat_in(&mut self, dir: String) {
        if !self.s.expanded.iter().any(|d| same_dir(d, &dir)) {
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
        if let Some(p) = rfd::FileDialog::new().set_directory(&start).pick_folder() {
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
            e.status = r.unwrap_or_else(|err| format!("⚠ {err}"));
            e.installing = None;
            e.items = ext::list(&workdir);
        }
        let mut open = e.open;
        egui::Window::new("Skill & Agent").open(&mut open).default_width(520.0).show(ctx, |ui| {
            ui.label("Install dari URL git, owner/repo GitHub, link GitHub .../tree/..., atau path folder lokal:");
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut e.source).hint_text("anthropics/skills").desired_width(300.0));
                if ui.button("📁").on_hover_text("Pilih folder lokal").clicked()
                    && let Some(p) = rfd::FileDialog::new().pick_folder()
                {
                    e.source = p.display().to_string();
                }
                let can = e.installing.is_none() && !e.source.trim().is_empty();
                if ui.add_enabled(can, egui::Button::new("⬇ Install")).clicked() {
                    let root = if e.global { ext::global_root() } else { Some(ext::project_root(&workdir)) };
                    let (tx, rx) = std::sync::mpsc::channel();
                    let (src, ctx2) = (e.source.trim().to_string(), ctx.clone());
                    std::thread::spawn(move || {
                        let r = root.ok_or("folder home tidak ditemukan".to_string()).and_then(|r| ext::install(&src, &r));
                        let _ = tx.send(r);
                        ctx2.request_repaint();
                    });
                    e.installing = Some(rx);
                    e.status = "Menginstall…".into();
                }
            });
            ui.horizontal(|ui| {
                ui.label("Pasang ke:");
                ui.radio_value(&mut e.global, true, "Global (~/.kodagen, semua project)");
                ui.radio_value(&mut e.global, false, "Project ini (.kodagen)");
            });
            if !e.status.is_empty() {
                ui.label(&e.status);
            }
            ui.separator();
            if e.items.is_empty() {
                ui.weak("Belum ada skill atau agent.");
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
                        if ui.small_button("🗑").on_hover_text(i.path.display().to_string()).clicked() {
                            remove = Some(idx);
                        }
                        ui.end_row();
                    }
                });
            });
            if let Some(idx) = remove {
                let i = &e.items[idx];
                e.status = match i.remove() {
                    Ok(()) => format!("Dihapus: {}", i.name),
                    Err(err) => format!("⚠ Gagal menghapus {}: {err}", i.name),
                };
                e.items = ext::list(&workdir);
            }
            ui.separator();
            ui.weak("Skill: <root>/skills/<nama>/SKILL.md · Agent: <root>/agents/<nama>.md (front matter name + description, isi = instruksi).");
        });
        self.ext.open = open;
    }
}

// ---------- look & feel ----------

mod theme {
    use eframe::egui::Color32;
    pub const BG: Color32 = Color32::from_rgb(0x13, 0x14, 0x19);
    pub const PANEL: Color32 = Color32::from_rgb(0x19, 0x1b, 0x22);
    pub const CARD: Color32 = Color32::from_rgb(0x21, 0x24, 0x2d);
    pub const CODE: Color32 = Color32::from_rgb(0x0f, 0x10, 0x14);
    pub const BORDER: Color32 = Color32::from_rgb(0x2c, 0x30, 0x3b);
    pub const TEXT: Color32 = Color32::from_rgb(0xc9, 0xcc, 0xd4);
    pub const MUTED: Color32 = Color32::from_rgb(0x8a, 0x8f, 0x9e);
    pub const ACCENT: Color32 = Color32::from_rgb(0x8b, 0x7c, 0xf6);
    pub const ACCENT_BG: Color32 = Color32::from_rgb(0x34, 0x2f, 0x5c);
    pub const GREEN: Color32 = Color32::from_rgb(0x5f, 0xd3, 0x8d);
    pub const RED: Color32 = Color32::from_rgb(0xf2, 0x7a, 0x7a);
    pub const AMBER: Color32 = Color32::from_rgb(0xf0, 0xb4, 0x4c);
    pub const ADD_BG: Color32 = Color32::from_rgb(0x17, 0x33, 0x24);
    pub const DEL_BG: Color32 = Color32::from_rgb(0x3d, 0x1c, 0x20);
}

fn apply_theme(ctx: &egui::Context) {
    use egui::{CornerRadius, FontFamily::*, FontId, Stroke, TextStyle};
    ctx.set_theme(egui::Theme::Dark);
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
        v.dark_mode = true;
        v.panel_fill = theme::BG;
        v.window_fill = theme::PANEL;
        v.window_stroke = Stroke::new(1.0, theme::BORDER);
        v.window_corner_radius = CornerRadius::same(12);
        v.menu_corner_radius = CornerRadius::same(10);
        v.extreme_bg_color = theme::CODE;
        v.faint_bg_color = theme::CARD;
        v.hyperlink_color = theme::ACCENT;
        v.selection.bg_fill = theme::ACCENT_BG;
        v.selection.stroke = Stroke::new(1.0, theme::ACCENT);
        for (w, fill) in [
            (&mut v.widgets.noninteractive, theme::PANEL),
            (&mut v.widgets.inactive, lighten(theme::CARD)),
            (&mut v.widgets.hovered, lighten(lighten(theme::CARD))),
            (&mut v.widgets.active, theme::ACCENT_BG),
            (&mut v.widgets.open, theme::CARD),
        ] {
            w.corner_radius = CornerRadius::same(8);
            w.weak_bg_fill = fill;
            w.bg_fill = fill;
        }
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, theme::BORDER);
        // Body text vs. **strong** text (egui has no bold face; strong = brighter color).
        v.widgets.noninteractive.fg_stroke.color = theme::TEXT;
        v.widgets.inactive.fg_stroke.color = theme::TEXT;
        v.widgets.hovered.fg_stroke.color = egui::Color32::WHITE;
        v.widgets.active.fg_stroke.color = egui::Color32::WHITE;
        v.widgets.inactive.bg_stroke = Stroke::NONE;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, theme::BORDER);
    });
}

fn lighten(c: egui::Color32) -> egui::Color32 {
    egui::Color32::from_rgb(c.r().saturating_add(14), c.g().saturating_add(14), c.b().saturating_add(18))
}

fn card(fill: egui::Color32) -> egui::Frame {
    egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(10)
        .inner_margin(egui::Margin::symmetric(12, 10))
}

fn accent_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(egui::RichText::new(text).color(egui::Color32::WHITE).strong()).fill(theme::ACCENT)
}

fn section_label(ui: &mut egui::Ui, text: &str) {
    ui.add_space(6.0);
    ui.label(egui::RichText::new(text).small().color(theme::MUTED).strong());
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_string() } else { format!("{}…", s.chars().take(n).collect::<String>()) }
}

/// Code block on a dark background.
fn code_block(ui: &mut egui::Ui, text: &str) {
    egui::Frame::new()
        .fill(theme::CODE)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(egui::Label::new(egui::RichText::new(text.trim_end()).monospace().color(theme::TEXT)).selectable(true));
        });
}

/// Line diff: first line is the path, then "- " / "+ " / "  " lines with tinted backgrounds.
fn diff_view(ui: &mut egui::Ui, d: &str) {
    let mut lines = d.lines();
    let path = lines.next().unwrap_or("");
    egui::Frame::new()
        .fill(theme::CODE)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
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
                ui.label(egui::RichText::new(format!("+{add}")).color(theme::GREEN).small());
                ui.label(egui::RichText::new(format!("−{del}")).color(theme::RED).small());
            });
            let mut job = egui::text::LayoutJob::default();
            let font = egui::FontId::monospace(13.0);
            for line in lines {
                let (color, background) = match line.chars().next() {
                    Some('+') => (theme::GREEN, theme::ADD_BG),
                    Some('-') => (theme::RED, theme::DEL_BG),
                    _ => (theme::MUTED, egui::Color32::TRANSPARENT),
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
        p.rect_filled(rect, 8, if selected { theme::ACCENT_BG } else { theme::CARD });
    }
    let mut hit = None;
    if resp.hovered() {
        for (i, icon) in icons.iter().enumerate() {
            let r = egui::Rect::from_min_size(rect.right_top() - egui::vec2(26.0 * (i + 1) as f32, 0.0), egui::vec2(26.0, 30.0));
            let over = resp.hover_pos().is_some_and(|pos| r.contains(pos));
            let c = if over { if *icon == "🗑" || *icon == "✕" { theme::RED } else { egui::Color32::WHITE } } else { theme::MUTED };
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
    let (main, icon, resp) = side_row(ui, false, &["✕", "＋"]);
    let rect = resp.rect;
    let p = ui.painter();
    let name = dir_name(dir);
    let color = if has_active { egui::Color32::WHITE } else { theme::TEXT };
    let galley = p.layout_no_wrap(truncate(&name, 22), egui::FontId::proportional(14.5), color);
    let pos = rect.left_center() + egui::vec2(8.0, -galley.size().y / 2.0);
    let end = pos.x + galley.size().x;
    p.galley(pos, galley, color);
    // Chevron, drawn with lines so it doesn't depend on font glyphs.
    let c = egui::pos2(end + 12.0, rect.center().y);
    let st = egui::Stroke::new(1.6, theme::MUTED);
    if open {
        p.line_segment([c + egui::vec2(-4.0, -2.0), c + egui::vec2(0.0, 2.0)], st);
        p.line_segment([c + egui::vec2(0.0, 2.0), c + egui::vec2(4.0, -2.0)], st);
    } else {
        p.line_segment([c + egui::vec2(-2.0, -4.0), c + egui::vec2(2.0, 0.0)], st);
        p.line_segment([c + egui::vec2(2.0, 0.0), c + egui::vec2(-2.0, 4.0)], st);
    }
    resp.on_hover_text(format!("{dir}\n＋ sesi baru · ✕ hapus dari daftar (file tidak dihapus)"));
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
            let (main, icon, resp) = side_row(ui, i == self.active, if can_close { &["✕"] } else { &[] });
            let p = ui.painter();
            // Status: ! = waiting for approval, spinner = running, dot = open & idle.
            let dot = resp.rect.left_center() + egui::vec2(24.0, 0.0);
            if c.confirm.is_some() {
                p.circle_filled(dot, 7.0, theme::AMBER);
                p.text(dot, egui::Align2::CENTER_CENTER, "!", egui::FontId::proportional(11.0), theme::BG);
            } else if c.busy() {
                let t = ui.input(|i| i.time) as f32 * 4.0;
                p.circle_stroke(dot, 5.5, egui::Stroke::new(1.0, theme::BORDER));
                p.line_segment([dot, dot + 5.5 * egui::vec2(t.cos(), t.sin())], egui::Stroke::new(2.0, theme::ACCENT));
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
            } else {
                p.circle_filled(dot, 3.5, if c.log.is_empty() { theme::BORDER } else { theme::GREEN });
            }
            let color = if i == self.active { egui::Color32::WHITE } else { theme::TEXT };
            p.text(resp.rect.left_center() + egui::vec2(36.0, 0.0), egui::Align2::LEFT_CENTER, truncate(c.title(), 22), egui::FontId::proportional(13.5), color);
            let tip = if c.confirm.is_some() { "Menunggu izin Anda" } else if c.busy() { "Agent sedang bekerja" } else { "Terbuka" };
            let key = if i < 9 { format!(" · Ctrl+{}", i + 1) } else { String::new() };
            resp.on_hover_text(format!("{}\n{tip}{key}", c.title()));
            if main {
                *act = Some(SideAct::Switch(i));
            } else if icon == Some(0) {
                *act = Some(SideAct::Close(i));
            }
        }
        for s in &self.sessions {
            if !filter(&s.workdir) || self.chats.iter().any(|c| c.id == Some(s.id)) {
                continue;
            }
            any = true;
            let (main, icon, resp) = side_row(ui, false, &["🗑"]);
            ui.painter().text(resp.rect.left_center() + egui::vec2(36.0, 0.0), egui::Align2::LEFT_CENTER, truncate(&s.title, 22), egui::FontId::proportional(13.5), theme::MUTED);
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
                ui.label(egui::RichText::new("Belum ada sesi").small().color(theme::MUTED));
            });
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("◆").size(22.0).color(theme::ACCENT));
            ui.label(egui::RichText::new("Kodagen").size(20.0).strong());
        });
        ui.label(egui::RichText::new("coding agent, API key Anda sendiri").small().color(theme::MUTED));
        ui.add_space(8.0);
        let w = ui.available_width();
        if ui.add(accent_button("＋  Chat baru").min_size(egui::vec2(w, 34.0))).on_hover_text("Ctrl+T").clicked() {
            self.new_chat();
        }
        self.update.banner(ui, ctx);

        ui.horizontal(|ui| {
            section_label(ui, "PROJECT");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("＋").on_hover_text("Tambah project (pilih folder)").clicked() {
                    self.pick_project();
                }
            });
        });
        let bottom_h = 110.0;
        let mut act = None;
        egui::ScrollArea::vertical().max_height((ui.available_height() - bottom_h).max(60.0)).show(ui, |ui| {
            if self.s.projects.is_empty() {
                ui.label(egui::RichText::new("Belum ada project. Klik ＋ untuk memilih folder.").color(theme::MUTED));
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
            // Sessions whose folder is not (or no longer) a project.
            let projects = &self.s.projects;
            let orphan = |d: &str| !projects.iter().any(|p| same_dir(p, d));
            if self.chats.iter().any(|c| orphan(&c.workdir) && !c.is_blank()) || self.sessions.iter().any(|s| orphan(&s.workdir)) {
                section_label(ui, "LAINNYA");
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
            Some(SideAct::Delete(id)) => {
                if let Some(d) = sessions_dir() {
                    let _ = std::fs::remove_file(d.join(format!("{id}.json")));
                }
                self.sessions = list_sessions();
            }
            None => {}
        }

        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            ui.add_space(8.0);
            let w = ui.available_width();
            if ui.add(egui::Button::new("⚙  Pengaturan provider").min_size(egui::vec2(w, 30.0))).clicked() {
                self.show_settings = !self.show_settings;
            }
            if ui.add(egui::Button::new("🧩  Skill & Agent").min_size(egui::vec2(w, 30.0))).clicked() {
                self.ext.open = !self.ext.open;
                self.ext.items = ext::list(std::path::Path::new(&self.chats[self.active].workdir));
            }
            ui.checkbox(&mut self.s.auto_approve, "Auto-setujui semua aksi")
                .on_hover_text("Tulis file dan perintah shell dijalankan tanpa bertanya");
        });
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(truncate(self.chats[self.active].title(), 50)).size(16.0).strong());
            // Folder of this session + extra folders (like Claude Code's /add-dir).
            let c = &mut self.chats[self.active];
            let n = c.extra_dirs.len();
            let label = if n == 0 { format!("📁 {}", dir_name(&c.workdir)) } else { format!("📁 {} +{n}", dir_name(&c.workdir)) };
            ui.add_enabled_ui(!c.busy(), |ui| {
                ui.menu_button(egui::RichText::new(label).color(theme::MUTED), |ui| {
                    ui.label(egui::RichText::new("Folder kerja").small().color(theme::MUTED));
                    ui.label(egui::RichText::new(&c.workdir).monospace());
                    ui.separator();
                    ui.label(egui::RichText::new("Folder tambahan (agent boleh baca/tulis di sini juga)").small().color(theme::MUTED));
                    let mut remove = None;
                    for (i, d) in c.extra_dirs.iter().enumerate() {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(d).monospace());
                            if ui.small_button("✕").clicked() {
                                remove = Some(i);
                            }
                        });
                    }
                    if let Some(i) = remove {
                        c.extra_dirs.remove(i);
                    }
                    if ui.button("＋ Tambah folder…").clicked()
                        && let Some(p) = rfd::FileDialog::new().set_directory(&c.workdir).pick_folder()
                    {
                        let d = p.display().to_string();
                        if !same_dir(&d, &c.workdir) && !c.extra_dirs.iter().any(|x| same_dir(x, &d)) {
                            c.extra_dirs.push(d);
                        }
                    }
                });
            });
            // Background tabs waiting for approval: one click jumps there.
            let waiting: Vec<usize> = (0..self.chats.len()).filter(|&i| i != self.active && self.chats[i].confirm.is_some()).collect();
            if let Some(&i) = waiting.first() {
                let label = egui::RichText::new(format!("🛡 {} sesi menunggu izin", waiting.len())).color(theme::BG).strong();
                if ui.add(egui::Button::new(label).fill(theme::AMBER)).on_hover_text(self.chats[i].title()).clicked() {
                    self.active = i;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add(egui::TextEdit::singleline(&mut self.s.providers[self.s.selected].model).desired_width(170.0))
                    .on_hover_text("Model");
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

    fn input_area(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let busy = self.chats[self.active].busy();
        if self.chats[self.active].confirm.is_some() {
            self.approval_card(ui, ctx);
            return;
        }
        ui.add_space(6.0);
        let mut send = false;
        egui::Frame::new()
            .fill(theme::CARD)
            .stroke(egui::Stroke::new(1.0, if busy { theme::BORDER } else { theme::ACCENT_BG }))
            .corner_radius(14)
            .inner_margin(egui::Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let edit = ui.add(
                        egui::TextEdit::multiline(&mut self.chats[self.active].input)
                            .hint_text("Minta agent melakukan sesuatu…")
                            .frame(egui::Frame::NONE)
                            .desired_rows(2)
                            .desired_width(ui.available_width() - 48.0),
                    );
                    send |= edit.has_focus() && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::Enter));
                    let b = if busy { egui::Button::new("⏳").min_size(egui::vec2(40.0, 40.0)) } else { accent_button("➤").min_size(egui::vec2(40.0, 40.0)) };
                    send |= ui.add_enabled(!busy, b.corner_radius(20)).on_hover_text("Kirim (Ctrl+Enter)").clicked();
                });
            });
        ui.horizontal(|ui| {
            if busy {
                ui.spinner();
                ui.label(egui::RichText::new("Agent bekerja…").small().color(theme::ACCENT));
            } else {
                ui.label(egui::RichText::new("●").small().color(theme::GREEN));
                ui.label(egui::RichText::new("Siap").small().color(theme::MUTED));
            }
            let p = &self.s.providers[self.s.selected];
            ui.label(egui::RichText::new(format!("·  {} · {}", p.name, p.model)).small().color(theme::MUTED));
            if self.s.auto_approve {
                ui.label(egui::RichText::new("·  auto-setujui aktif").small().color(theme::AMBER));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new("Ctrl+Enter untuk kirim").small().color(theme::MUTED));
            });
        });
        if send && !busy {
            self.send(ctx);
        }
    }

    /// Approval request of the active tab, shown in place of the input (not modal, so other tabs stay reachable).
    fn approval_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut answer = None;
        let Some(p) = &self.chats[self.active].confirm else { return };
        egui::Frame::new()
            .fill(theme::CARD)
            .stroke(egui::Stroke::new(1.5, theme::AMBER))
            .corner_radius(14)
            .inner_margin(egui::Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("🛡").size(20.0).color(theme::AMBER));
                    ui.label(egui::RichText::new("Izinkan aksi ini?").size(17.0).strong());
                });
                ui.label(egui::RichText::new(&p.question).monospace().color(theme::TEXT));
                if let Some(d) = &p.diff {
                    egui::ScrollArea::vertical().max_height(ctx.content_rect().height() * 0.45).show(ui, |ui| diff_view(ui, d));
                }
                ui.horizontal(|ui| {
                    if ui.add(accent_button("Izinkan")).clicked() {
                        answer = Some(Approval::Yes);
                    }
                    if ui.button("Izinkan semua (tugas ini)").on_hover_text("Tidak bertanya lagi sampai agent selesai").clicked() {
                        answer = Some(Approval::Always);
                    }
                    if ui.add(egui::Button::new(egui::RichText::new("Tolak").color(theme::RED))).clicked() {
                        answer = Some(Approval::No);
                    }
                });
            });
        if let Some(a) = answer {
            let _ = self.chat().confirm.take().unwrap().tx.send(a);
        }
    }

    fn empty_state(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.25);
            ui.label(egui::RichText::new("◆").size(40.0).color(theme::ACCENT));
            ui.label(egui::RichText::new("Mau mengerjakan apa hari ini?").size(24.0).strong());
            ui.label(egui::RichText::new(format!("Agent bekerja di {}", self.chats[self.active].workdir)).color(theme::MUTED));
            ui.add_space(16.0);
            for s in ["Jelaskan struktur project ini", "Cari bug di file utama", "Tulis tes untuk fungsi yang ada"] {
                if ui.add(egui::Button::new(s).min_size(egui::vec2(300.0, 34.0)).stroke(egui::Stroke::new(1.0, theme::BORDER))).clicked() {
                    self.chat().input = s.to_string();
                }
            }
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
                        egui::Frame::new().fill(theme::ACCENT_BG).corner_radius(14).inner_margin(egui::Margin::symmetric(14, 10)).show(ui, |ui| {
                            ui.set_max_width(max);
                            ui.add(egui::Label::new(egui::RichText::new(t).color(egui::Color32::WHITE)).selectable(true).wrap());
                        });
                    });
                }
                Line::Assistant(t) => {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new("◆ Kodagen").small().strong().color(theme::ACCENT));
                    egui_commonmark::CommonMarkViewer::new().show_with_id(
                        egui::Id::unique(("md", self.active, idx)),
                        ui,
                        &mut self.md.borrow_mut(),
                        t,
                    );
                }
                Line::Tool(_) => {
                    let (name, args) = line_text.split_once(' ').unwrap_or((line_text, ""));
                    ui.horizontal(|ui| {
                        ui.add_space(indent);
                        card(theme::CARD).inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| {
                            ui.set_max_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                if sub {
                                    ui.label(egui::RichText::new("subagent").small().color(theme::ACCENT));
                                }
                                ui.label(egui::RichText::new(format!("🔧 {name}")).strong().color(theme::AMBER));
                                ui.label(egui::RichText::new(truncate(args, 90)).monospace().color(theme::MUTED)).on_hover_text(args);
                            });
                        });
                    });
                }
                Line::Output(_) => {
                    let n = line_text.lines().count();
                    ui.horizontal(|ui| {
                        ui.add_space(indent + 12.0);
                        ui.vertical(|ui| {
                            egui::CollapsingHeader::new(egui::RichText::new(format!("Hasil · {n} baris")).small().color(theme::MUTED))
                                .id_salt(("out", self.active, idx))
                                .default_open(n <= 4)
                                .show(ui, |ui| code_block(ui, line_text));
                        });
                    });
                }
                Line::Diff(d) => diff_view(ui, d),
                Line::Error(t) => {
                    egui::Frame::new()
                        .fill(theme::DEL_BG)
                        .stroke(egui::Stroke::new(1.0, theme::RED))
                        .corner_radius(10)
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(egui::RichText::new(format!("⚠  {t}")).color(theme::RED));
                        });
                }
            }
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
        let busy = self.chats[self.active].busy();
        // Ctrl+T: new chat, Ctrl+1..9: switch tab.
        use egui::{Key, Modifiers};
        let (new_tab, tab) = ui.input_mut(|i| {
            let keys = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8, Key::Num9];
            (i.consume_key(Modifiers::COMMAND, Key::T), keys.iter().position(|k| i.consume_key(Modifiers::COMMAND, *k)))
        });
        if new_tab {
            self.new_chat();
        }
        if let Some(n) = tab.filter(|&n| n < self.chats.len()) {
            self.active = n;
        }

        egui::Panel::left("sidebar")
            .exact_size(270.0)
            .resizable(false)
            .frame(egui::Frame::new().fill(theme::PANEL).inner_margin(egui::Margin::symmetric(14, 8)))
            .show(ui, |ui| self.sidebar(ui, &ctx));

        egui::Panel::top("top")
            .frame(egui::Frame::new().fill(theme::BG).inner_margin(egui::Margin::symmetric(20, 10)))
            .show(ui, |ui| self.top_bar(ui));

        egui::Panel::bottom("input")
            .frame(egui::Frame::new().fill(theme::BG).inner_margin(egui::Margin { left: 20, right: 20, top: 4, bottom: 10 }))
            .show_separator_line(false)
            .show(ui, |ui| self.input_area(ui, &ctx));

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::BG).inner_margin(egui::Margin::symmetric(20, 8)))
            .show(ui, |ui| {
                if self.chats[self.active].log.is_empty() {
                    self.empty_state(ui);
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
                                    ui.label(egui::RichText::new("berpikir…").color(theme::MUTED));
                                });
                            }
                            ui.add_space(12.0);
                        });
                    });
                });
            });

        if self.show_settings {
            let mut open = true;
            egui::Window::new("Pengaturan provider").open(&mut open).default_width(460.0).show(&ctx, |ui| {
                ui.label(egui::RichText::new("API key disimpan di file pengaturan lokal aplikasi (teks biasa).").color(theme::MUTED));
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for p in &mut self.s.providers {
                        card(theme::CARD).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(egui::RichText::new(&p.name).strong());
                            ui.label(egui::RichText::new(format!("{:?}", p.protocol)).small().color(theme::MUTED));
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
                            });
                        });
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(format!("Kodagen v{}", update::CURRENT)).color(theme::MUTED));
                    ui.checkbox(&mut self.s.no_update_check, "Jangan cek update saat dibuka");
                    if ui.button("Cek update").clicked() {
                        self.update.check(&ctx, true);
                    }
                });
                if ui.button("Reset ke default").clicked() {
                    let keys: Vec<String> = self.s.providers.iter().map(|p| p.api_key.clone()).collect();
                    self.s.providers = agent::default_providers();
                    for (p, k) in self.s.providers.iter_mut().zip(keys) {
                        p.api_key = k;
                    }
                }
            });
            self.show_settings = open;
        }

        if self.ext.open {
            self.ext_window(&ctx);
        }

    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([820.0, 520.0])
            .with_title("Kodagen"),
        ..Default::default()
    };
    eframe::run_native(
        "Kodagen",
        options,
        Box::new(|cc| {
            apply_theme(&cc.egui_ctx);
            Ok(Box::new(App::new(cc)))
        }),
    )
}
