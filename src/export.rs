//! `vagus vectors export`: coherent dump of the embedding matrix for offline analysis.
//!
//! Writes three files into an explicit `--out`: the vector matrix (`vectors.npy`, NumPy v1.0 C-order
//! f32, or raw LE f32 `vectors.f32` with `--format f32`), `meta.jsonl` (one row per matrix row, same
//! order), and `manifest.json` (embedding identity + shape). SQLite rows and identity are read from one
//! transaction and streamed through fresh staging files. The manifest is published last as the
//! completion marker. Output paths are resolved fail-closed and may never enter the Markdown vault
//! (G1). Instrumentation only — no embed/index/RRF change, so no new ADR.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::num::{ParseIntError, TryFromIntError};
use std::path::{Path, PathBuf};

use rusqlite::OptionalExtension;
use serde::Serialize;
use thiserror::Error;

use crate::config::Config;
use crate::db::{self, Db};
use crate::path_error::{PathError, at};
use crate::path_safety;

#[derive(Debug, Error)]
pub enum Error {
    #[error("resolving current directory")]
    CurrentDir(#[source] io::Error),
    #[error("could not allocate a fresh export staging directory")]
    NoStagingDir,
    #[error("--out {} has no parent directory", .0.display())]
    NoParent(PathBuf),
    #[error("refusing to use a filesystem root as --out")]
    FilesystemRoot,
    #[error("--out {} is a symlink; choose a real directory", .0.display())]
    Symlink(PathBuf),
    #[error("--out {} exists and is not a directory", .0.display())]
    ExistingFile(PathBuf),
    #[error("--out {} is not empty; pass --force to overwrite", .0.display())]
    NotEmpty(PathBuf),
    #[error(
        "--out {} is inside the vault ({}) — G1: the vault holds Markdown only",
        out.display(),
        vault.display()
    )]
    InsideVault { out: PathBuf, vault: PathBuf },
    #[error(
        "--out resolved differently after creating its parent ({} -> {})",
        out.display(),
        now.display()
    )]
    MovedWhileCreating { out: PathBuf, now: PathBuf },
    #[error(
        "--out changed while exporting ({} -> {}); refusing to publish",
        out.display(),
        now.display()
    )]
    MovedWhileExporting { out: PathBuf, now: PathBuf },
    #[error("--out {} became a symlink; refusing to publish", .0.display())]
    BecameSymlink(PathBuf),
    #[error("--out {} is not a directory", .0.display())]
    NotADirectory(PathBuf),
    #[error("--out {} became non-empty; pass --force to overwrite", .0.display())]
    BecameNonEmpty(PathBuf),
    #[error("refusing to replace directory artifact {}", .0.display())]
    DirectoryArtifact(PathBuf),
    #[error("publishing {} -> {}", from.display(), to.display())]
    Publish {
        from: PathBuf,
        to: PathBuf,
        source: io::Error,
    },
    #[error("starting export read transaction")]
    Begin(#[source] rusqlite::Error),
    #[error("finishing export read transaction")]
    Finish(#[source] rusqlite::Error),
    #[error("embedding identity is not pinned — run `vagus reindex`")]
    IdentityNotPinned,
    #[error("invalid pinned embed_dims {raw:?}; reindex")]
    InvalidDims { raw: String, source: ParseIntError },
    #[error("nothing embedded and no embedding dimensions pinned — run `vagus reindex`")]
    DimsNotPinned,
    #[error("pinned embed_dims is zero; reindex")]
    ZeroDims,
    #[error("pinned embed_dims is too large")]
    DimsTooLarge,
    #[error("negative embedded row count")]
    NegativeRowCount(#[source] TryFromIntError),
    #[error("negative chunk body length")]
    NegativeBodyLength(#[source] TryFromIntError),
    #[error(
        "chunk {chunk_id} has a {found}-byte embedding, expected {expected} (dims {dims}) — DB embedding space is inconsistent (G4); reindex"
    )]
    EmbeddingSize {
        chunk_id: String,
        found: usize,
        expected: usize,
        dims: usize,
    },
    #[error("snapshot row count changed unexpectedly: counted {counted}, streamed {streamed}")]
    RowCountChanged { counted: usize, streamed: usize },
    #[error(transparent)]
    Safety(#[from] path_safety::Error),
    #[error(transparent)]
    Path(#[from] PathError),
    #[error(transparent)]
    Db(#[from] db::Error),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Integer(#[from] TryFromIntError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ExportFormat {
    /// NumPy `.npy` v1.0 (C-order float32) — `numpy.load()` reads it directly.
    Npy,
    /// Raw little-endian f32, `N*dims*4` bytes, no header.
    F32,
}

impl ExportFormat {
    fn tag(self) -> &'static str {
        match self {
            ExportFormat::Npy => "npy",
            ExportFormat::F32 => "f32",
        }
    }

    fn vectors_file(self) -> &'static str {
        match self {
            ExportFormat::Npy => "vectors.npy",
            ExportFormat::F32 => "vectors.f32",
        }
    }
}

/// `manifest.json`: the embedding space (G4 identity) + array shape a consumer needs.
#[derive(Serialize)]
struct Manifest<'a> {
    embed_model: &'a str,
    dims: usize,
    count: usize,
    skipped_unembedded: i64,
    order: &'a str,
    dtype: &'a str,
    vectors_file: &'a str,
    format: &'a str,
}

/// One `meta.jsonl` line, in matrix-row order.
#[derive(Serialize)]
struct MetaRow<'a> {
    i: usize,
    chunk_id: &'a str,
    path: &'a str,
    ord: i64,
    heading: &'a str,
    blen: usize,
    created_at: Option<i64>,
    source: Option<&'a str>,
    vec_key: Option<u64>,
}

