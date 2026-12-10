// Read-only search tools: `grep` (regex over file contents) and `glob` (find files by pattern).
// Both respect .gitignore, skip hidden files and node_modules, and stay inside the allowed folders.
use ignore::WalkBuilder;
use serde_json::Value;
use std::path::{Path, PathBuf};

const MAX_MATCHES: usize = 200;
const MAX_FILES: usize = 500;
const MAX_FILE_SIZE: u64 = 2_000_000;
const MAX_LINE: usize = 300;

fn str_arg<'a>(args: &'a Value, k: &str) -> Option<&'a str> {
    args.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// `**/` is implied for patterns without a slash, so `*.rs` finds files in every folder.
fn matcher(pattern: &str) -> Result<globset::GlobMatcher, String> {
    let pat = if pattern.contains('/') { pattern.to_string() } else { format!("**/{pattern}") };
    globset::GlobBuilder::new(pat.trim_start_matches("./"))
        .literal_separator(true)
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| format!("glob tidak valid: {e}"))
}

fn shown(workdir: &Path, p: &Path) -> String {
    p.strip_prefix(workdir).unwrap_or(p).display().to_string()
}

/// Files under `root` (or `root` itself if it is a file), sorted by path, optionally filtered by glob.
fn files(root: &Path, glob: Option<&str>) -> Result<Vec<PathBuf>, String> {
    if root.is_file() {
        return Ok(vec![root.to_path_buf()]);
    }
    let m = glob.map(matcher).transpose()?;
    let walk = WalkBuilder::new(root)
        .sort_by_file_path(|a, b| a.cmp(b))
        .filter_entry(|e| e.file_name() != "node_modules")
        .build();
    Ok(walk
        .flatten()
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .map(|e| e.into_path())
        .filter(|p| m.as_ref().is_none_or(|m| m.is_match(p.strip_prefix(root).unwrap_or(p))))
        .collect())
}

pub fn glob(workdir: &Path, extra: &[PathBuf], args: &Value) -> Result<String, String> {
    let pattern = str_arg(args, "pattern").ok_or("argumen 'pattern' wajib")?;
    let root = crate::agent::resolve(workdir, extra, str_arg(args, "path").unwrap_or("."))?;
    let all = files(&root, Some(pattern))?;
    if all.is_empty() {
        return Ok("Tidak ada file yang cocok.".into());
    }
    let mut out: Vec<String> = all.iter().take(MAX_FILES).map(|p| shown(workdir, p)).collect();
    if all.len() > MAX_FILES {
        out.push(format!("…[{} file lagi tidak ditampilkan; persempit pattern atau path]", all.len() - MAX_FILES));
    }
    Ok(out.join("\n"))
}

pub fn grep(workdir: &Path, extra: &[PathBuf], args: &Value) -> Result<String, String> {
    let pattern = str_arg(args, "pattern").ok_or("argumen 'pattern' wajib")?;
    let re = regex::RegexBuilder::new(pattern)
        .case_insensitive(args.get("case_insensitive").and_then(Value::as_bool).unwrap_or(false))
        .build()
        .map_err(|e| format!("regex tidak valid: {e}"))?;
    let root = crate::agent::resolve(workdir, extra, str_arg(args, "path").unwrap_or("."))?;
    let mut out = vec![];
    let mut total = 0;
    'files: for p in files(&root, str_arg(args, "glob"))? {
        if std::fs::metadata(&p).is_ok_and(|m| m.len() > MAX_FILE_SIZE) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&p) else { continue }; // binary or unreadable
        for (n, line) in text.lines().enumerate() {
            if re.is_match(line) {
                total += 1;
                if total > MAX_MATCHES {
                    break 'files;
                }
                let line: String = line.trim().chars().take(MAX_LINE).collect();
                out.push(format!("{}:{}: {line}", shown(workdir, &p), n + 1));
            }
        }
    }
    if out.is_empty() {
        return Ok("Tidak ada hasil.".into());
    }
    if total > MAX_MATCHES {
        out.push(format!("…[dipotong di {MAX_MATCHES} hasil; persempit pattern, path, atau glob]"));
    }
    Ok(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn grep_and_glob() {
        let dir = std::env::temp_dir().join("kodagen_search_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src/deep")).unwrap();
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn main() {}\nlet Foo = 1;\n").unwrap();
        std::fs::write(dir.join("src/deep/b.rs"), "// foo here\n").unwrap();
        std::fs::write(dir.join("src/c.txt"), "foo\n").unwrap();
        std::fs::write(dir.join("node_modules/x.rs"), "foo\n").unwrap();
        std::fs::write(dir.join("bin.dat"), [0xffu8, 0xfe, 0x00, 0x01]).unwrap();

        let g = |v: Value| glob(&dir, &[], &v).unwrap();
        assert_eq!(g(json!({"pattern":"*.rs"})), "src/a.rs\nsrc/deep/b.rs");
        assert_eq!(g(json!({"pattern":"src/*.rs"})), "src/a.rs");
        assert_eq!(g(json!({"pattern":"**/*.rs","path":"src/deep"})), "src/deep/b.rs");
        assert_eq!(g(json!({"pattern":"*.md"})), "Tidak ada file yang cocok.");

        let r = |v: Value| grep(&dir, &[], &v).unwrap();
        assert_eq!(r(json!({"pattern":"Foo"})), "src/a.rs:2: let Foo = 1;");
        let ci = r(json!({"pattern":"foo","case_insensitive":true}));
        assert!(ci.contains("src/a.rs:2:") && ci.contains("src/deep/b.rs:1:") && ci.contains("src/c.txt:1:") && !ci.contains("node_modules"), "{ci}");
        assert_eq!(r(json!({"pattern":"foo","glob":"*.txt"})), "src/c.txt:1: foo");
        assert_eq!(r(json!({"pattern":"main","path":"src/a.rs"})), "src/a.rs:1: fn main() {}");
        assert_eq!(r(json!({"pattern":"zzz"})), "Tidak ada hasil.");
        assert!(grep(&dir, &[], &json!({"pattern":"("})).is_err());
        assert!(grep(&dir, &[], &json!({"pattern":"x","path":"../.."})).is_err());
    }
}
