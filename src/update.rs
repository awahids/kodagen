//! Auto-update from GitHub Releases.
//!
//! On startup Kodagen asks `api.github.com/repos/<REPO>/releases/latest`. If the tag (e.g. `v0.3.0`) is newer
//! than this build, the sidebar offers an update: it downloads the release asset for this platform
//! (`kodagen-<os>-<arch>[.exe]`, built by .github/workflows/release.yml), swaps it in for the running
//! executable and offers a restart.
use eframe::egui;
use serde_json::Value;
use std::sync::mpsc::Receiver;

/// GitHub `owner/repo` holding the releases. The env var KODAGEN_UPDATE_REPO overrides it (handy for testing).
pub const REPO: &str = "awahids/kodagen";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

pub struct Release {
    pub version: String,
    pub page: String,
    /// Download URL of this platform's binary, if the release has one.
    pub asset: Option<String>,
}

#[derive(Default)]
pub enum State {
    #[default]
    Idle,
    Checking(Receiver<Result<Option<Release>, String>>, bool),
    Available(Release),
    Installing(Receiver<Result<std::path::PathBuf, String>>),
    /// Path of the new executable (current_exe() would now point at the renamed old file on Linux).
    Installed(std::path::PathBuf),
    /// Message shown after a manual check (up to date / error).
    Note(String),
}

fn repo() -> String {
    std::env::var("KODAGEN_UPDATE_REPO").unwrap_or_else(|_| REPO.to_string())
}

pub fn asset_name() -> String {
    use std::env::consts::{ARCH, EXE_SUFFIX, OS};
    format!("kodagen-{OS}-{ARCH}{EXE_SUFFIX}")
}

/// "v1.2.3" / "1.2.3-beta" -> [1, 2, 3]; missing parts count as 0.
fn parse(v: &str) -> [u64; 3] {
    let core = v.trim().trim_start_matches(['v', 'V']).split(['-', '+']).next().unwrap_or("");
    let mut out = [0; 3];
    for (o, p) in out.iter_mut().zip(core.split('.')) {
        *o = p.parse().unwrap_or(0);
    }
    out
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    parse(latest) > parse(current)
}

fn http() -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(std::time::Duration::from_secs(300))).build().into()
}

fn latest() -> Result<Option<Release>, String> {
    let url = format!("{}/repos/{}/releases/latest", api_base(), repo());
    let mut resp = http()
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "kodagen-updater")
        .call()
        .map_err(|e| match e {
            ureq::Error::StatusCode(404) => format!("Belum ada rilis di github.com/{}", repo()),
            e => e.to_string(),
        })?;
    let v: Value = resp.body_mut().read_json().map_err(|e| e.to_string())?;
    let tag = v["tag_name"].as_str().unwrap_or("");
    if !is_newer(tag, CURRENT) {
        return Ok(None);
    }
    let want = asset_name();
    let asset = v["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["name"].as_str() == Some(&want))
        .and_then(|a| a["browser_download_url"].as_str())
        .map(String::from);
    Ok(Some(Release {
        version: tag.trim_start_matches('v').to_string(),
        page: v["html_url"].as_str().unwrap_or("").to_string(),
        asset,
    }))
}

fn api_base() -> String {
    std::env::var("KODAGEN_UPDATE_API").unwrap_or_else(|_| "https://api.github.com".into())
}

/// Downloads `url` and replaces the running executable. The old one is kept as `<exe>.old`
/// (Windows can't delete a running exe, but can rename it) and removed on next start.
fn install(url: &str) -> Result<std::path::PathBuf, String> {
    let bytes = http()
        .get(url)
        .header("User-Agent", "kodagen-updater")
        .call()
        .map_err(|e| e.to_string())?
        .body_mut()
        .with_config()
        .limit(200 * 1024 * 1024)
        .read_to_vec()
        .map_err(|e| e.to_string())?;
    if bytes.len() < 1024 * 1024 {
        return Err(format!("file unduhan terlalu kecil ({} byte), dibatalkan", bytes.len()));
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let new = exe.with_extension("new");
    std::fs::write(&new, &bytes).map_err(|e| format!("tidak bisa menulis {}: {e}", new.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    let old = exe.with_extension("old");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&exe, &old).map_err(|e| format!("tidak bisa mengganti {}: {e}", exe.display()))?;
    if let Err(e) = std::fs::rename(&new, &exe) {
        let _ = std::fs::rename(&old, &exe); // put the working binary back
        return Err(e.to_string());
    }
    Ok(exe)
}

pub fn cleanup_old_exe() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(exe.with_extension("old"));
    }
}