/// Stable `--json` summary (one object).
#[derive(Serialize)]
struct Summary<'a> {
    out: String,
    count: usize,
    dims: usize,
    embed_model: &'a str,
    format: &'a str,
    skipped: i64,
    files: [&'a str; 3],
}

struct Snapshot {
    embed_model: String,
    dims: usize,
    count: usize,
    skipped: i64,
}

/// Fresh sibling staging directory. It is removed on every error path; successful publication either
/// renames it into place or disarms cleanup after moving all payloads out.
struct StageDir {
    path: PathBuf,
    cleanup: bool,
}

impl StageDir {
    fn create(parent: &Path) -> Result<Self> {
        for attempt in 0..1024_u16 {
            let path = parent.join(format!(
                ".vagus-vector-export-stage-{}-{attempt}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => {
                    return Ok(Self {
                        path,
                        cleanup: true,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(at("creating", &path)(e).into()),
            }
        }
        Err(Error::NoStagingDir)
    }

    fn disarm(&mut self) {
        self.cleanup = false;
    }
}

impl Drop for StageDir {
    fn drop(&mut self) {
        if self.cleanup
            && let Err(error) = fs::remove_dir_all(&self.path)
        {
            eprintln!(
                "vagus: could not remove staging directory {}: {error}",
                self.path.display()
            );
        }
    }
}

pub fn export(
    cfg: &Config,
    out: &Path,
    format: ExportFormat,
    force: bool,
    json: bool,
) -> Result<()> {
    let cwd = std::env::current_dir().map_err(Error::CurrentDir)?;
    let out = prepare_output(out, &cfg.vault, &cwd, force)?;
    let parent = out.parent().ok_or_else(|| Error::NoParent(out.clone()))?;
    let mut stage = StageDir::create(parent)?;

    // Db::open can apply the same derived-cache schema migrations as doctor/status. The actual export
    // then reads identity, counts, and rows from one coherent transaction and never loads a model.
    let db = Db::open(&cfg.db_path())?;
    let snapshot = write_staged_snapshot(&db, &stage.path, format, || {})?;

    // Re-resolve after staging so an intervening symlink/path change fails closed before publication.
    let checked = safe_output_path_with_cwd(&out, &cfg.vault, &cwd)?;
    if checked != out {
        return Err(Error::MovedWhileExporting { out, now: checked });
    }
    publish_staged(&mut stage, &out, force, format.vectors_file())?;

    if json {
        let summary = Summary {
            out: out.display().to_string(),
            count: snapshot.count,
            dims: snapshot.dims,
            embed_model: &snapshot.embed_model,
            format: format.tag(),
            skipped: snapshot.skipped,
            files: [format.vectors_file(), "meta.jsonl", "manifest.json"],
        };
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        println!(
            "exported {} vectors ({} dims, {}) -> {}",
            snapshot.count,
            snapshot.dims,
            snapshot.embed_model,
            out.display()
        );
        if snapshot.skipped > 0 {
            println!("  skipped {} unembedded chunk(s)", snapshot.skipped);
        }
        println!(
            "  files: {}, meta.jsonl, manifest.json",
            format.vectors_file()
        );
    }
    Ok(())
}

fn prepare_output(out: &Path, vault: &Path, cwd: &Path, force: bool) -> Result<PathBuf> {
    let out = safe_output_path_with_cwd(out, vault, cwd)?;
    if out.parent().is_none() {
        return Err(Error::FilesystemRoot);
    }

    if let Ok(meta) = fs::symlink_metadata(&out) {
        if meta.file_type().is_symlink() {
            return Err(Error::Symlink(out));
        }
        if !meta.is_dir() {
            return Err(Error::ExistingFile(out));
        }
        if !force && dir_non_empty(&out)? {
            return Err(Error::NotEmpty(out));
        }
    }

    let parent = out.parent().ok_or_else(|| Error::NoParent(out.clone()))?;
    fs::create_dir_all(parent).map_err(at("creating", &parent))?;

    // Creating missing ancestors can expose a symlink alias not visible in the first lexical pass.
    let checked = safe_output_path_with_cwd(&out, vault, cwd)?;
    if checked != out {
        return Err(Error::MovedWhileCreating { out, now: checked });
    }
    Ok(out)
}

/// Resolve relative paths, lexical `..`, existing symlink ancestors, and unresolved suffixes. Refuse
/// any destination at or below the similarly resolved vault path, including when the vault does not
/// exist yet. Errors fail closed rather than turning an unreadable path into "outside".
fn safe_output_path_with_cwd(out: &Path, vault: &Path, cwd: &Path) -> Result<PathBuf> {
    let out_abs = path_safety::absolute_from(out, cwd)?;
    if let Ok(meta) = fs::symlink_metadata(&out_abs)
        && meta.file_type().is_symlink()
    {
        return Err(Error::Symlink(out_abs));
    }
    let out_resolved = path_safety::resolve_from(&out_abs, cwd)?;
    let vault_resolved = path_safety::resolve_from(vault, cwd)?;
    if out_resolved.starts_with(&vault_resolved) {
        return Err(Error::InsideVault {
            out: out.to_path_buf(),
            vault: vault.to_path_buf(),
        });
    }
    Ok(out_resolved)
}

fn dir_non_empty(path: &Path) -> Result<bool> {
    let mut entries = fs::read_dir(path).map_err(at("inspecting", &path))?;
    Ok(entries.next().transpose()?.is_some())
}

fn create_new(path: &Path) -> Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(at("creating fresh staging file", &path))
        .map_err(Error::from)
}

fn flush_and_sync(mut writer: BufWriter<File>, path: &Path) -> Result<()> {
    writer.flush().map_err(at("flushing", &path))?;
    writer.get_ref().sync_all().map_err(at("syncing", &path))?;
    Ok(())
}

/// Stream one coherent SQLite snapshot into fresh staged artifacts. `before_rows` exists solely to
/// exercise snapshot isolation in tests; production passes a no-op.
fn write_staged_snapshot<F>(
    db: &Db,
    stage: &Path,
    format: ExportFormat,
    before_rows: F,
) -> Result<Snapshot>
where
    F: FnOnce(),
{
    let tx = db.conn.unchecked_transaction().map_err(Error::Begin)?;

    let embed_model: String = tx
        .query_row("SELECT v FROM meta WHERE k='embed_model'", [], |r| r.get(0))
        .optional()?
        .ok_or(Error::IdentityNotPinned)?;

    let dims: usize = match tx
        .query_row("SELECT v FROM meta WHERE k='embed_dims'", [], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
    {
        Some(raw) => raw
            .parse()
            .map_err(|source| Error::InvalidDims { raw, source })?,
        None => {
            let bytes: Option<i64> = tx
                .query_row(
                    "SELECT length(embedding) FROM chunks WHERE embedding IS NOT NULL LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            match bytes {
                Some(n) if n > 0 && n % 4 == 0 => usize::try_from(n / 4)?,
                _ => return Err(Error::DimsNotPinned),
            }
        }
    };
    if dims == 0 {
        return Err(Error::ZeroDims);
    }
    let expected_bytes = dims.checked_mul(4).ok_or(Error::DimsTooLarge)?;

    let count_i64: i64 = tx.query_row(
        "SELECT count(*) FROM chunks WHERE embedding IS NOT NULL",
        [],
        |r| r.get(0),
    )?;
    let count = usize::try_from(count_i64).map_err(Error::NegativeRowCount)?;
    let skipped: i64 = tx.query_row(
        "SELECT count(*) FROM chunks WHERE embedding IS NULL",
        [],
        |r| r.get(0),
    )?;

    // The transaction has performed reads and therefore fixed its WAL snapshot before the hook.
    before_rows();

    let vectors_file = format.vectors_file();
    let vectors_path = stage.join(vectors_file);
    let meta_path = stage.join("meta.jsonl");
    let manifest_path = stage.join("manifest.json");
    let mut vectors = BufWriter::new(create_new(&vectors_path)?);
    let mut meta = BufWriter::new(create_new(&meta_path)?);
    if format == ExportFormat::Npy {
        vectors.write_all(&npy_header(count, dims))?;
    }

    let actual = {
        let mut stmt = tx.prepare(
            "SELECT id, path, ord, heading_path, length(body), created_at, source, vec_key, embedding
             FROM chunks WHERE embedding IS NOT NULL ORDER BY path, ord",
        )?;
        let mut rows = stmt.query([])?;
        let mut i = 0_usize;
        while let Some(row) = rows.next()? {
            let chunk_id: String = row.get(0)?;
            let path: String = row.get(1)?;
            let ord: i64 = row.get(2)?;
            let heading: String = row.get(3)?;
            let blen_i64: i64 = row.get(4)?;
            let created_at: Option<i64> = row.get(5)?;
            let source: Option<String> = row.get(6)?;
            let vec_key: Option<i64> = row.get(7)?;
            let embedding: Vec<u8> = row.get(8)?;

            if embedding.len() != expected_bytes {
                return Err(Error::EmbeddingSize {
                    chunk_id,
                    found: embedding.len(),
                    expected: expected_bytes,
                    dims,
                });
            }
            vectors.write_all(&embedding)?;
            let row = MetaRow {
                i,
                chunk_id: &chunk_id,
                path: &path,
                ord,
                heading: &heading,
                blen: usize::try_from(blen_i64).map_err(Error::NegativeBodyLength)?,
                created_at,
                source: source.as_deref(),
                vec_key: vec_key.map(|key| key as u64),
            };
            serde_json::to_writer(&mut meta, &row)?;
            meta.write_all(b"\n")?;
            i += 1;
        }
        i
    };
    if actual != count {
        return Err(Error::RowCountChanged {
            counted: count,
            streamed: actual,
        });
    }
    flush_and_sync(vectors, &vectors_path)?;
    flush_and_sync(meta, &meta_path)?;

    let manifest = Manifest {
        embed_model: &embed_model,
        dims,
        count,
        skipped_unembedded: skipped,
        order: "path,ord",
        dtype: "<f4",
        vectors_file,
        format: format.tag(),
    };
    let mut manifest_writer = BufWriter::new(create_new(&manifest_path)?);
    serde_json::to_writer_pretty(&mut manifest_writer, &manifest)?;
    manifest_writer.write_all(b"\n")?;
    flush_and_sync(manifest_writer, &manifest_path)?;

    tx.commit().map_err(Error::Finish)?;
    Ok(Snapshot {
        embed_model,
        dims,
        count,
        skipped,
    })
}

/// Publish staged files. For an existing directory the old manifest is removed first, payloads are
/// replaced by rename (never opened through a leaf symlink), and the new manifest is renamed last.
/// Thus any interrupted/failed forced export lacks the completion marker instead of blessing a mixed
/// dataset. A new output directory is published with one directory rename.
fn publish_staged(stage: &mut StageDir, out: &Path, force: bool, vectors_file: &str) -> Result<()> {
    match fs::symlink_metadata(out) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::rename(&stage.path, out).map_err(at("publishing", &out))?;
            stage.disarm();
            return Ok(());
        }
        Err(e) => return Err(at("inspecting", &out)(e).into()),
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(Error::BecameSymlink(out.to_path_buf()));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(Error::NotADirectory(out.to_path_buf()));
        }
        Ok(_) => {}
    }
    if !force && dir_non_empty(out)? {
        return Err(Error::BecameNonEmpty(out.to_path_buf()));
    }

