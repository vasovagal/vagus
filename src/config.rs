//! Path resolution for vagus.
//!
//! Guardrail G1/G4: only Markdown lives in the iCloud vault; the index, DB, and model cache live
//! OUTSIDE iCloud and are rebuildable. This module is the single source of truth for those paths.

use std::path::PathBuf;

use thiserror::Error;

use crate::path_error::{PathError, at};
use crate::path_safety;

#[derive(Debug, Error)]
pub enum Error {
    #[error("cannot resolve home directory")]
    NoHome,
    #[error(
        "{label} {} resolves inside vault {} — G1 requires all derived state outside iCloud",
        path.display(),
        vault.display()
    )]
    InsideVault {
        label: &'static str,
        path: PathBuf,
        vault: PathBuf,
    },
    #[error(transparent)]
    Safety(#[from] path_safety::Error),
    #[error(transparent)]
    Path(#[from] PathError),
}

type Result<T> = std::result::Result<T, Error>;

/// Default embedding model + its dimensionality. Pinned into the `meta` table at index time so a
/// change forces a `reindex` (guardrail G4). EmbeddingGemma-300M: 768-dim, 2048-token context,
/// ~+8 MTEB over bge-small, 100+ languages. A built-in fastembed variant
/// (`EmbeddingModel::EmbeddingGemma300M`); see [ADR 0006](../design/adr/0006-embeddings-local-no-daemon.md).
pub const EMBED_MODEL: &str = "google/embeddinggemma-300m";
pub const EMBED_DIMS: usize = 768;

/// Bump when the chunker changes shape OR when index-time extraction changes the per-chunk row, so a
/// mismatch in the `meta` table forces a one-time reindex and existing vaults self-heal on upgrade
/// (v2 = stop indexing YAML frontmatter; v3 = token-budgeted sub-splitting of oversize sections, sized
/// to the embedder context window — G20; v4 = persist per-note `created_at`/`source` from frontmatter
/// onto every chunk for the `--since`/`--source` filters — [ADR 0017](../design/adr/0017-indexed-frontmatter-filters.md);
/// v5 = drop empty heading-only chunks, with a title fallback so a stub note stays indexed;
/// v6 = index valid non-Vagus producer JSON as kind-separated metadata chunks —
/// [ADR 0028](../design/adr/0028-searchable-producer-metadata.md)).
pub const CHUNK_VERSION: &str = "6";

/// Identity of the usearch vector index (ADR 0019), pinned in the `meta` table alongside the embedding
/// identity (G4). Bump this when the HNSW build parameters or the on-disk index format change so the
/// `.usearch` sidecar is rebuilt from the existing f32 BLOBs (no re-embed). Independent of
/// `CHUNK_VERSION`: the vectors themselves are unchanged, so bumping this must NOT force a re-embed.
pub const VEC_INDEX_VERSION: &str = "1";

#[derive(Debug, Clone)]
pub struct Config {
    /// Markdown vault (in iCloud), default `~/brain`. Override: `VAGUS_VAULT`.
    pub vault: PathBuf,
    /// Derived index state (NOT in iCloud), default `~/.local/share/vagus`. Override: `VAGUS_DATA_DIR`.
    pub data_dir: PathBuf,
    /// Cached ONNX model (NOT in iCloud), default `~/Library/Caches/vagus/models`.
    /// Override: `VAGUS_CACHE_DIR` or `FASTEMBED_CACHE_DIR`.
    pub cache_dir: PathBuf,
}

impl Config {
    pub fn load() -> Result<Self> {
        let home = dirs::home_dir().ok_or(Error::NoHome)?;

        let vault = std::env::var_os("VAGUS_VAULT")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("brain"));

        // Prefer XDG-style ~/.local/share even on macOS (dirs::data_dir() would give
        // ~/Library/Application Support); the guardrails specify ~/.local/share/vagus.
        let data_dir = std::env::var_os("VAGUS_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("XDG_DATA_HOME").map(|x| PathBuf::from(x).join("vagus")))
            .unwrap_or_else(|| home.join(".local/share/vagus"));

        // ~/Library/Caches/vagus/models on macOS via dirs::cache_dir().
        let cache_dir = std::env::var_os("VAGUS_CACHE_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("FASTEMBED_CACHE_DIR").map(PathBuf::from))
            .unwrap_or_else(|| {
                dirs::cache_dir()
                    .unwrap_or_else(|| home.join(".cache"))
                    .join("vagus/models")
            });

        Ok(Self {
            vault,
            data_dir,
            cache_dir,
        })
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("meta.db")
    }

    pub fn tantivy_dir(&self) -> PathBuf {
        self.data_dir.join("tantivy")
    }

    /// The usearch HNSW vector index sidecar (ADR 0019). A derived cache (G2) OUTSIDE iCloud (G1),
    /// rebuildable from the f32 BLOBs in `meta.db`; never point mmap at anything in the vault.
    pub fn vector_path(&self) -> PathBuf {
        self.data_dir.join("vectors.usearch")
    }

    /// Refuse every lexical, missing-path, and symlink-alias spelling that would put derived state in
    /// the Markdown vault (G1). This is called before commands can open/create meta.db or a model.
    pub fn validate_storage_separation(&self) -> Result<()> {
        for (label, path) in [
            ("data directory", &self.data_dir),
            ("model cache", &self.cache_dir),
        ] {
            if path_safety::at_or_within(path, &self.vault)? {
                return Err(Error::InsideVault {
                    label,
                    path: path.clone(),
                    vault: self.vault.clone(),
                });
            }
        }
        Ok(())
    }

    /// Create the derived-state directories (NOT the vault — that is the user's iCloud folder).
    pub fn ensure_dirs(&self) -> Result<()> {
        self.validate_storage_separation()?;
        std::fs::create_dir_all(&self.data_dir).map_err(at("creating data dir", &self.data_dir))?;
        std::fs::create_dir_all(&self.cache_dir)
            .map_err(at("creating cache dir", &self.cache_dir))?;
        // Recheck after creation: a missing ancestor may have exposed a symlink alias meanwhile.
        self.validate_storage_separation()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::testdir::TempDir;

    #[test]
    fn storage_separation_rejects_missing_paths_under_vault() {
        let dir = TempDir::new("config-storage-missing");
        let cfg = Config {
            vault: dir.path().join("vault"),
            data_dir: dir.path().join("vault/missing/data"),
            cache_dir: dir.path().join("cache"),
        };
        assert!(cfg.validate_storage_separation().is_err());
        assert!(!cfg.vault.exists());
    }

    #[cfg(unix)]
    #[test]
    fn storage_separation_rejects_symlink_aliases() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new("config-storage-alias");
        let vault = dir.path().join("vault");
        std::fs::create_dir(&vault).unwrap();
        let alias = dir.path().join("alias");
        symlink(&vault, &alias).unwrap();
        let cfg = Config {
            vault,
            data_dir: alias.join("data"),
            cache_dir: dir.path().join("cache"),
        };
        assert!(cfg.validate_storage_separation().is_err());
    }
}