impl State {
    /// Starts a background check. `manual` checks also report "up to date" and errors.
    pub fn check(&mut self, ctx: &egui::Context, manual: bool) {
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(latest());
            ctx.request_repaint();
        });
        *self = State::Checking(rx, manual);
    }

    /// Sidebar card (drawn bottom-up). Shows nothing when there is nothing to say.
    pub fn banner(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        use crate::theme;
        match self {
            State::Checking(rx, manual) => match rx.try_recv() {
                Ok(Ok(Some(r))) => *self = State::Available(r),
                Ok(Ok(None)) if *manual => *self = State::Note(crate::trf!("Kodagen v{CURRENT} sudah versi terbaru.", "Kodagen v{CURRENT} is up to date.")),
                Ok(Err(e)) if *manual => *self = State::Note(crate::trf!("Cek update gagal: {e}", "Update check failed: {e}")),
                Ok(_) => *self = State::Idle,
                Err(_) => {}
            },
            State::Installing(rx) => match rx.try_recv() {
                Ok(Ok(exe)) => *self = State::Installed(exe),
                Ok(Err(e)) => *self = State::Note(crate::trf!("Update gagal: {e}", "Update failed: {e}")),
                Err(_) => {}
            },
            _ => {}
        }
        if matches!(self, State::Idle | State::Checking(..)) {
            return;
        }
        let mut next = None;
        crate::card(theme::accent_bg()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            match self {
                State::Available(r) => {
                    ui.label(egui::RichText::new(format!("{} {}", egui_phosphor::regular::ARROW_CIRCLE_UP, crate::trf!("Versi baru v{} tersedia", "New version v{} available", r.version))).strong().color(theme::on_accent()));
                    ui.label(egui::RichText::new(crate::trf!("Sekarang v{CURRENT}", "Current v{CURRENT}")).small().color(theme::muted()));
                    ui.horizontal(|ui| {
                        if let Some(url) = &r.asset {
                            if ui.add(crate::accent_button(crate::tr("Update sekarang", "Update now"))).clicked() {
                                let (tx, rx) = std::sync::mpsc::channel();
                                let (url, ctx) = (url.clone(), ctx.clone());
                                std::thread::spawn(move || {
                                    let _ = tx.send(install(&url));
                                    ctx.request_repaint();
                                });
                                next = Some(State::Installing(rx));
                            }
                        } else if ui.button(crate::tr("Buka halaman rilis", "Open release page")).on_hover_text(crate::trf!("Tidak ada file {} di rilis ini", "No {} file in this release", asset_name())).clicked() {
                            ctx.open_url(egui::OpenUrl::new_tab(&r.page));
                        }
                        if ui.button(crate::tr("Nanti", "Later")).clicked() {
                            next = Some(State::Idle);
                        }
                    });
                }
                State::Installing(_) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(crate::tr("Mengunduh update…", "Downloading update…"));
                    });
                }
                State::Installed(exe) => {
                    ui.label(egui::RichText::new(format!("{} {}", egui_phosphor::regular::CHECK_CIRCLE, crate::tr("Update terpasang", "Update installed"))).strong().color(theme::green()));
                    if ui.add(crate::accent_button(crate::tr("Mulai ulang Kodagen", "Restart Kodagen"))).clicked() && std::process::Command::new(&*exe).spawn().is_ok()
                    {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
                State::Note(msg) => {
                    ui.label(msg.as_str());
                    if ui.small_button(crate::tr("Tutup", "Close")).clicked() {
                        next = Some(State::Idle);
                    }
                }
                State::Idle | State::Checking(..) => {}
            }
        });
        if let Some(n) = next {
            *self = n;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare() {
        assert!(is_newer("v0.2.0", "0.1.9"));
        assert!(is_newer("v1.0.0", "0.99.99"));
        assert!(is_newer("0.10.0", "0.9.0")); // numeric, not string, compare
        assert!(!is_newer("v0.2.0", "0.2.0"));
        assert!(!is_newer("v0.2", "0.2.0"));
        assert!(!is_newer("v0.1.0", "0.2.0"));
        assert!(!is_newer("", "0.2.0"));
        assert!(!is_newer("v0.2.0-beta", "0.2.0"));
    }
}