    // Invalidate any prior completed generation before changing either payload.
    remove_leaf_if_present(&out.join("manifest.json"))?;
    install_staged_file(&stage.path.join(vectors_file), &out.join(vectors_file))?;
    install_staged_file(&stage.path.join("meta.jsonl"), &out.join("meta.jsonl"))?;
    // Completion marker is always last.
    install_staged_file(
        &stage.path.join("manifest.json"),
        &out.join("manifest.json"),
    )?;
    fs::remove_dir(&stage.path).map_err(at("removing staging directory", &stage.path))?;
    stage.disarm();
    Ok(())
}

fn remove_leaf_if_present(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            Err(Error::DirectoryArtifact(path.to_path_buf()))
        }
        Ok(_) => Ok(fs::remove_file(path).map_err(at("removing", path))?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(at("inspecting", &path)(e).into()),
    }
}

fn install_staged_file(src: &Path, dest: &Path) -> Result<()> {
    remove_leaf_if_present(dest)?;
    fs::rename(src, dest).map_err(|source| Error::Publish {
        from: src.to_path_buf(),
        to: dest.to_path_buf(),
        source,
    })
}

/// NumPy v1.0 header for a C-order (row-major) float32 array of shape `(n, d)`. Dependency-free.
///
/// Layout: magic `\x93NUMPY`, version `\x01\x00`, u16-LE header length, then the ASCII dict padded
/// with spaces so the whole preamble is a multiple of 64 bytes and ends in `\n`.
fn npy_header(n: usize, d: usize) -> Vec<u8> {
    let dict = format!("{{'descr': '<f4', 'fortran_order': False, 'shape': ({n}, {d}), }}");
    const PREAMBLE: usize = 6 + 2 + 2;
    let unpadded = PREAMBLE + dict.len() + 1;
    let pad = (64 - unpadded % 64) % 64;
    let mut header = dict.into_bytes();
    header.extend(std::iter::repeat_n(b' ', pad));
    header.push(b'\n');

    let mut out = Vec::with_capacity(PREAMBLE + header.len());
    out.extend_from_slice(b"\x93NUMPY");
    out.extend_from_slice(&[0x01, 0x00]);
    out.extend_from_slice(&(header.len() as u16).to_le_bytes());
    out.extend_from_slice(&header);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::Chunk;
    use crate::util::testdir::TempDir;

    #[test]
    fn npy_header_shape_and_alignment() {
        let h = npy_header(2, 3);
        assert_eq!(&h[..6], b"\x93NUMPY");
        assert_eq!(&h[6..8], &[0x01, 0x00], "version 1.0");
        assert_eq!(h.len() % 64, 0, "preamble is 64-byte aligned");
        assert_eq!(*h.last().unwrap(), b'\n', "header ends with newline");
        let hlen = u16::from_le_bytes([h[8], h[9]]) as usize;
        assert_eq!(10 + hlen, h.len(), "declared header length matches");
        let dict = std::str::from_utf8(&h[10..]).unwrap();
        assert!(dict.contains("'descr': '<f4'"));
        assert!(dict.contains("'fortran_order': False"));
        assert!(
            dict.contains("'shape': (2, 3), "),
            "shape tuple present: {dict:?}"
        );
    }

    #[test]
    fn summary_json_shape_is_stable() {
        let s = Summary {
            out: "/tmp/x".into(),
            count: 3,
            dims: 768,
            embed_model: "m",
            format: "npy",
            skipped: 1,
            files: ["vectors.npy", "meta.jsonl", "manifest.json"],
        };
        let v = serde_json::to_value(&s).unwrap();
        let obj = v.as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "count",
                "dims",
                "embed_model",
                "files",
                "format",
                "out",
                "skipped"
            ]
        );
        assert_eq!(obj["files"].as_array().unwrap().len(), 3);
    }

    fn cfg_with_db(tag: &str) -> (TempDir, Config) {
        let dir = TempDir::new(tag);
        let cfg = Config {
            vault: dir.path().join("vault"),
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
        };
        (dir, cfg)
    }

    fn chunk(path: &str, ord: usize, body: &str) -> Chunk {
        Chunk {
            id: crate::util::sha256_hex(format!("{path}#{ord}").as_bytes()),
            ord,
            kind: crate::chunk::ChunkKind::Content,
            heading_path: format!("H{ord}"),
            body: body.into(),
        }
    }

    fn seed(db: &Db) {
        db.meta_set("embed_model", "test/model").unwrap();
        db.meta_set("embed_dims", "3").unwrap();
        db.upsert_file("b.md", 1.0, "sha", 1).unwrap();
        db.upsert_file("a.md", 1.0, "sha", 1).unwrap();
        db.replace_chunks("b.md", &[chunk("b.md", 0, "beta")], None, None)
            .unwrap();
        db.replace_chunks(
            "a.md",
            &[chunk("a.md", 0, "one"), chunk("a.md", 1, "two")],
            Some(42),
            Some("web"),
        )
        .unwrap();
        for c in [chunk("b.md", 0, "beta"), chunk("a.md", 0, "one")] {
            db.set_embedding(&c.id, &[1.0, 2.0, 3.0]).unwrap();
        }
        db.set_embedding(&chunk("a.md", 1, "two").id, &[4.0, 5.0, 6.0])
            .unwrap();
    }

    #[test]
    fn export_npy_roundtrip() {
        let (dir, cfg) = cfg_with_db("export-npy");
        let db = Db::open(&cfg.db_path()).unwrap();
        seed(&db);

        let out = dir.path().join("out");
        export(&cfg, &out, ExportFormat::Npy, false, false).unwrap();

        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(out.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["embed_model"], "test/model");
        assert_eq!(manifest["dims"], 3);
        assert_eq!(manifest["count"], 3);
        assert_eq!(manifest["order"], "path,ord");
        assert_eq!(manifest["vectors_file"], "vectors.npy");

        let meta = fs::read_to_string(out.join("meta.jsonl")).unwrap();
        let rows: Vec<serde_json::Value> = meta
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let order: Vec<(&str, i64)> = rows
            .iter()
            .map(|row| (row["path"].as_str().unwrap(), row["ord"].as_i64().unwrap()))
            .collect();
        assert_eq!(order, [("a.md", 0), ("a.md", 1), ("b.md", 0)]);
        assert_eq!(rows[0]["i"], 0);
        assert_eq!(rows[0]["created_at"], 42);
        assert_eq!(rows[0]["source"], "web");
        assert_eq!(rows[0]["blen"], 3);

        let npy = fs::read(out.join("vectors.npy")).unwrap();
        let hlen = u16::from_le_bytes([npy[8], npy[9]]) as usize;
        let header_end = 10 + hlen;
        assert_eq!(header_end % 64, 0);
        assert_eq!(npy.len(), header_end + 3 * 3 * 4);
        let first: Vec<f32> = npy[header_end..header_end + 12]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_le_bytes(*c))
            .collect();
        assert_eq!(first, [1.0, 2.0, 3.0]);
    }

    #[test]
    fn export_f32_raw_bytes() {
        let (dir, cfg) = cfg_with_db("export-f32");
        let db = Db::open(&cfg.db_path()).unwrap();
        seed(&db);
        let out = dir.path().join("out");
        export(&cfg, &out, ExportFormat::F32, false, false).unwrap();
        assert_eq!(fs::read(out.join("vectors.f32")).unwrap().len(), 3 * 3 * 4);
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(out.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["vectors_file"], "vectors.f32");
        assert_eq!(manifest["format"], "f32");
    }

    #[test]
    fn export_refuses_nonempty_out_without_force() {
        let (dir, cfg) = cfg_with_db("export-nonempty");
        let db = Db::open(&cfg.db_path()).unwrap();
        seed(&db);
        let out = dir.path().join("out");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("keep.txt"), "x").unwrap();
        assert!(export(&cfg, &out, ExportFormat::Npy, false, false).is_err());
        export(&cfg, &out, ExportFormat::Npy, true, false).unwrap();
        assert!(out.join("vectors.npy").exists());
        assert!(
            out.join("keep.txt").exists(),
            "force replaces only export artifacts"
        );
    }

    #[test]
    fn path_resolution_rejects_relative_missing_and_dotdot_vault_destinations() {
        let (dir, cfg) = cfg_with_db("export-paths");
        fs::create_dir_all(&cfg.vault).unwrap();
        assert!(safe_output_path_with_cwd(Path::new("export"), &cfg.vault, &cfg.vault).is_err());

        let missing_vault = dir.path().join("missing-vault");
        assert!(
            safe_output_path_with_cwd(&missing_vault.join("export"), &missing_vault, dir.path())
                .is_err()
        );
        assert!(!missing_vault.exists());

        let crafted = dir.path().join("outside/new/../../vault/export");
        assert!(safe_output_path_with_cwd(&crafted, &cfg.vault, dir.path()).is_err());
    }

    #[test]
    fn export_refuses_out_inside_vault_before_creating_it() {
        let (_dir, cfg) = cfg_with_db("export-in-vault");
        let db = Db::open(&cfg.db_path()).unwrap();
        seed(&db);
        let out = cfg.vault.join("export");
        let err = export(&cfg, &out, ExportFormat::Npy, false, false).unwrap_err();
        assert!(matches!(err, Error::InsideVault { .. }), "err: {err}");
        assert!(
            !cfg.vault.exists(),
            "must not create even a missing vault ancestor"
        );
    }

    #[cfg(unix)]
    #[test]
    fn force_replaces_artifact_symlink_without_following_it() {
        use std::os::unix::fs::symlink;

        let (dir, cfg) = cfg_with_db("export-leaf-symlink");
        let db = Db::open(&cfg.db_path()).unwrap();
        seed(&db);
        fs::create_dir_all(&cfg.vault).unwrap();
        let note = cfg.vault.join("note.md");
        fs::write(&note, "do not overwrite").unwrap();
        let out = dir.path().join("out");
        fs::create_dir_all(&out).unwrap();
        symlink(&note, out.join("vectors.npy")).unwrap();

        export(&cfg, &out, ExportFormat::Npy, true, false).unwrap();
        assert_eq!(fs::read_to_string(note).unwrap(), "do not overwrite");
        assert!(
            !fs::symlink_metadata(out.join("vectors.npy"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn directory_inspection_errors_are_not_treated_as_empty() {
        let dir = TempDir::new("export-read-dir-error");
        assert!(dir_non_empty(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn failed_publish_removes_old_completion_marker() {
        let dir = TempDir::new("export-publish-failure");
        let parent = dir.path();
        let out = parent.join("out");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("manifest.json"), "old valid manifest").unwrap();
        fs::write(out.join("vectors.npy"), "old vectors").unwrap();
        fs::write(out.join("meta.jsonl"), "old metadata").unwrap();

        let mut stage = StageDir::create(parent).unwrap();
        fs::write(stage.path.join("vectors.npy"), "new vectors").unwrap();
        // meta.jsonl is deliberately absent: publication fails after vectors move.
        assert!(publish_staged(&mut stage, &out, true, "vectors.npy").is_err());
        assert!(!out.join("manifest.json").exists());
    }

    #[test]
    fn rows_and_identity_come_from_one_sqlite_snapshot() {
        let (dir, cfg) = cfg_with_db("export-snapshot");
        let db = Db::open(&cfg.db_path()).unwrap();
        seed(&db);
        let stage = dir.path().join("stage");
        fs::create_dir(&stage).unwrap();
        let db_path = cfg.db_path();
        let first = chunk("a.md", 0, "one").id;

        let snapshot = write_staged_snapshot(&db, &stage, ExportFormat::F32, || {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.busy_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            conn.execute("UPDATE meta SET v='new/model' WHERE k='embed_model'", [])
                .unwrap();
            let bytes: Vec<u8> = [9.0_f32, 9.0, 9.0]
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect();
            conn.execute(
                "UPDATE chunks SET embedding=?1 WHERE id=?2",
                rusqlite::params![bytes, first],
            )
            .unwrap();
        })
        .unwrap();

        assert_eq!(snapshot.embed_model, "test/model");
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(stage.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["embed_model"], "test/model");
        let raw = fs::read(stage.join("vectors.f32")).unwrap();
        let old_first = [1.0_f32, 2.0, 3.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>();
        assert_eq!(&raw[..12], old_first.as_slice());
    }
}
