// `@path` mentions in the message box: file suggestions while typing, and the file contents
// appended to the prompt that is sent to the model.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_FILES: usize = 20_000;
/// Per file and in total (characters).
const MAX_FILE_CHARS: usize = 60_000;
const MAX_TOTAL_CHARS: usize = 200_000;

/// Files of a project (relative paths, `.gitignore` respected), cached for a few seconds.
#[derive(Default)]
pub struct FileIndex {
    root: PathBuf,
    files: Vec<String>,
    built: Option<Instant>,
}

impl FileIndex {
    fn refresh(&mut self, root: &Path) {
        let fresh = self.built.is_some_and(|t| t.elapsed() < Duration::from_secs(15));
        if fresh && self.root == root {
            return;
        }
        self.root = root.to_path_buf();
        self.built = Some(Instant::now());
        self.files = ignore::WalkBuilder::new(root)
            .build()
            .flatten()
            .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
            .take(MAX_FILES)
            .filter_map(|e| e.path().strip_prefix(root).ok().map(|p| p.to_string_lossy().replace('\\', "/")))
            .collect();
        self.files.sort();
    }

    /// Up to `limit` paths matching `query` (case-insensitive substring); file-name matches first.
    pub fn search(&mut self, root: &Path, query: &str, limit: usize) -> Vec<String> {
        self.refresh(root);
        let q = query.to_lowercase();
        let mut hits: Vec<(u8, &String)> = self
            .files
            .iter()
            .filter_map(|f| {
                let lower = f.to_lowercase();
                let name = lower.rsplit('/').next().unwrap_or("");
                if name.starts_with(&q) {
                    Some((0, f))
                } else if name.contains(&q) {
                    Some((1, f))
                } else if lower.contains(&q) {
                    Some((2, f))
                } else {
                    None
                }
            })
            .collect();
        hits.sort_by_key(|(rank, f)| (*rank, f.len()));
        hits.into_iter().take(limit).map(|(_, f)| f.clone()).collect()
    }
}

/// The `@token` being typed at the end of `input`: (byte offset of the '@', text after it).
pub fn active_mention(input: &str) -> Option<(usize, &str)> {
    let start = input.rfind(char::is_whitespace).map_or(0, |i| i + input[i..].chars().next().map_or(1, char::len_utf8));
    let tok = &input[start..];
    tok.strip_prefix('@').map(|q| (start, q))
}

/// Appends the contents of every `@file` that exists inside the project to `prompt`.
/// Returns the new prompt and the mentioned paths that were attached.
pub fn expand(workdir: &Path, extra: &[PathBuf], prompt: &str) -> (String, Vec<String>) {
    let mut seen: Vec<String> = vec![];
    let mut blocks = String::new();
    let mut total = 0;
    for word in prompt.split_whitespace().filter(|w| w.len() > 1 && w.starts_with('@')) {
        let raw = &word[1..];
        // "@src/main.rs," -> try the word as typed, then without trailing punctuation.
        let candidates = [raw, raw.trim_end_matches([',', '.', ';', ':', '!', '?', ')', '"', '\''])];
        for cand in candidates {
            let Ok(path) = crate::agent::resolve(workdir, extra, cand) else { continue };
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            if seen.iter().any(|s| s == cand) {
                break;
            }
            let body: String = text.chars().take(MAX_FILE_CHARS.min(MAX_TOTAL_CHARS.saturating_sub(total))).collect();
            let cut = if body.len() < text.len() { "\n…[dipotong]" } else { "" };
            total += body.chars().count();
            blocks.push_str(&format!("\n\n<attached_file path=\"{cand}\">\n{body}{cut}\n</attached_file>"));
            seen.push(cand.to_string());
            break;
        }
    }
    (format!("{prompt}{blocks}"), seen)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_mention_being_typed() {
        assert_eq!(active_mention("lihat @src/ma"), Some((6, "src/ma")));
        assert_eq!(active_mention("@a"), Some((0, "a")));
        assert_eq!(active_mention("@"), Some((0, "")));
        assert_eq!(active_mention("tanpa mention"), None);
        assert_eq!(active_mention("sudah selesai @a "), None);
        assert_eq!(active_mention("email a@b.c"), None);
    }

    #[test]
    fn search_and_expand() {
        let dir = std::env::temp_dir().join("kodagen_mention_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.join("src/domain.rs"), "// d").unwrap();
        std::fs::write(dir.join("README.md"), "# hi").unwrap();
        let mut idx = FileIndex::default();
        assert_eq!(idx.search(&dir, "ma", 5), ["src/main.rs", "src/domain.rs"]);
        assert_eq!(idx.search(&dir, "readme", 5), ["README.md"]);

        let (p, files) = expand(&dir, &[], "jelaskan @src/main.rs, dan @README.md juga @nope.txt @../etc/passwd @src/main.rs");
        assert_eq!(files, ["src/main.rs", "README.md"]);
        assert!(p.starts_with("jelaskan @src/main.rs,"));
        assert!(p.contains("<attached_file path=\"src/main.rs\">\nfn main() {}\n</attached_file>"));
        assert!(!p.contains("passwd") || !p.contains("<attached_file path=\"../etc"));
        assert_eq!(expand(&dir, &[], "tanpa file").1.len(), 0);
    }
}
