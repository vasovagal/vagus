//! Bundled agent skills, embedded at compile time and installable for Claude Code or Codex.
//!
//! Each `SKILL.md` is pulled in with `include_str!` (relative to this file), so the skills version
//! WITH the binary — `brew install vagus && vagus skills install` is the whole setup, no clone, no
//! symlink. Editing `skills/<name>/SKILL.md` and rebuilding updates the embedded copy.

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use clap::ValueEnum;
use thiserror::Error;

use crate::path_error::{PathError, at};
use crate::util::sha256_hex;

#[derive(Debug, Error)]
pub enum Error {
    #[error("cannot resolve home directory")]
    NoHome,
    #[error("skills directory has no parent")]
    NoParent,
    #[error("legacy backup directory has a symlink: {}", .0.display())]
    SymlinkedBackupDir(PathBuf),
    #[error("backing up {} to {}; original preserved", path.display(), backup.display())]
    Backup {
        path: PathBuf,
        backup: PathBuf,
        source: io::Error,
    },
    #[error(transparent)]
    Path(#[from] PathError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

type Result<T> = std::result::Result<T, Error>;

pub struct Skill {
    pub name: &'static str,
    pub body: &'static str,
    legacy: Legacy,
}

// Verified source snapshots from 202b663 (v0.14.1), 1cac509 and e519bf7. Exact bytes,
// not a generic name or a forgeable source comment, determine migration ownership.
struct Legacy {
    name: &'static str,
    sha256: &'static [&'static str],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum Agent {
    #[value(alias = "claude-code")]
    Claude,
    Codex,
}

impl Agent {
    fn display_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
        }
    }

    fn activation_hint(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code discovers newly installed skills automatically.",
            Self::Codex => {
                "Codex loads skills when a session starts; start a new session to pick them up."
            }
        }
    }
}

pub const BUNDLED: &[Skill] = &[
    Skill {
        name: "vagus-create-note",
        body: include_str!("../skills/vagus-create-note/SKILL.md"),
        legacy: Legacy {
            name: "create-note",
            sha256: &[
                "d9f7a8e2298d3ce6009ac55fd61a47ab9b7fb777152962f0ac97781c3a12955b",
                "1a5c684f69385101b3ebe9f03e457b3ca56be267116ddb346e4fd37a1415b370",
            ],
        },
    },
    Skill {
        name: "vagus-search",
        body: include_str!("../skills/vagus-search/SKILL.md"),
        legacy: Legacy {
            name: "search",
            sha256: &[
                "94073675bacbac555bf57e2fed451ea495613f2583c7577801e0f5a0e2a4e10e",
                "28512d5f9a4a1cab68a917ac94fd4ef6635ad6c68acf838b6eb1fc64b335a99d",
                "924fadae3b692428ef9fee4c3e6a0ed7a243548ed979c04163f5e7064d93236b",
            ],
        },
    },
    Skill {
        name: "vagus-process-inbox",
        body: include_str!("../skills/vagus-process-inbox/SKILL.md"),
        legacy: Legacy {
            name: "process-inbox",
            sha256: &[
                "d1e35bc1f534aa20a94d74a2246af294a81011c462636b4b8819aece75db4ec7",
                "77a9e48d3861ae9d8d19ab6ec3a11b7c5adbb2ff2f1f9fd6b6439cb09eb297c2",
            ],
        },
    },
];

// Verified source snapshots from 202b663 (v0.14.1), 1cac509 and e519bf7. Exact bytes,
// not a generic name or a forgeable source comment, determine migration ownership.

/// Retire only known regular legacy files, after the replacement skill is installed.
/// Unknown edits and symlinks (including parents) stay untouched even with --force.
fn retire_legacy(root: &Path, legacy: &Legacy) -> Result<()> {
    let old_name = legacy.name;
    let path = root.join(old_name).join("SKILL.md");
    let warn = || {
        eprintln!(
            "  preserved legacy skill {}; reconcile manually to avoid duplicate activation",
            path.display()
        );
    };
    if path.ancestors().any(is_symlink) {
        warn();
        return Ok(());
    }
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(at("inspecting", &path)(e).into()),
    };
    if !metadata.is_file() {
        warn();
        return Ok(());
    }
    let body = std::fs::read(&path)?;
    let digest = sha256_hex(&body);
    if !legacy.sha256.contains(&digest.as_str()) {
        warn();
        return Ok(());
    }

    // A sibling directory with no SKILL.md files is outside the skills discovery tree.
    // create_new refuses collisions, including dangling symlinks; no old backup is overwritten.
    let backup_dir = root
        .parent()
        .ok_or(Error::NoParent)?
        .join(".vagus-skill-backups");
    if backup_dir.ancestors().any(is_symlink) {
        return Err(Error::SymlinkedBackupDir(backup_dir));
    }
    std::fs::create_dir_all(&backup_dir)?;
    let backup = backup_dir.join(format!("{old_name}.SKILL.md.bak"));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&backup)
        .map_err(|source| Error::Backup {
            path: path.clone(),
            backup: backup.clone(),
            source,
        })?;
    file.write_all(&body)?;
    file.sync_all()?;
    std::fs::remove_file(&path).map_err(at("retiring", &path))?;
    println!(
        "  retired legacy {} (backup: {})",
        path.display(),
        backup.display()
    );
    // Leave the directory and all companion files alone.
    Ok(())
}

