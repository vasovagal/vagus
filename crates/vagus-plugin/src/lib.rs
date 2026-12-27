//! ```no_run
//! use vagus_plugin::{Emitter, describe, is_describe};
//!
//! fn main() -> std::io::Result<()> {
//!     let args: Vec<String> = std::env::args().skip(1).collect();
//!     if is_describe(&args) {
//!         describe("vagus-hello — example plugin");
//!         return Ok(());
//!     }
//!     let mut out = Emitter::from_env();
//!     out.progress(1, Some(1), "working");
//!     out.write_note("30-Resources/hello/note.md", "# hi\n\nfrom a plugin\n")?;
//!     out.result_ok(serde_json::json!({ "notes": 1 }));
//!     Ok(())
//! }
//! ```

use std::io::Write;
use std::path::{Path, PathBuf};

use protocol::{Event, LogLevel, NoteAction};
pub use vagus_plugin_protocol as protocol;

pub use protocol::DESCRIBE_SUBCOMMAND;

pub fn is_describe(args: &[String]) -> bool {
    args.first().map(String::as_str) == Some(DESCRIBE_SUBCOMMAND)
}

pub fn describe(text: &str) {
    println!("{text}");
}

pub fn protocol_mode() -> bool {
    std::env::var(protocol::ENV_PROTOCOL).as_deref() == Ok(protocol::PROTOCOL_NDJSON)
}

pub fn vagus_bin() -> PathBuf {
    std::env::var_os(protocol::ENV_VAGUS_BIN)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("vagus"))
}

pub fn vault() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os(protocol::ENV_VAULT) {
        return Some(PathBuf::from(v));
    }
    dirs::home_dir().map(|h| h.join("brain"))
}

pub fn config_dir(plugin_name: &str) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))?;
    Some(base.join(format!("vagus-{plugin_name}")))
}

pub fn data_dir(plugin_name: &str) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".local/share")))?;
    Some(base.join(format!("vagus-{plugin_name}")))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Ndjson,
    Human,
}

fn write_line(ev: &Event) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{}", ev.to_line()?)?;
    out.flush()
}

pub struct Emitter {
    mode: Mode,
}

impl Default for Emitter {
    fn default() -> Self {
        Self::from_env()
    }
}

impl Emitter {
    pub fn from_env() -> Self {
        Self {
            mode: if protocol_mode() {
                Mode::Ndjson
            } else {
                Mode::Human
            },
        }
    }

    fn send(&self, ev: &Event) {
        match self.mode {
            Mode::Ndjson => {
                if let Err(error) = write_line(ev) {
                    eprintln!("error: could not send an event to vagus: {error}");
                }
            }
            Mode::Human => self.render_human(ev),
        }
    }

    fn render_human(&self, ev: &Event) {
        match ev {
            Event::Log { level, msg } => {
                let tag = match level {
                    LogLevel::Info => "info",
                    LogLevel::Warn => "warn",
                    LogLevel::Error => "error",
                };
                eprintln!("{tag}: {msg}");
            }
            Event::Progress { done, total, msg } => match total {
                Some(t) => eprintln!("[{done}/{t}] {msg}"),
                None => eprintln!("[{done}] {msg}"),
            },
            Event::Note { .. } => {}
            Event::Result { ok, summary, .. } => {
                let status = if *ok { "ok" } else { "FAILED" };
                match summary {
                    Some(s) => println!("{status}: {s}"),
                    None => println!("{status}"),
                }
            }
        }
    }

    pub fn log(&self, level: LogLevel, msg: impl Into<String>) {
        self.send(&Event::Log {
            level,
            msg: msg.into(),
        });
    }
    pub fn info(&self, msg: impl Into<String>) {
        self.log(LogLevel::Info, msg);
    }
    pub fn warn(&self, msg: impl Into<String>) {
        self.log(LogLevel::Warn, msg);
    }
    pub fn error(&self, msg: impl Into<String>) {
        self.log(LogLevel::Error, msg);
    }

    pub fn progress(&self, done: u64, total: Option<u64>, msg: impl Into<String>) {
        self.send(&Event::Progress {
            done,
            total,
            msg: msg.into(),
        });
    }

    pub fn note(&self, relpath: impl Into<String>, action: NoteAction) {
        self.send(&Event::Note {
            path: relpath.into(),
            action,
        });
    }

    pub fn result_ok(&self, summary: serde_json::Value) {
        self.send(&Event::Result {
            ok: true,
            summary: Some(summary),
            data: None,
            no_index: false,
        });
    }

    pub fn result_ok_no_index(&self, summary: serde_json::Value) {
        self.send(&Event::Result {
            ok: true,
            summary: Some(summary),
            data: None,
            no_index: true,
        });
    }

    pub fn result_err(&self, summary: serde_json::Value) {
        self.send(&Event::Result {
            ok: false,
            summary: Some(summary),
            data: None,
            no_index: true,
        });
    }

    pub fn write_note(&self, relpath: &str, body: &str) -> std::io::Result<PathBuf> {
        let abs = note_path(vault(), relpath)?;
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&abs, body)?;
        self.note(relpath, NoteAction::Write);
        Ok(abs)
    }

    pub fn append_note(&self, relpath: &str, body: &str) -> std::io::Result<PathBuf> {
        let abs = note_path(vault(), relpath)?;
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&abs)?;
        f.write_all(body.as_bytes())?;
        self.note(relpath, NoteAction::Append);
        Ok(abs)
    }
}

fn note_path(vault: Option<PathBuf>, relpath: &str) -> std::io::Result<PathBuf> {
    use std::io::{Error, ErrorKind};
    let root = vault.ok_or_else(|| {
        Error::new(
            ErrorKind::NotFound,
            "no vault: $VAGUS_VAULT unset and ~/brain not found",
        )
    })?;
    if !relpath.ends_with(".md") {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("plugins may only write .md files into the vault: {relpath:?}"),
        ));
    }
    let rel = Path::new(relpath);
    if rel.is_absolute()
        || rel
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("note path must be vault-relative with no `..`: {relpath:?}"),
        ));
    }
    Ok(root.join(rel))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_md_and_escapes() {
        let resolve = |relpath: &str| note_path(Some("/vault".into()), relpath);
        assert!(resolve("notes/x.txt").is_err());
        assert!(resolve("../escape.md").is_err());
        assert!(resolve("/abs/x.md").is_err());
        assert_eq!(
            resolve("30-Resources/slack/a.md").unwrap(),
            Path::new("/vault/30-Resources/slack/a.md")
        );
    }
}
