use serde::Deserialize;
use std::path::{Path, PathBuf};

// Unknown keys are ignored: refusing them would show notes that a newer config hides. A missing key
// excludes nothing.
#[derive(Debug, Default, Deserialize)]
struct ScopeFile {
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    root: bool,
}

#[derive(Debug, Default, Clone)]
pub struct Scope {
    words: Vec<String>,
    pub source: Option<PathBuf>,
}

impl Scope {
    pub fn none() -> Self {
        Self::default()
    }

    // Any error leaves the scope empty: a bad scope file must never fail a search.
    pub fn discover() -> Self {
        let Ok(start) = std::env::current_dir() else {
            return Self::none();
        };
        Self::discover_from(&start, dirs::home_dir().as_deref())
    }

    pub fn discover_from(start: &Path, stop: Option<&Path>) -> Self {
        let mut words: Vec<String> = Vec::new();
        let mut source: Option<PathBuf> = None;
        for dir in start.ancestors() {
            if let Some((sf, path)) = read_config(dir) {
                if source.is_none() {
                    source = Some(path);
                }
                words.extend(sf.exclude);
                if sf.root {
                    break;
                }
            }
            if stop == Some(dir) {
                break;
            }
        }
        Self::from_words(words, source)
    }

    pub fn from_words(words: impl IntoIterator<Item = String>, source: Option<PathBuf>) -> Self {
        let mut out: Vec<String> = Vec::new();
        for w in words {
            let w = w.trim().to_ascii_lowercase();
            if !w.is_empty() && !out.contains(&w) {
                out.push(w);
            }
        }
        Self { words: out, source }
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    // A hash: the excluded words are never stored.
    pub fn policy_id(&self) -> String {
        let mut words = self.words.clone();
        words.sort_unstable();
        let mut bytes = Vec::new();
        for word in words {
            bytes.extend_from_slice(word.as_bytes());
            bytes.push(0);
        }
        crate::util::sha256_hex(&bytes)
    }

    pub fn is_excluded(&self, vault_rel: &str) -> bool {
        if self.words.is_empty() {
            return false;
        }
        let p = vault_rel.to_ascii_lowercase();
        self.words.iter().any(|w| p.contains(w.as_str()))
    }
}

fn read_config(dir: &Path) -> Option<(ScopeFile, PathBuf)> {
    for cand in [
        dir.join(".vagus").join("config.json"),
        dir.join(".vagus.json"),
    ] {
        let Ok(text) = std::fs::read_to_string(&cand) else {
            continue;
        };
        match serde_json::from_str::<ScopeFile>(&text) {
            Ok(sf) => return Some((sf, cand)),
            Err(e) => eprintln!("vagus: ignoring invalid {}: {e}", cand.display()),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn scope(words: &[&str]) -> Scope {
        Scope::from_words(words.iter().map(|s| s.to_string()), None)
    }

    #[test]
    fn substring_matches_path() {
        let s = scope(&["scientist"]);
        assert!(s.is_excluded("10-Projects/scientist/q2.md"));
        assert!(s.is_excluded("00-Inbox/scientist-intro.md"));
        assert!(!s.is_excluded("10-Projects/viasat/q2.md"));
    }

    #[test]
    fn viasat_matches_internal() {
        let s = scope(&["viasat"]);
        assert!(s.is_excluded("30-Resources/viasat-internal/policy.md"));
        assert!(s.is_excluded("20-Areas/viasat/oncall.md"));
        assert!(!s.is_excluded("30-Resources/rust/tokio.md"));
    }

    #[test]
    fn case_insensitive() {
        let s = scope(&["Scientist"]);
        assert!(s.is_excluded("10-Projects/scientist/x.md"));
    }

    #[test]
    fn neutral_paths_kept() {
        let s = scope(&["viasat", "scientist"]);
        for p in [
            "00-Inbox/idea.md",
            "10-Projects/personal/p.md",
            "20-Areas/health/h.md",
            "30-Resources/rust/r.md",
            "40-Archive/old.md",
        ] {
            assert!(!s.is_excluded(p), "should keep {p}");
        }
    }

    #[test]
    fn empty_or_none_is_noop() {
        assert!(Scope::none().is_empty());
        assert!(!Scope::none().is_excluded("10-Projects/scientist/x.md"));
        let blanks = scope(&["  ", ""]);
        assert!(blanks.is_empty());
    }

    #[test]
    fn dedup_and_lowercase() {
        let s = scope(&["viasat", "VIASAT", " Viasat "]);
        assert_eq!(s.words, vec!["viasat".to_string()]);
        assert!(s.is_excluded("10-Projects/viasat/x.md"));
    }

    #[test]
    fn provenance_policy_identifies_behavior_without_exposing_words() {
        let a = scope(&["viasat", "scientist"]);
        let b = scope(&["scientist", "viasat"]);
        let c = scope(&["different"]);
        assert_eq!(a.policy_id(), b.policy_id());
        assert_ne!(a.policy_id(), c.policy_id());
        assert_eq!(a.policy_id().len(), 64);
        assert!(!a.policy_id().contains("viasat"));
    }

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    struct TmpDir(PathBuf);
    impl TmpDir {
        fn new() -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("vagus_scope_{}_{}", std::process::id(), n));
            std::fs::create_dir_all(&p).unwrap();
            TmpDir(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_dir_all(&self.0) {
                eprintln!("removing {}: {error}", self.0.display());
            }
        }
    }

    fn write_config(dir: &Path, json: &str) {
        std::fs::create_dir_all(dir.join(".vagus")).unwrap();
        std::fs::write(dir.join(".vagus").join("config.json"), json).unwrap();
    }

    #[test]
    fn walk_up_finds_ancestor() {
        let t = TmpDir::new();
        let root = t.path();
        write_config(root, r#"{ "exclude": ["scientist"] }"#);
        let deep = root.join("a").join("b");
        std::fs::create_dir_all(&deep).unwrap();
        let s = Scope::discover_from(&deep, Some(root));
        assert!(s.is_excluded("10-Projects/scientist/x.md"));
        assert!(s.source.is_some());
    }

    #[test]
    fn merge_unions_words() {
        let t = TmpDir::new();
        let root = t.path();
        write_config(root, r#"{ "exclude": ["old"] }"#);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        write_config(&repo, r#"{ "exclude": ["scientist"] }"#);
        let s = Scope::discover_from(&repo, Some(root));
        assert!(s.is_excluded("10-Projects/scientist/x.md"));
        assert!(s.is_excluded("40-Archive/old.md"));
    }

    #[test]
    fn root_true_seals() {
        let t = TmpDir::new();
        let root = t.path();
        write_config(root, r#"{ "exclude": ["viasat"] }"#);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        write_config(&repo, r#"{ "exclude": ["scientist"], "root": true }"#);
        let s = Scope::discover_from(&repo, Some(root));
        assert!(s.is_excluded("10-Projects/scientist/x.md"));
        assert!(
            !s.is_excluded("10-Projects/viasat/x.md"),
            "ancestor word must be sealed off"
        );
    }

    #[test]
    fn flat_fallback() {
        let t = TmpDir::new();
        let root = t.path();
        std::fs::write(root.join(".vagus.json"), r#"{ "exclude": ["scientist"] }"#).unwrap();
        let s = Scope::discover_from(root, Some(root));
        assert!(s.is_excluded("10-Projects/scientist/x.md"));
    }

    #[test]
    fn no_config_is_noop() {
        let t = TmpDir::new();
        let s = Scope::discover_from(t.path(), Some(t.path()));
        assert!(s.is_empty());
    }

    #[test]
    fn invalid_json_degrades() {
        let t = TmpDir::new();
        let root = t.path();
        write_config(root, "{ this is not json");
        let s = Scope::discover_from(root, Some(root));
        assert!(s.is_empty(), "invalid config must degrade to inert scope");
    }
}
