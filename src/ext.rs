// Skills and custom subagents: discovery (global ~/.kodagen + project .kodagen), install, remove.
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Skill,
    Agent,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub kind: Kind,
    pub name: String,
    pub description: String,
    /// SKILL.md for a skill, `<name>.md` for an agent.
    pub path: PathBuf,
    pub global: bool,
}

impl Item {
    /// Key stored in the settings' disabled list.
    pub fn key(&self) -> String {
        format!("{}:{}", if self.kind == Kind::Skill { "skill" } else { "agent" }, self.name)
    }
    /// Full text after the front matter.
    pub fn body(&self) -> Result<String, String> {
        let text = std::fs::read_to_string(&self.path).map_err(|e| e.to_string())?;
        Ok(strip_front(&text).trim().to_string())
    }
    pub fn remove(&self) -> std::io::Result<()> {
        match self.kind {
            Kind::Skill => std::fs::remove_dir_all(self.path.parent().unwrap_or(&self.path)),
            Kind::Agent => std::fs::remove_file(&self.path),
        }
    }
}

pub fn global_root() -> Option<PathBuf> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(|h| PathBuf::from(h).join(".kodagen"))
}

pub fn project_root(workdir: &Path) -> PathBuf {
    workdir.join(".kodagen")
}

/// All skills and agents, global then project; a project item hides a global one with the same name.
pub fn list(workdir: &Path) -> Vec<Item> {
    let mut out: Vec<Item> = vec![];
    // A chat without a project (empty workdir) only sees the global items.
    let project = Some(workdir).filter(|w| !w.as_os_str().is_empty()).map(|w| (project_root(w), false));
    let roots = [global_root().map(|r| (r, true)), project];
    for (root, global) in roots.into_iter().flatten() {
        for e in std::fs::read_dir(root.join("skills")).into_iter().flatten().flatten() {
            let path = e.path().join("SKILL.md");
            if let Ok(text) = std::fs::read_to_string(&path) {
                let (name, description) = front_matter(&text, &e.file_name().to_string_lossy());
                out.push(Item { kind: Kind::Skill, name, description, path, global });
            }
        }
        for e in std::fs::read_dir(root.join("agents")).into_iter().flatten().flatten() {
            let path = e.path();
            if path.extension().is_some_and(|x| x == "md")
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                let stem = path.file_stem().unwrap_or_default().to_string_lossy().to_string();
                let (name, description) = front_matter(&text, &stem);
                out.push(Item { kind: Kind::Agent, name, description, path, global });
            }
        }
    }
    // Project items come later; keep the last one per (kind, name).
    let mut seen = std::collections::HashSet::new();
    out.reverse();
    out.retain(|i| seen.insert(i.key()));
    out.sort_by(|a, b| (a.kind == Kind::Agent, &a.name).cmp(&(b.kind == Kind::Agent, &b.name)));
    out
}

/// Enabled items of one kind.
pub fn enabled(workdir: &Path, kind: Kind, disabled: &[String]) -> Vec<Item> {
    list(workdir).into_iter().filter(|i| i.kind == kind && !disabled.contains(&i.key())).collect()
}

// ---------- project instructions ----------

/// Looked up in the project folder; the first one that exists is used.
const INSTRUCTION_FILES: [&str; 3] = ["KODAGEN.md", "AGENTS.md", "CLAUDE.md"];
const MAX_INSTRUCTIONS: usize = 20_000;

/// Instruction files that apply to `workdir`: the global `~/.kodagen/KODAGEN.md`, then the first of
/// KODAGEN.md / AGENTS.md / CLAUDE.md in the project folder. (label, path)
pub fn instruction_files(workdir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = vec![];
    if let Some(g) = global_root().map(|r| r.join("KODAGEN.md")).filter(|p| p.is_file()) {
        out.push(("~/.kodagen/KODAGEN.md".to_string(), g));
    }
    if !workdir.as_os_str().is_empty()
        && let Some(f) = INSTRUCTION_FILES.iter().find(|f| workdir.join(f).is_file())
    {
        out.push((f.to_string(), workdir.join(f)));
    }
    out
}

/// (label, text) of each instruction file, text capped so a huge file can't eat the context.
pub fn instructions(workdir: &Path) -> Vec<(String, String)> {
    instruction_files(workdir)
        .into_iter()
        .filter_map(|(label, p)| {
            let text = std::fs::read_to_string(p).ok()?;
            let text = text.trim();
            (!text.is_empty()).then(|| (label, text.chars().take(MAX_INSTRUCTIONS).collect()))
        })
        .collect()
}

// ---------- custom slash commands ----------

/// `<root>/commands/<name>.md`: a saved prompt run with `/<name> args`; `$ARGUMENTS` is replaced by the args.
#[derive(Clone, Debug)]
pub struct Command {
    pub name: String,
    pub description: String,
    pub body: String,
}