/// Resolve the skills dir: `--dir` override, then the selected agent's config env/default.
pub fn skills_dir(agent: Agent, override_dir: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(d) = override_dir {
        return Ok(d);
    }
    let home = dirs::home_dir().ok_or(Error::NoHome)?;
    let get_env = |key: &str| std::env::var_os(key);
    Ok(default_skills_dir(agent, &home, get_env))
}

fn default_skills_dir(
    agent: Agent,
    home: &Path,
    get_env: impl Fn(&str) -> Option<OsString>,
) -> PathBuf {
    match agent {
        Agent::Claude => get_env("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"))
            .join("skills"),
        Agent::Codex => get_env("CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"))
            .join("skills"),
    }
}

fn is_symlink(p: &Path) -> bool {
    std::fs::symlink_metadata(p)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

/// The `description:` line from a SKILL.md's YAML frontmatter, if any.
fn description(body: &str) -> Option<&str> {
    body.lines()
        .find_map(|l| l.strip_prefix("description:").map(str::trim))
}

/// Write the bundled skills into the resolved skills dir.
///
/// Per skill (safe + idempotent): a symlinked target is skipped (protects the repo dev symlinks)
/// unless `--force`; an identical file is left alone; a divergent file is backed up to `SKILL.md.bak`
/// (unless `--force`) then overwritten; a missing file is created.
pub fn install(agent: Agent, override_dir: Option<PathBuf>, force: bool) -> Result<()> {
    let root = std::path::absolute(skills_dir(agent, override_dir)?)?;
    println!(
        "installing {} skills for {} into {}",
        BUNDLED.len(),
        agent.display_name(),
        root.display()
    );

    for s in BUNDLED {
        let sdir = root.join(s.name);
        let path = sdir.join("SKILL.md");

        if is_symlink(&sdir) || is_symlink(&path) {
            if !force {
                println!("  skipped (symlink)  {}", sdir.display());
                continue;
            }
            // --force: replace the symlink with a real install (unlink, don't follow into the target).
            if is_symlink(&sdir) {
                std::fs::remove_file(&sdir).map_err(at("replacing symlink", &sdir))?;
            } else {
                std::fs::remove_file(&path).map_err(at("replacing symlink", &path))?;
            }
        }

        std::fs::create_dir_all(&sdir).map_err(at("creating", &sdir))?;
        let action = match std::fs::read_to_string(&path) {
            Ok(cur) if cur == s.body => {
                println!("  up to date  {}", path.display());
                retire_legacy(&root, &s.legacy)?;
                continue;
            }
            Ok(_) if !force => {
                std::fs::rename(&path, sdir.join("SKILL.md.bak"))
                    .map_err(at("backing up", &path))?;
                "updated (backed up to SKILL.md.bak)"
            }
            Ok(_) => "updated",
            Err(_) => "installed",
        };
        std::fs::write(&path, s.body).map_err(at("writing", &path))?;
        println!("  {action}  {}", path.display());
        retire_legacy(&root, &s.legacy)?;
    }

    println!("({})", agent.activation_hint());
    Ok(())
}

/// List the bundled skills + their install status in the selected agent's default skills dir.
pub fn list(agent: Agent) -> Result<()> {
    let root = skills_dir(agent, None)?;
    println!(
        "bundled skills for {} (install dir: {}):",
        agent.display_name(),
        root.display()
    );
    for s in BUNDLED {
        let sdir = root.join(s.name);
        let status = if is_symlink(&sdir) {
            "symlinked"
        } else {
            match std::fs::read_to_string(sdir.join("SKILL.md")) {
                Ok(c) if c == s.body => "installed",
                Ok(_) => "outdated",
                Err(_) => "not installed",
            }
        };
        let desc: String = description(s.body).unwrap_or("").chars().take(80).collect();
        println!("  {:<14} [{:<13}] {desc}…", s.name, status);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::util::testdir::TempDir;

    const LEGACY_BODIES: &[(&str, &str)] = &[
        (
            "create-note",
            include_str!("fixtures/legacy-skills/create-note.md"),
        ),
        ("search", include_str!("fixtures/legacy-skills/search.md")),
        (
            "process-inbox",
            include_str!("fixtures/legacy-skills/process-inbox.md"),
        ),
    ];

    fn put(root: &Path, name: &str, body: &str) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("SKILL.md");
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn install_renamed_inventory_and_retire_known_legacy_idempotently() {
        for agent in [Agent::Claude, Agent::Codex] {
            let dir = TempDir::new("skill-upgrade");
            let parent = dir.path().canonicalize().unwrap();
            let root = parent.join("skills");
            for (name, body) in LEGACY_BODIES {
                put(&root, name, body);
                std::fs::write(root.join(name).join("custom.txt"), "keep me").unwrap();
            }
            for _ in 0..2 {
                install(agent, Some(root.clone()), false).unwrap();
                for skill in BUNDLED {
                    assert_eq!(
                        std::fs::read_to_string(root.join(skill.name).join("SKILL.md")).unwrap(),
                        skill.body
                    );
                }
                for (name, body) in LEGACY_BODIES {
                    assert!(!root.join(name).join("SKILL.md").exists());
                    assert_eq!(
                        std::fs::read_to_string(
                            parent
                                .join(".vagus-skill-backups")
                                .join(format!("{name}.SKILL.md.bak"))
                        )
                        .unwrap(),
                        *body
                    );
                    assert_eq!(
                        std::fs::read_to_string(root.join(name).join("custom.txt")).unwrap(),
                        "keep me"
                    );
                }
            }
        }
    }

    #[test]
    fn install_preserves_unknown_and_custom_legacy_even_when_forced() {
        let dir = TempDir::new("skill-custom-legacy");
        let root = dir.path().canonicalize().unwrap().join("skills");
        let custom = format!("{}\nPersonal instruction\n", LEGACY_BODIES[0].1);
        let path = put(&root, "create-note", &custom);
        let unrelated = put(&root, "search", "My unrelated search skill");
        for force in [false, true] {
            install(Agent::Codex, Some(root.clone()), force).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), custom);
            assert_eq!(
                std::fs::read_to_string(&unrelated).unwrap(),
                "My unrelated search skill"
            );
        }
    }

    #[test]
    fn install_keeps_new_name_custom_edit_as_backup() {
        let dir = TempDir::new("skill-custom-current");
        let root = dir.path().canonicalize().unwrap().join("skills");
        put(&root, "vagus-search", "My customized Vagus search");
        install(Agent::Codex, Some(root.clone()), false).unwrap();
        install(Agent::Codex, Some(root.clone()), false).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("vagus-search/SKILL.md.bak")).unwrap(),
            "My customized Vagus search"
        );
    }

    #[test]
    fn legacy_backup_collision_or_failure_preserves_original() {
        for collision in [false, true] {
            let dir = TempDir::new("skill-backup-failure");
            let parent = dir.path().canonicalize().unwrap();
            let root = parent.join("skills");
            let original = put(&root, "create-note", LEGACY_BODIES[0].1);
            let backup_dir = parent.join(".vagus-skill-backups");
            let blocker = if collision {
                std::fs::create_dir_all(&backup_dir).unwrap();
                backup_dir.join("create-note.SKILL.md.bak")
            } else {
                backup_dir
            };
            std::fs::write(&blocker, "prior data").unwrap();
            assert!(install(Agent::Codex, Some(root.clone()), true).is_err());
            assert_eq!(
                std::fs::read_to_string(original).unwrap(),
                LEGACY_BODIES[0].1
            );
            assert_eq!(std::fs::read_to_string(blocker).unwrap(), "prior data");
        }
    }

    #[cfg(unix)]
    #[test]
    fn legacy_symlinks_and_symlinked_parents_are_never_retired() {
        use std::os::unix::fs::symlink;
        for kind in ["file", "directory", "parent", "backup"] {
            let dir = TempDir::new("skill-legacy-symlink");
            let parent = dir.path().canonicalize().unwrap();
            let real = parent.join("real");
            let original = put(&real, "create-note", LEGACY_BODIES[0].1);
            let root = parent.join("skills");
            std::fs::create_dir_all(&root).unwrap();
            match kind {
                "file" => {
                    std::fs::create_dir_all(root.join("create-note")).unwrap();
                    symlink(&original, root.join("create-note/SKILL.md")).unwrap();
                }
                "directory" => symlink(real.join("create-note"), root.join("create-note")).unwrap(),
                "parent" => {
                    std::fs::remove_dir(&root).unwrap();
                    symlink(&real, &root).unwrap();
                }
                "backup" => {
                    put(&root, "create-note", LEGACY_BODIES[0].1);
                    symlink(&real, parent.join(".vagus-skill-backups")).unwrap();
                }
                _ => unreachable!(),
            }
            for force in [false, true] {
                let result = install(Agent::Codex, Some(root.clone()), force);
                assert_eq!(result.is_err(), kind == "backup");
                assert_eq!(
                    std::fs::read_to_string(&original).unwrap(),
                    LEGACY_BODIES[0].1
                );
                assert_eq!(
                    std::fs::read_to_string(root.join("create-note/SKILL.md")).unwrap(),
                    LEGACY_BODIES[0].1
                );
            }
        }
    }

    #[test]
    fn skill_commands_and_safety_contracts_are_explicit() {
        for skill in BUNDLED {
            assert!(skill.body.contains(&format!("name: {}\n", skill.name)));
            assert!(
                skill
                    .body
                    .contains(&format!("skills/{}/SKILL.md", skill.name))
            );
            assert_eq!(
                skill.body.contains("disable-model-invocation: true"),
                skill.name == "vagus-process-inbox",
                "{}: only the skill that moves files is manual",
                skill.name
            );
        }
        let body = |name: &str| BUNDLED.iter().find(|s| s.name == name).unwrap().body;
        assert!(body("vagus-create-note").contains("vagus add-note"));
        assert!(body("vagus-create-note").contains("before trying again"));
        assert!(body("vagus-process-inbox").contains("Move nothing without a yes"));
        assert!(body("vagus-search").contains("One retry in the same window"));
        assert!(body("vagus-search").contains("Don't record a retry"));
    }

    #[test]
    fn default_dirs_are_agent_specific() {
        let home = Path::new("/home/test");
        assert_eq!(
            default_skills_dir(Agent::Claude, home, |_| None),
            PathBuf::from("/home/test/.claude/skills")
        );
        assert_eq!(
            default_skills_dir(Agent::Codex, home, |_| None),
            PathBuf::from("/home/test/.codex/skills")
        );
    }

    #[test]
    fn default_dirs_honor_agent_config_env() {
        let home = Path::new("/home/test");
        assert_eq!(
            default_skills_dir(Agent::Claude, home, |key| {
                (key == "CLAUDE_CONFIG_DIR").then(|| OsString::from("/tmp/claude"))
            }),
            PathBuf::from("/tmp/claude/skills")
        );
        assert_eq!(
            default_skills_dir(Agent::Codex, home, |key| {
                (key == "CODEX_HOME").then(|| OsString::from("/tmp/codex"))
            }),
            PathBuf::from("/tmp/codex/skills")
        );
    }

    #[test]
    fn bundled_skills_are_embedded() {
        assert_eq!(BUNDLED.len(), 3);
        for s in BUNDLED {
            assert!(!s.body.trim().is_empty(), "{} is empty", s.name);
            assert!(
                s.body.starts_with("---"),
                "{} is missing YAML frontmatter",
                s.name
            );
            assert!(
                description(s.body).is_some(),
                "{} has no description",
                s.name
            );
        }
        // The search skill must record usage ticks (ADR 0021) — a `tick` command rename without a
        // SKILL.md update fails here at build time.
        let search = BUNDLED.iter().find(|s| s.name == "vagus-search").unwrap();
        assert!(
            search.body.contains("--tick-provenance"),
            "search skill lost explicit provenance retrieval"
        );
        assert!(
            search.body.contains("vagus tick --events"),
            "search skill no longer atomically records cited events"
        );
        assert!(
            !search.body.contains("--store-query"),
            "search skill must not opt into query-content storage"
        );
        assert!(
            search.body.contains("--since <duration>"),
            "search skill must teach agents native time filtering"
        );
        assert!(
            search
                .body
                .contains("without `--tick-provenance`, which it can't be combined with"),
            "filtered search must not claim unsupported rank provenance"
        );

        let process_inbox = BUNDLED
            .iter()
            .find(|s| s.name == "vagus-process-inbox")
            .unwrap();
        assert!(
            process_inbox.body.contains("`--since 5d`"),
            "vagus-process-inbox skill must teach agents native time filtering"
        );
    }
}
