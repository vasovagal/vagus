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

// Changing this makes every existing index refuse until `vagus reindex`.
pub const EMBED_MODEL: &str = "google/embeddinggemma-300m";
pub const EMBED_DIMS: usize = 768;

// Bump when chunking or index-time extraction changes a chunk row: a mismatch rebuilds the index on
// upgrade.
pub const CHUNK_VERSION: &str = "6";

// Bump when the HNSW parameters or the file format change: the sidecar is repacked from SQLite with
// no re-embedding.
pub const VEC_INDEX_VERSION: &str = "1";

#[derive(Debug, Clone)]
pub struct Config {
    pub vault: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl Config {
    pub fn load() -> Result<Self> {
        let home = dirs::home_dir().ok_or(Error::NoHome)?;

        let vault = std::env::var_os("VAGUS_VAULT")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("brain"));

        // XDG even on macOS, where `dirs::data_dir()` would give ~/Library/Application Support.
        let data_dir = std::env::var_os("VAGUS_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("XDG_DATA_HOME").map(|x| PathBuf::from(x).join("vagus")))
            .unwrap_or_else(|| home.join(".local/share/vagus"));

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

    pub fn vector_path(&self) -> PathBuf {
        self.data_dir.join("vectors.usearch")
    }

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

    pub fn ensure_dirs(&self) -> Result<()> {
        self.validate_storage_separation()?;
        std::fs::create_dir_all(&self.data_dir).map_err(at("creating data dir", &self.data_dir))?;
        std::fs::create_dir_all(&self.cache_dir)
            .map_err(at("creating cache dir", &self.cache_dir))?;
        // A newly created ancestor may have exposed a symlink alias.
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