impl Command {
    pub fn prompt(&self, args: &str) -> String {
        if self.body.contains("$ARGUMENTS") {
            self.body.replace("$ARGUMENTS", args)
        } else if args.is_empty() {
            self.body.clone()
        } else {
            format!("{}\n\n{args}", self.body)
        }
    }
}

/// Global commands, then project ones; a project command hides a global one with the same name.
pub fn commands(workdir: &Path) -> Vec<Command> {
    let mut out: Vec<Command> = vec![];
    let project = Some(workdir).filter(|w| !w.as_os_str().is_empty()).map(project_root);
    for root in [global_root(), project].into_iter().flatten() {
        for e in std::fs::read_dir(root.join("commands")).into_iter().flatten().flatten() {
            let path = e.path();
            let name = path.file_stem().unwrap_or_default().to_string_lossy().to_string();
            if path.extension().is_none_or(|x| x != "md") || name.is_empty() || name.contains(char::is_whitespace) {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path) {
                let (_, description) = front_matter(&text, &name);
                out.retain(|c| c.name != name);
                out.push(Command { name, description, body: strip_front(&text).trim().to_string() });
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Reads `name:` and `description:` from a `---` front-matter block; name falls back to `fallback`.
pub fn front_matter(text: &str, fallback: &str) -> (String, String) {
    let (mut name, mut desc) = (fallback.to_string(), String::new());
    let front = text.strip_prefix("---").and_then(|r| r.find("\n---").map(|end| &r[..end])).unwrap_or("");
    for line in front.lines() {
        let val = |v: &str| v.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
        if let Some(v) = line.strip_prefix("name:") {
            name = val(v);
        } else if let Some(v) = line.strip_prefix("description:") {
            desc = val(v);
        }
    }
    (name, desc)
}

fn strip_front(text: &str) -> &str {
    text.strip_prefix("---")
        .and_then(|r| r.find("\n---").map(|end| &r[end + 4..]))
        .unwrap_or(text)
}

// ---------- install ----------

#[derive(Debug, PartialEq)]
enum Source {
    Local(PathBuf),
    Git { url: String, subdir: String },
}

/// Accepts a local folder, a git URL, `owner/repo`, or a GitHub `.../tree/<branch>/<path>` URL.
fn parse_source(s: &str) -> Source {
    let s = s.trim().trim_end_matches('/');
    if Path::new(s).is_dir() {
        return Source::Local(s.into());
    }
    let parts: Vec<&str> = s.strip_prefix("https://github.com/").map(|r| r.split('/').collect()).unwrap_or_default();
    if let [owner, repo, "tree", _branch, sub @ ..] = parts.as_slice() {
        // ponytail: branch is dropped (clones the default branch); fine for the usual main/master links.
        return Source::Git { url: format!("https://github.com/{owner}/{repo}"), subdir: sub.join("/") };
    }
    let is_shorthand = !s.contains(':') && s.split('/').count() == 2 && !s.starts_with('.');
    let url = if is_shorthand { format!("https://github.com/{s}") } else { s.to_string() };
    Source::Git { url, subdir: String::new() }
}

/// Installs every skill (folder with SKILL.md) and agent (`*.md` inside an `agents` folder)
/// found in `source` into `dest` (a `.kodagen` root). Returns a summary.
pub fn install(source: &str, dest: &Path) -> Result<String, String> {
    let (root, tmp) = match parse_source(source) {
        Source::Local(p) => (p, None),
        Source::Git { url, subdir } => {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            let tmp = std::env::temp_dir().join(format!("kodagen-install-{nanos}"));
            let out = std::process::Command::new("git")
                .args(["clone", "--depth", "1", "--quiet", &url])
                .arg(&tmp)
                .output()
                .map_err(|e| format!("git tidak bisa dijalankan ({e}); install Git dulu"))?;
            if !out.status.success() {
                return Err(format!("git clone gagal: {}", String::from_utf8_lossy(&out.stderr).trim()));
            }
            (tmp.join(subdir), Some(tmp))
        }
    };
    let result = install_from(&root, dest);
    if let Some(t) = tmp {
        let _ = std::fs::remove_dir_all(t);
    }
    result
}

fn install_from(root: &Path, dest: &Path) -> Result<String, String> {
    let (mut skills, mut agents) = (vec![], vec![]);
    find(root, &mut skills, &mut agents);
    if skills.is_empty() && agents.is_empty() {
        return Err("Tidak ditemukan SKILL.md atau agents/*.md di sumber itu.".into());
    }
    let mut names = vec![];
    for dir in skills {
        let text = std::fs::read_to_string(dir.join("SKILL.md")).unwrap_or_default();
        let fallback = dir.file_name().unwrap_or_default().to_string_lossy().to_string();
        let name = safe_name(&front_matter(&text, &fallback).0);
        let target = dest.join("skills").join(&name);
        let _ = std::fs::remove_dir_all(&target); // reinstall = update
        copy_dir(&dir, &target).map_err(|e| format!("gagal menyalin skill {name}: {e}"))?;
        names.push(format!("skill {name}"));
    }
    for file in agents {
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        let stem = file.file_stem().unwrap_or_default().to_string_lossy().to_string();
        let name = safe_name(&front_matter(&text, &stem).0);
        std::fs::create_dir_all(dest.join("agents")).map_err(|e| e.to_string())?;
        std::fs::write(dest.join("agents").join(format!("{name}.md")), text).map_err(|e| e.to_string())?;
        names.push(format!("agent {name}"));
    }
    Ok(format!("Terpasang: {}", names.join(", ")))
}

fn find(dir: &Path, skills: &mut Vec<PathBuf>, agents: &mut Vec<PathBuf>) {
    if dir.join("SKILL.md").is_file() {
        skills.push(dir.to_path_buf());
        return;
    }
    let in_agents = dir.file_name().is_some_and(|n| n == "agents");
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() && e.file_name() != ".git" {
            find(&p, skills, agents);
        } else if in_agents && p.extension().is_some_and(|x| x == "md") {
            agents.push(p);
        }
    }
}

fn safe_name(s: &str) -> String {
    let n: String = s.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    if n.trim_matches('-').is_empty() { "tanpa-nama".into() } else { n }
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let target = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            if e.file_name() != ".git" {
                copy_dir(&e.path(), &target)?;
            }
        } else {
            std::fs::copy(e.path(), target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sources() {
        assert_eq!(parse_source("acme/skills"), Source::Git { url: "https://github.com/acme/skills".into(), subdir: "".into() });
        assert_eq!(
            parse_source("https://github.com/acme/skills/tree/main/pdf/tools"),
            Source::Git { url: "https://github.com/acme/skills".into(), subdir: "pdf/tools".into() }
        );
        assert_eq!(parse_source("git@host:x/y.git"), Source::Git { url: "git@host:x/y.git".into(), subdir: "".into() });
    }

    #[test]
    fn instructions_and_commands() {
        let work = std::env::temp_dir().join("kodagen_instr_test");
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(work.join(".kodagen/commands")).unwrap();
        assert!(instruction_files(&work).iter().all(|(l, _)| l.starts_with('~')));
        std::fs::write(work.join("CLAUDE.md"), "pakai tab").unwrap();
        std::fs::write(work.join("AGENTS.md"), "pakai spasi").unwrap();
        let got = instructions(&work);
        assert_eq!(got.last().unwrap(), &("AGENTS.md".to_string(), "pakai spasi".to_string())); // first match wins
        assert!(instructions(Path::new("")).iter().all(|(l, _)| l.starts_with('~')));

        std::fs::write(work.join(".kodagen/commands/fix.md"), "---\ndescription: Perbaiki bug\n---\nPerbaiki: $ARGUMENTS dengan hati-hati").unwrap();
        std::fs::write(work.join(".kodagen/commands/tes.md"), "Jalankan semua tes").unwrap();
        let cmds: Vec<_> = commands(&work).into_iter().filter(|c| c.name == "fix" || c.name == "tes").collect();
        assert_eq!(cmds[0].description, "Perbaiki bug");
        assert_eq!(cmds[0].prompt("bug login"), "Perbaiki: bug login dengan hati-hati");
        assert_eq!(cmds[1].prompt(""), "Jalankan semua tes");
        assert_eq!(cmds[1].prompt("cepat"), "Jalankan semua tes\n\ncepat");
    }

    #[test]
    fn install_list_disable_remove() {
        let base = std::env::temp_dir().join("kodagen_ext_test");
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        std::fs::create_dir_all(src.join("pack/rilis")).unwrap();
        std::fs::create_dir_all(src.join("agents")).unwrap();
        std::fs::write(src.join("pack/rilis/SKILL.md"), "---\nname: release\ndescription: \"Cara rilis\"\n---\nLangkah 1").unwrap();
        std::fs::write(src.join("pack/rilis/notes.txt"), "x").unwrap();
        std::fs::write(src.join("agents/rev.md"), "---\nname: reviewer\ndescription: Review kode\n---\nKamu reviewer.").unwrap();
        let work = base.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let msg = install(src.to_str().unwrap(), &project_root(&work)).unwrap();
        assert!(msg.contains("skill release") && msg.contains("agent reviewer"), "{msg}");
        assert!(work.join(".kodagen/skills/release/notes.txt").is_file());

        let items: Vec<_> = list(&work).into_iter().filter(|i| !i.global).collect();
        assert_eq!(items.iter().map(|i| i.key()).collect::<Vec<_>>(), ["skill:release", "agent:reviewer"]);
        assert_eq!(items[0].description, "Cara rilis");
        assert_eq!(items[1].body().unwrap(), "Kamu reviewer.");
        assert!(!enabled(&work, Kind::Skill, &["skill:release".into()]).iter().any(|i| i.name == "release"));

        items[0].remove().unwrap();
        items[1].remove().unwrap();
        assert!(list(&work).iter().all(|i| i.global));
    }
}
