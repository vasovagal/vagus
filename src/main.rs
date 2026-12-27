//! vagus — local-first PARA second brain: a hybrid-search CLI over a plain-Markdown vault.
//!
//! See `design/` and `CLAUDE.md` for the hard invariants. In particular: only Markdown lives in the
//! iCloud vault; the index/DB/model-cache live outside iCloud and are a rebuildable cache — except
//! the `ticks` counters and explicit `tick_runs`/`tick_events` presentation provenance in meta.db,
//! which are local user data (ADR 0021/G25).

mod chunk;
mod config;
mod db;
mod embed;
mod eval;
mod export;
mod frontmatter;
mod index;
mod init;
mod interrupt;
mod lex;
mod notes;
mod path_error;
mod path_safety;
mod plugin;
mod provenance;
mod relevance;
mod report;
mod rerank;
#[cfg(feature = "generate")]
mod rewrite;
mod scope;
mod search;
mod skills;
mod ticks;
mod util;
mod vector;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{CommandFactory, Parser, Subcommand};
use thiserror::Error;

use config::Config;
use db::Db;

#[derive(Debug, Error)]
enum Error {
    #[cfg(not(feature = "generate"))]
    #[error("this build has no local rewriter (compiled without the `generate` feature)")]
    NoRewriter,
    #[error("refusing to open derived data at an unsafe path: {0}")]
    UnsafeDataDir(StorageError),
    #[error("model fetch/validation failed:\n  - {}", bullets(.0))]
    FetchModels(Vec<FetchError>),
    #[error(transparent)]
    Config(#[from] config::Error),
    #[error(transparent)]
    Db(#[from] db::Error),
    #[error(transparent)]
    Lex(#[from] lex::Error),
    #[error(transparent)]
    Index(#[from] index::Error),
    #[error(transparent)]
    Search(#[from] search::Error),
    #[error(transparent)]
    Eval(#[from] eval::Error),
    #[cfg(feature = "generate")]
    #[error(transparent)]
    Rewrite(#[from] rewrite::Error),
    #[error(transparent)]
    Notes(#[from] notes::Error),
    #[error(transparent)]
    Init(#[from] init::Error),
    #[error(transparent)]
    Skills(#[from] skills::Error),
    #[error(transparent)]
    Export(#[from] export::Error),
    #[error(transparent)]
    Ticks(#[from] ticks::Error),
    #[error(transparent)]
    Plugin(#[from] plugin::Error),
}

impl Error {
    fn interrupted(&self) -> Option<&index::Interrupted> {
        match self {
            Self::Index(error) => error.interrupted(),
            Self::Search(error) => error.interrupted(),
            Self::Notes(error) => error.interrupted(),
            Self::Plugin(error) => error.interrupted(),
            #[cfg(not(feature = "generate"))]
            Self::NoRewriter => None,
            #[cfg(feature = "generate")]
            Self::Rewrite(_) => None,
            Self::UnsafeDataDir(_)
            | Self::FetchModels(_)
            | Self::Config(_)
            | Self::Db(_)
            | Self::Lex(_)
            | Self::Eval(_)
            | Self::Init(_)
            | Self::Skills(_)
            | Self::Export(_)
            | Self::Ticks(_) => None,
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
enum StorageError {
    #[error("{} resolves inside vault {} (G1 violation)", path.display(), vault.display())]
    InsideVault { path: PathBuf, vault: PathBuf },
    #[error(transparent)]
    Safety(#[from] path_safety::Error),
}

#[derive(Debug, Error)]
enum FetchError {
    #[error("unsafe model-cache path: {0}")]
    Cache(StorageError),
    #[error("embedder: {0}")]
    Embedder(ModelError),
    #[error("reranker: {0}")]
    Reranker(ModelError),
}

#[derive(Debug, Error)]
enum ModelError {
    #[error(
        "embedder returned {found} values; expected {} finite values",
        config::EMBED_DIMS
    )]
    EmbedderValues { found: usize },
    #[error("reranker did not return one finite validation score")]
    RerankerScore,
    #[error("{model} loaded but its on-disk cache is incomplete")]
    IncompleteCache { model: &'static str },
    #[error(transparent)]
    Embed(#[from] embed::Error),
    #[error(transparent)]
    Rerank(#[from] rerank::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
}

fn bullets(errors: &[FetchError]) -> String {
    let lines: Vec<String> = errors.iter().map(ToString::to_string).collect();
    lines.join("\n  - ")
}

#[derive(Parser)]
#[command(
    name = "vagus",
    version,
    about = "Local-first PARA second brain: hybrid full-text + semantic search over a Markdown vault",
    after_help = concat!(
        "Plugins: any `vagus-<name>` on your PATH runs as `vagus <name>` (see `vagus plugins`).\n",
        "Home & docs: ",
        env!("CARGO_PKG_REPOSITORY")
    )
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Incremental index: sync changed/new/removed vault notes into the index.
    Index,
    /// Rebuild the whole derived index, or force-refresh a recent mtime window.
    Reindex {
        /// Force-reindex notes whose filesystem mtime is within this window (e.g. `10h`, `5d`,
        /// `3m`, or `1y`). The whole vault is snapshotted for new/deleted files, but older indexed
        /// notes are preserved instead of being re-embedded (ADR 0022).
        #[arg(long, value_name = "DURATION")]
        since: Option<util::SinceDuration>,
    },
    /// Compact the tantivy index (force-merge segments, drop tombstones) without re-embedding.
    Compact,
    /// Search the vault (hybrid by default).
    Search(search::SearchArgs),
    /// Score the fixed current index against vault-specific JSONL relevance judgments (ADR 0024).
    Eval(eval::EvalArgs),
    /// Apply ADR 0025's fixed statistical gate to baseline/candidate eval JSON reports.
    EvalGate {
        /// Baseline report from unmodified RRF k=60 on the frozen held-out qrels/index.
        baseline: PathBuf,
        /// Candidate report from the alternate-fusion binary on the identical qrels/index/config.
        candidate: PathBuf,
        /// Emit a stable gate report as JSON. Rejected candidates still exit nonzero.
        #[arg(long)]
        json: bool,
    },
    /// Expand a query into typed lex:/vec:/hyde: variants with the local model (tier-1 rewriter).
    Rewrite {
        /// The query to expand.
        query: String,
    },
    /// Create a new note in `00-Inbox/` and index it.
    AddNote(notes::AddNoteArgs),
    /// List notes currently in `00-Inbox/`.
    Inbox {
        /// Keep only notes created within this window (e.g. `10h`, `5d`, `3m`, or `1y`). Uses the
        /// same frontmatter `created` time and filesystem-mtime fallback as search.
        #[arg(long, value_name = "DURATION")]
        since: Option<util::SinceDuration>,
        #[arg(long)]
        json: bool,
    },
    /// Move a note into a PARA folder (enriching frontmatter), or suggest destinations.
    File(notes::FileArgs),
    /// Create or complete the vault's PARA folder layout (idempotent and fail-closed).
    Init {
        /// Use the fixed iCloud Drive Brain directory and symlink the configured vault path to it.
        #[arg(long)]
        icloud: bool,
    },
    /// Print a short guide to capturing, searching, and filing notes with PARA.
    Tutorial,
    /// Health check: vault, storage separation, model-cache presence, identity, and indexes.
    Doctor {
        /// Explicitly download and validate both ONNX models now. Plain doctor never downloads.
        #[arg(long)]
        fetch_models: bool,
    },
    /// Show index stats: counts, model/dims, paths, sizes.
    Status,
    /// Manage the bundled Claude Code / Codex skills (vagus-create-note / vagus-search / vagus-process-inbox).
    Skills {
        #[command(subcommand)]
        action: SkillsAction,
    },
    /// Export the embedding matrix for offline analysis without loading a model or changing vectors.
    Vectors {
        #[command(subcommand)]
        action: VectorsAction,
    },
    /// List discovered `vagus-<name>` plugins on your PATH.
    Plugins,
    /// Record a usage tick for one or more notes (used by the /vagus-search skill after presenting results).
    Tick {
        /// Vault-relative note paths (as printed in search hits); absolute paths inside the vault are
        /// accepted. Optional when --events carries the presented paths and rank provenance.
        #[arg(num_args(0..))]
        paths: Vec<String>,
        /// Versioned JSON `{run,events}` copied from an explicit search --tick-provenance response.
        /// Counter, run, and event rows commit atomically (ADR 0021/G25).
        #[arg(long, value_name = "JSON")]
        events: Option<String>,
        /// Persist the explicit --query alongside the run. Off by default because query text is user
        /// content; rank/config provenance itself contains no query or body text.
        #[arg(long)]
        store_query: bool,
        /// Query text to persist; valid only with --store-query and --events.
        #[arg(long, value_name = "TEXT")]
        query: Option<String>,
        /// Emit the new totals as stable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Hall of fame: the most-used notes by usage ticks.
    Fame {
        /// Max notes to show.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Include ticked notes no longer in the index (deleted or renamed outside vagus).
        #[arg(long)]
        all: bool,
        /// Emit stable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Presentation-rank diagnostics grouped by exact pipeline and corpus (selection-biased; ADR 0021).
    Ticks {
        /// Max distinct ticked notes to include (a note can have several pipeline/corpus rows).
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Include ticked notes no longer in the index (deleted or renamed outside vagus).
        #[arg(long)]
        all: bool,
        /// Emit a stable schema-versioned report.
        #[arg(long)]
        json: bool,
    },
    /// Run an external `vagus-<name>` plugin (any subcommand that isn't builtin).
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

#[derive(Subcommand)]
enum SkillsAction {
    /// Write the bundled skills into the selected agent's global skills directory.
    Install {
        /// Agent to install for (claude: ~/.claude/skills; codex: ~/.codex/skills).
        #[arg(long, value_enum, default_value = "claude")]
        agent: skills::Agent,
        /// Install into this directory instead of the selected agent's default.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Replace symlinks / divergent files without backing up.
        #[arg(long)]
        force: bool,
    },
    /// List the bundled skills and whether they're installed for the selected agent.
    List {
        /// Agent whose global skills directory to inspect.
        #[arg(long, value_enum, default_value = "claude")]
        agent: skills::Agent,
    },
}

#[derive(Subcommand)]
enum VectorsAction {
    /// Dump every embedded chunk's vector + metadata into DIR (vectors.(npy|f32) + meta.jsonl +
    /// manifest.json), in deterministic (path, ord) order. Uses one coherent DB snapshot.
    Export {
        /// Output directory (created; must not be inside your vault or be a symlink). Refuses a
        /// non-empty directory unless --force; the manifest is published last.
        #[arg(long)]
        out: PathBuf,
        /// Matrix format: `npy` (NumPy v1.0, C-order f32) or `f32` (raw little-endian f32).
        #[arg(long, value_enum, default_value_t = export::ExportFormat::Npy)]
        format: export::ExportFormat,
        /// Overwrite a non-empty --out directory.
        #[arg(long)]
        force: bool,
        /// Emit a stable one-object JSON summary instead of the human summary.
        #[arg(long)]
        json: bool,
    },
}

fn main() -> ExitCode {
    let Err(error) = run_cli() else {
        return ExitCode::SUCCESS;
    };
    // A Ctrl-C'd index run already committed its progress; say how to resume and exit like SIGINT.
    if let Some(stopped) = error.interrupted() {
        eprintln!("vagus: {stopped}");
        return ExitCode::from(130);
    }
    eprintln!("Error: {}", report::full(&error));
    ExitCode::FAILURE
}

// Every command that may open or create derived data enforces G1 first. Doctor loads the config
// without this check, so that it can print a diagnostic instead of failing before its report.
fn checked_config() -> Result<Config> {
    let cfg = Config::load()?;
    cfg.validate_storage_separation()?;
    Ok(cfg)
}

fn run_cli() -> Result<()> {
    match Cli::parse().command {
        // Pure report comparison: no vault/config/model/index is needed or touched.
        Command::EvalGate {
            baseline,
            candidate,
            json,
        } => eval::run_gate(&baseline, &candidate, json)?,
        Command::Doctor { fetch_models } => cmd_doctor(&Config::load()?, fetch_models)?,
        Command::Status => cmd_status(&checked_config()?)?,
        Command::Index => cmd_index(&checked_config()?)?,
        Command::Reindex { since } => cmd_reindex(&checked_config()?, since.as_ref())?,
        Command::Compact => cmd_compact(&checked_config()?)?,
        Command::Search(args) => search::run(&checked_config()?, &args)?,
        Command::Eval(args) => eval::run(&checked_config()?, &args)?,
        #[cfg(feature = "generate")]
        Command::Rewrite { query } => rewrite::run_cli(&checked_config()?, &query)?,
        #[cfg(not(feature = "generate"))]
        Command::Rewrite { query: _ } => {
            checked_config()?;
            return Err(Error::NoRewriter);
        }
        Command::AddNote(args) => notes::add_note(&checked_config()?, &args)?,
        Command::Inbox { since, json } => {
            let since = since.as_ref().map(util::SinceDuration::cutoff);
            notes::inbox(&checked_config()?, json, since)?;
        }
        Command::File(args) => notes::file(&checked_config()?, &args)?,
        Command::Init { icloud } => init::run(&checked_config()?, icloud)?,
        Command::Tutorial => cmd_tutorial(&checked_config()?),
        Command::Skills { action } => {
            checked_config()?;
            match action {
                SkillsAction::Install { agent, dir, force } => skills::install(agent, dir, force)?,
                SkillsAction::List { agent } => skills::list(agent)?,
            }
        }
        Command::Vectors {
            action:
                VectorsAction::Export {
                    out,
                    format,
                    force,
                    json,
                },
        } => export::export(&checked_config()?, &out, format, force, json)?,
        Command::Plugins => {
            checked_config()?;
            let builtins: Vec<String> = Cli::command()
                .get_subcommands()
                .map(|c| c.get_name().to_string())
                .collect();
            plugin::list(&builtins);
        }
        Command::Tick {
            paths,
            events,
            store_query,
            query,
            json,
        } => ticks::tick(
            &checked_config()?,
            &paths,
            events.as_deref(),
            store_query,
            query.as_deref(),
            json,
        )?,
        Command::Fame { limit, all, json } => ticks::fame(&checked_config()?, limit, all, json)?,
        Command::Ticks { limit, all, json } => {
            ticks::ticks_report(&checked_config()?, limit, all, json)?;
        }
        Command::External(argv) => plugin::dispatch(&checked_config()?, &argv)?,
    }
    Ok(())
}

const EMBED_CACHE_REPO: &str = "models--onnx-community--embeddinggemma-300m-ONNX";
const EMBED_CACHE_FILES: &[&str] = &[
    "config.json",
    "tokenizer.json",
    "tokenizer_config.json",
    "special_tokens_map.json",
    "onnx/model.onnx",
    "onnx/model.onnx_data",
];
const RERANK_CACHE_REPO: &str = "models--jinaai--jina-reranker-v1-turbo-en";
const RERANK_CACHE_FILES: &[&str] = &[
    "config.json",
    "tokenizer.json",
    "tokenizer_config.json",
    "special_tokens_map.json",
    "onnx/model.onnx",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelCacheState {
    Missing,
    Partial,
    Complete,
}

fn cmd_doctor(cfg: &Config, fetch_models: bool) -> Result<()> {
    fn line(label: &str, ok: bool, detail: &str) {
        println!("  [{}] {label}: {detail}", if ok { "ok" } else { "!!" });
    }

    println!("vagus doctor");
    let (vault_ok, vault_detail) = vault_health(&cfg.vault);
    line("vault", vault_ok, &vault_detail);

    let data_safe = storage_path_health(&cfg.data_dir, &cfg.vault);
    let cache_safe = storage_path_health(&cfg.cache_dir, &cfg.vault);
    line(
        "index outside vault",
        data_safe.is_ok(),
        &data_safe
            .as_ref()
            .map(|_| cfg.data_dir.display().to_string())
            .unwrap_or_else(|e| e.to_string()),
    );
    line(
        "model cache outside vault",
        cache_safe.is_ok(),
        &cache_safe
            .as_ref()
            .map(|_| cfg.cache_dir.display().to_string())
            .unwrap_or_else(|e| e.to_string()),
    );
    if let Err(e) = data_safe {
        return Err(Error::UnsafeDataDir(e));
    }

    let db = Db::open(&cfg.db_path())?;
    let model = db
        .meta_get("embed_model")?
        .unwrap_or_else(|| "(unset)".into());
    let dims = db
        .meta_get("embed_dims")?
        .unwrap_or_else(|| "(unset)".into());
    let id_ok = model == config::EMBED_MODEL && dims == config::EMBED_DIMS.to_string();
    line("embed identity", id_ok, &format!("{model} / {dims}"));
    let recipe = embed::DOC_RECIPE.identity();
    match index::recipe_change(&db)? {
        None => line("embed recipe", true, &recipe),
        Some(stored) => line(
            "embed recipe",
            false,
            &format!("index built by {stored}; this binary embeds {recipe} — run `vagus reindex`"),
        ),
    }

    let seg = lex::Lex::open(&cfg.tantivy_dir()).and_then(|lex| lex.segment_stats());
    let seg_detail = match &seg {
        Ok(stats) => format!(
            "{} ({} segments, {} docs, {} deleted)",
            cfg.tantivy_dir().display(),
            stats.segments,
            stats.docs,
            stats.deleted
        ),
        Err(e) => format!("{} ({e})", cfg.tantivy_dir().display()),
    };
    line("tantivy index", seg.is_ok(), &seg_detail);

    let mut fetch_errors = Vec::new();
    if fetch_models {
        if let Err(e) = cache_safe {
            fetch_errors.push(FetchError::Cache(e));
            line(
                "embedder model",
                false,
                "not fetched: model cache is inside the vault",
            );
            line(
                "reranker model",
                false,
                "not fetched: model cache is inside the vault",
            );
        } else {
            println!(
                "  fetching and validating models in {} (explicit network operation) …",
                cfg.cache_dir.display()
            );
            match validate_embedder(&cfg.cache_dir) {
                Ok(detail) => line("embedder model", true, &detail),
                Err(e) => {
                    line("embedder model", false, &e.to_string());
                    fetch_errors.push(FetchError::Embedder(e));
                }
            }
            match validate_reranker(&cfg.cache_dir) {
                Ok(detail) => line("reranker model", true, &detail),
                Err(e) => {
                    line("reranker model", false, &e.to_string());
                    fetch_errors.push(FetchError::Reranker(e));
                }
            }
        }
    } else {
        // Presence-only checks are deliberately pure filesystem reads. Never call fastembed model
        // constructors here: even a partial cache can make those constructors access the network.
        report_cache_state(
            "embedder model",
            &cfg.cache_dir,
            EMBED_CACHE_REPO,
            EMBED_CACHE_FILES,
            "~1.2 GB; downloads on first index/search",
            &line,
        );
        report_cache_state(
            "reranker model",
            &cfg.cache_dir,
            RERANK_CACHE_REPO,
            RERANK_CACHE_FILES,
            "~150 MB; downloads on first --rerank",
            &line,
        );
    }

    let files = db.count("SELECT count(*) FROM files")?;
    let chunks = db.count("SELECT count(*) FROM chunks")?;
    let embedded = db.count("SELECT count(*) FROM chunks WHERE embedding IS NOT NULL")?;
    line(
        "index counts",
        embedded == chunks,
        &format!("{files} files, {chunks} chunks, {embedded} embedded"),
    );
    // G5/ADR 0029: every chunk needs its BM25 doc. A killed pre-checkpoint run left whole notes
    // embedded but missing from tantivy while every other line read [ok].
    let running = index::run_in_progress(cfg);
    let in_flight = if running {
        " (an index run is in progress)"
    } else {
        ""
    };
    if let Ok(stats) = &seg {
        let docs = i64::from(stats.docs);
        let detail = if docs == chunks {
            format!("{docs} docs for {chunks} chunks")
        } else {
            format!(
                "{docs} docs for {chunks} chunks — {} out of step; run `vagus index` to repair{in_flight}",
                (chunks - docs).abs()
            )
        };
        line("full-text docs", docs == chunks, &detail);
    }
    let leftovers = index::leftovers(&db)?;
    let mut unfinished = Vec::new();
    if leftovers.rebuild_unfinished {
        unfinished.push("unfinished rebuild".to_string());
    }
    if leftovers.pending_files > 0 {
        unfinished.push(format!("{} uncommitted file(s)", leftovers.pending_files));
    }
    if leftovers.vectors_stale {
        unfinished.push("vector sidecar awaiting repack".to_string());
    }
    let checkpoint_detail = if unfinished.is_empty() {
        "no interrupted run".to_string()
    } else if running {
        format!("{}{in_flight}", unfinished.join(", "))
    } else {
        format!("{} — run `vagus index` to resume", unfinished.join(", "))
    };
    line(
        "index checkpoint",
        unfinished.is_empty(),
        &checkpoint_detail,
    );
    line(
        "ticks",
        true,
        &format!(
            "{} orphaned counter path(s), {} orphaned event(s) (notes moved/deleted outside vagus)",
            db.orphan_tick_count()?,
            db.orphan_tick_event_count()?
        ),
    );

    let vector_path = cfg.vector_path();
    let (vector_ok, vector_detail) = if vector_path.exists() {
        match vector::UsearchIndex::view(&vector_path, config::EMBED_DIMS) {
            Ok(index) => {
                let count = vector::VectorIndex::len(&index);
                (
                    count as i64 == embedded,
                    format!(
                        "{} ({count} vectors, {embedded} embedded)",
                        vector_path.display()
                    ),
                )
            }
            Err(e) => (
                false,
                format!("{} (open failed: {e})", vector_path.display()),
            ),
        }
    } else {
        (
            embedded == 0,
            format!(
                "{} (missing — rebuilds on next `vagus index`)",
                vector_path.display()
            ),
        )
    };
    line("vector index (usearch)", vector_ok, &vector_detail);

    if let Ok(stats) = &seg
        && (stats.segments >= 8 || (stats.docs > 0 && stats.deleted >= stats.docs))
    {
        println!(
            "\n  fragmented: {} segments, {} deleted docs — run `vagus compact`.",
            stats.segments, stats.deleted
        );
    }

    println!("\nindex size ({}):", cfg.data_dir.display());
    let sizes = dir_size_by_ext(&cfg.data_dir);
    let (mut total_files, mut total_bytes) = (0_u64, 0_u64);
    for (ext, (count, bytes)) in &sizes {
        println!("  {ext:<10} {count:>4} file(s)  {:>10}", human_size(*bytes));
        total_files += count;
        total_bytes += bytes;
    }
    println!(
        "  {:<10} {total_files:>4} file(s)  {:>10}",
        "total",
        human_size(total_bytes)
    );

    if !fetch_errors.is_empty() {
        return Err(Error::FetchModels(fetch_errors));
    }
    Ok(())
}

fn vault_health(vault: &Path) -> (bool, String) {
    match std::fs::symlink_metadata(vault) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (
            false,
            format!(
                "{} — missing; run `vagus init --icloud` (or plain `vagus init`)",
                vault.display()
            ),
        ),
        Err(e) => (false, format!("{} ({e})", vault.display())),
        Ok(meta) if meta.file_type().is_symlink() => {
            let target = std::fs::read_link(vault)
                .map(|path| path.display().to_string())
                .unwrap_or_else(|e| format!("unreadable target: {e}"));
            if vault.is_dir() {
                (true, format!("{} → {target}", vault.display()))
            } else {
                (
                    false,
                    format!("{} → {target} (broken or not a directory)", vault.display()),
                )
            }
        }
        Ok(meta) if !meta.is_dir() => (false, format!("{} is not a directory", vault.display())),
        Ok(_) => {
            let canonical = vault.canonicalize().unwrap_or_else(|_| vault.to_path_buf());
            if cfg!(target_os = "macos") && !init::is_icloud_path(&canonical) {
                (
                    true,
                    format!(
                        "{} (local only; `vagus init --icloud` enables device sync)",
                        vault.display()
                    ),
                )
            } else {
                (true, vault.display().to_string())
            }
        }
    }
}

fn storage_path_health(path: &Path, vault: &Path) -> std::result::Result<(), StorageError> {
    if path_safety::at_or_within(path, vault)? {
        return Err(StorageError::InsideVault {
            path: path.to_path_buf(),
            vault: vault.to_path_buf(),
        });
    }
    Ok(())
}

fn model_cache_state(
    cache_dir: &Path,
    repo: &str,
    required: &[&str],
) -> io::Result<ModelCacheState> {
    let repo_dir = cache_dir.join(repo);
    match std::fs::symlink_metadata(&repo_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ModelCacheState::Missing),
        Err(e) => return Err(e),
        Ok(meta) if !meta.is_dir() => return Ok(ModelCacheState::Partial),
        Ok(_) => {}
    }
    let snapshots = repo_dir.join("snapshots");
    let entries = match std::fs::read_dir(&snapshots) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ModelCacheState::Partial),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let mut complete = true;
        for relative in required {
            match std::fs::metadata(entry.path().join(relative)) {
                Ok(meta) if meta.is_file() && meta.len() > 0 => {}
                Ok(_) => complete = false,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => complete = false,
                Err(e) => return Err(e),
            }
        }
        if complete {
            return Ok(ModelCacheState::Complete);
        }
    }
    Ok(ModelCacheState::Partial)
}

fn report_cache_state(
    label: &str,
    cache_dir: &Path,
    repo: &str,
    required: &[&str],
    missing_detail: &str,
    line: &impl Fn(&str, bool, &str),
) {
    match model_cache_state(cache_dir, repo, required) {
        Ok(ModelCacheState::Complete) => line(
            label,
            true,
            "complete on disk (presence-only; plain doctor never loads/downloads models)",
        ),
        Ok(ModelCacheState::Missing) => line(
            label,
            true,
            &format!("not downloaded ({missing_detail}; use `vagus doctor --fetch-models`)"),
        ),
        Ok(ModelCacheState::Partial) => line(
            label,
            false,
            "partial cache; use `vagus doctor --fetch-models` to repair and validate it",
        ),
        Err(e) => line(label, false, &format!("cache inspection failed: {e}")),
    }
}

fn validate_embedder(cache_dir: &Path) -> std::result::Result<String, ModelError> {
    let mut embedder = embed::Embedder::new(cache_dir)?;
    let vector = embedder.embed_query("vagus doctor local model validation")?;
    if vector.len() != config::EMBED_DIMS || vector.iter().any(|value| !value.is_finite()) {
        return Err(ModelError::EmbedderValues {
            found: vector.len(),
        });
    }
    if model_cache_state(cache_dir, EMBED_CACHE_REPO, EMBED_CACHE_FILES)?
        != ModelCacheState::Complete
    {
        return Err(ModelError::IncompleteCache { model: "embedder" });
    }
    Ok(format!(
        "{} — downloaded, loaded, and verified at {} dims",
        config::EMBED_MODEL,
        vector.len()
    ))
}

fn validate_reranker(cache_dir: &Path) -> std::result::Result<String, ModelError> {
    let mut reranker = rerank::Reranker::new(cache_dir, 0)?;
    let scores = reranker.rerank(
        "vagus doctor local model validation",
        &["local model validation".to_string()],
    )?;
    if scores.len() != 1 || !scores[0].1.is_finite() {
        return Err(ModelError::RerankerScore);
    }
    if model_cache_state(cache_dir, RERANK_CACHE_REPO, RERANK_CACHE_FILES)?
        != ModelCacheState::Complete
    {
        return Err(ModelError::IncompleteCache { model: "reranker" });
    }
    Ok("jina-reranker-v1-turbo-en — downloaded, loaded, and verified".into())
}

/// Total file count + bytes per file extension under `root` (recursive).
fn dir_size_by_ext(root: &Path) -> BTreeMap<String, (u64, u64)> {
    let mut map: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for e in walkdir::WalkDir::new(root).into_iter().flatten() {
        if e.file_type().is_file() {
            let key = e
                .path()
                .extension()
                .and_then(|x| x.to_str())
                .map(|x| format!(".{x}"))
                .unwrap_or_else(|| "(no ext)".to_string());
            let size = e.metadata().map(|m| m.len()).unwrap_or(0);
            let entry = map.entry(key).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += size;
        }
    }
    map
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut b = bytes as f64;
    let mut i = 0;
    while b >= 1024.0 && i < UNITS.len() - 1 {
        b /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{b:.1} {}", UNITS[i])
    }
}

fn cmd_index(cfg: &Config) -> Result<()> {
    let stats = index::run(cfg, index::IndexMode::Incremental)?;
    println!(
        "index: {} new, {} changed, {} repaired, {} unchanged, {} removed",
        stats.new, stats.changed, stats.refreshed, stats.unchanged, stats.removed
    );
    Ok(())
}

fn cmd_reindex(cfg: &Config, since: Option<&util::SinceDuration>) -> Result<()> {
    let Some(spec) = since else {
        let stats = index::run(cfg, index::IndexMode::Full)?;
        println!(
            "reindex: {} new, {} changed, {} unchanged, {} removed",
            stats.new, stats.changed, stats.unchanged, stats.removed
        );
        return Ok(());
    };

    let cutoff = spec.cutoff();
    let stats = index::run(cfg, index::IndexMode::Since { cutoff })?;
    if stats.full_reindex {
        // A chunk-format mismatch cannot be repaired partially (G4), so the existing auto-reindex
        // upgrades the requested window to the mandatory full rebuild and says so on stderr.
        println!(
            "reindex (full): {} new, {} changed, {} unchanged, {} removed",
            stats.new, stats.changed, stats.unchanged, stats.removed
        );
    } else {
        println!(
            "reindex --since {spec}: {} selected of {}, {} refreshed, {} new, {} changed, {} unchanged, {} removed",
            stats.selected,
            stats.scanned,
            stats.refreshed,
            stats.new,
            stats.changed,
            stats.unchanged,
            stats.removed
        );
    }
    Ok(())
}

fn cmd_compact(cfg: &Config) -> Result<()> {
    let before = lex::Lex::open(&cfg.tantivy_dir())?.segment_stats()?;
    lex::Lex::open(&cfg.tantivy_dir())?.compact()?;
    let after = lex::Lex::open(&cfg.tantivy_dir())?.segment_stats()?;
    println!(
        "compacted: {} → {} segments, {} → {} deleted docs",
        before.segments, after.segments, before.deleted, after.deleted
    );
    Ok(())
}

fn cmd_status(cfg: &Config) -> Result<()> {
    let db = Db::open(&cfg.db_path())?;
    let files = db.count("SELECT count(*) FROM files")?;
    let chunks = db.count("SELECT count(*) FROM chunks")?;
    let embedded = db.count("SELECT count(*) FROM chunks WHERE embedding IS NOT NULL")?;
    let vault_ok = if cfg.vault.exists() { "ok" } else { "MISSING" };

    println!("vagus");
    println!("  vault       : {} [{}]", cfg.vault.display(), vault_ok);
    println!("  data dir    : {}", cfg.data_dir.display());
    println!("  model cache : {}", cfg.cache_dir.display());
    println!("  db          : {}", cfg.db_path().display());
    println!("  tantivy     : {}", cfg.tantivy_dir().display());
    let vpath = cfg.vector_path();
    let vsize = std::fs::metadata(&vpath)
        .map(|m| human_size(m.len()))
        .unwrap_or_else(|_| "missing".into());
    println!("  vectors     : {} [{}]", vpath.display(), vsize);
    println!(
        "  embed model : {} ({} dims)",
        config::EMBED_MODEL,
        config::EMBED_DIMS
    );
    println!("  files       : {files}");
    println!("  chunks      : {chunks} ({embedded} embedded)");
    let tick_notes = db.count("SELECT count(*) FROM ticks")?;
    let tick_total = db.count("SELECT COALESCE(SUM(count),0) FROM ticks")?;
    let tick_runs = db.count("SELECT count(*) FROM tick_runs")?;
    let tick_events = db.count("SELECT count(*) FROM tick_events")?;
    println!(
        "  ticks       : {tick_notes} notes / {tick_total} total / {tick_runs} provenance runs / {tick_events} events"
    );
    println!();
    println!("New here? `vagus tutorial` walks through capture → search → file.");
    Ok(())
}

fn cmd_tutorial(cfg: &Config) {
    let vault = cfg.vault.display();
    println!(
        r#"vagus — your PARA second brain   (vault: {vault})

SETUP — once:
  vagus init                          create the vault with the PARA folders
  vagus init --icloud                 use iCloud Drive and symlink the friendly vault path
  vagus doctor                        network-free health check (--fetch-models is explicit)

CAPTURE — zero ceremony:
  vim ~/brain/00-Inbox/my-idea.md     just write Markdown; no frontmatter needed
  vagus add-note "My idea"            create the note + open it in $EDITOR, then index
  vagus index                         index anything you dropped in by hand

FIND:
  vagus search "that thing about X"   hybrid: keywords + meaning
  vagus search "..." --mode bm25      keyword-only   (--mode vec = semantic-only)
  vagus search "..." --rerank         sharper ordering via a local cross-encoder (no cloud)
  vagus search "..." --smart          local query expansion + HyDE + rerank (offline, no agent)

FILE into PARA — the periodic "organize" pass:
  vagus inbox                         see what's waiting in 00-Inbox
  vagus file 00-Inbox/<note>.md --suggest             where might it go? (--thought-process = why)
  vagus file 00-Inbox/<note>.md --to "30-Resources/Coffee"
  (agent skill: /vagus-process-inbox in Claude Code; the vagus-process-inbox skill in Codex)

PARA — file by how ACTIONABLE it is (first match wins):
  10-Projects   a goal with an end + deadline       ("Launch v2")
  20-Areas      an ongoing responsibility/standard  ("Health", "Finances")
  30-Resources  a topic of interest, no obligation  ("Coffee", "Rust")
  40-Archive    done / inactive — archive, never delete
  00-Inbox      staging only — process it toward empty

Notes are searchable the moment they're indexed, even before you file them.

Agent skills (Claude Code / Codex):  vagus skills install [--agent claude|codex]"#
    );
}

#[cfg(test)]
mod doctor_tests {
    use super::*;
    use crate::util::testdir::TempDir;

    fn cache_snapshot(root: &Path, repo: &str, files: &[&str]) {
        let snapshot = root.join(repo).join("snapshots/revision");
        for relative in files {
            let path = snapshot.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"present").unwrap();
        }
    }

    #[test]
    fn cache_state_distinguishes_missing_partial_and_complete() {
        let dir = TempDir::new("doctor-model-cache");
        assert_eq!(
            model_cache_state(dir.path(), EMBED_CACHE_REPO, EMBED_CACHE_FILES).unwrap(),
            ModelCacheState::Missing
        );
        std::fs::create_dir_all(dir.path().join(EMBED_CACHE_REPO)).unwrap();
        assert_eq!(
            model_cache_state(dir.path(), EMBED_CACHE_REPO, EMBED_CACHE_FILES).unwrap(),
            ModelCacheState::Partial
        );
        cache_snapshot(dir.path(), EMBED_CACHE_REPO, EMBED_CACHE_FILES);
        assert_eq!(
            model_cache_state(dir.path(), EMBED_CACHE_REPO, EMBED_CACHE_FILES).unwrap(),
            ModelCacheState::Complete
        );
        std::fs::write(
            dir.path()
                .join(EMBED_CACHE_REPO)
                .join("snapshots/revision/onnx/model.onnx"),
            [],
        )
        .unwrap();
        assert_eq!(
            model_cache_state(dir.path(), EMBED_CACHE_REPO, EMBED_CACHE_FILES).unwrap(),
            ModelCacheState::Partial
        );
    }

    #[test]
    fn regular_file_is_not_a_healthy_vault() {
        let dir = TempDir::new("doctor-vault-file");
        let vault = dir.path().join("brain");
        std::fs::write(&vault, "not a directory").unwrap();
        let (ok, detail) = vault_health(&vault);
        assert!(!ok);
        assert!(detail.contains("not a directory"));
    }
}

#[cfg(test)]
mod eval_cli_tests {
    use super::*;

    #[test]
    fn eval_k_is_bounded_during_cli_parsing() {
        assert!(Cli::try_parse_from(["vagus", "eval", "labels.jsonl", "--k", "0"]).is_err());
        assert!(Cli::try_parse_from(["vagus", "eval", "labels.jsonl", "--k", "1001"]).is_err());
        let cli = Cli::try_parse_from([
            "vagus",
            "eval",
            "labels.jsonl",
            "--k",
            "20",
            "--mode",
            "vec",
            "--exact",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Eval(eval::EvalArgs {
                k: 20,
                mode: search::Mode::Vec,
                exact: true,
                json: true,
                ..
            })
        ));
    }

    #[test]
    fn since_validation_is_shared_by_every_applicable_subcommand() {
        for valid in ["10h", "5d", "3m", "1y", "30min", "2w", "7"] {
            assert!(
                Cli::try_parse_from(["vagus", "reindex", "--since", valid]).is_ok(),
                "reindex rejected {valid}"
            );
            assert!(
                Cli::try_parse_from(["vagus", "search", "query", "--since", valid]).is_ok(),
                "search rejected {valid}"
            );
            assert!(
                Cli::try_parse_from(["vagus", "inbox", "--since", valid]).is_ok(),
                "inbox rejected {valid}"
            );
        }
        assert!(Cli::try_parse_from(["vagus", "search", "query", "--since=3m"]).is_ok());

        for invalid in ["", "-1d", "1.5d", "10 d", "10x", "10é"] {
            assert!(
                Cli::try_parse_from(["vagus", "reindex", "--since", invalid]).is_err(),
                "reindex accepted {invalid:?}"
            );
            assert!(
                Cli::try_parse_from(["vagus", "search", "query", "--since", invalid]).is_err(),
                "search accepted {invalid:?}"
            );
            assert!(
                Cli::try_parse_from(["vagus", "inbox", "--since", invalid]).is_err(),
                "inbox accepted {invalid:?}"
            );
        }
    }

    #[test]
    fn relevance_floor_is_finite_and_bounded_during_cli_parsing() {
        for invalid in ["-0.1", "1.1", "NaN", "inf", "nope"] {
            assert!(
                Cli::try_parse_from(["vagus", "search", "query", "--min-relevance", invalid])
                    .is_err(),
                "accepted {invalid}"
            );
        }
        let cli =
            Cli::try_parse_from(["vagus", "search", "query", "--min-relevance", "0.3"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Search(search::SearchArgs {
                min_relevance: Some(value),
                ..
            }) if value == 0.3
        ));
    }

    #[test]
    fn rerank_context_is_bounded_during_cli_parsing() {
        assert!(
            Cli::try_parse_from(["vagus", "search", "query", "--rerank-context", "3"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["vagus", "eval", "labels.jsonl", "--rerank-context", "3"])
                .is_err()
        );
        let cli = Cli::try_parse_from([
            "vagus",
            "search",
            "query",
            "--rerank",
            "--rerank-context",
            "2",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Search(search::SearchArgs {
                rerank: true,
                rerank_context: 2,
                ..
            })
        ));
    }

    #[test]
    fn presentation_provenance_commands_parse_only_explicit_flags() {
        let search =
            Cli::try_parse_from(["vagus", "search", "query", "--tick-provenance"]).unwrap();
        assert!(matches!(
            search.command,
            Command::Search(search::SearchArgs {
                tick_provenance: true,
                ..
            })
        ));

        let tick = Cli::try_parse_from([
            "vagus",
            "tick",
            "a.md",
            "--events",
            "{}",
            "--query",
            "private",
            "--store-query",
        ])
        .unwrap();
        assert!(matches!(
            tick.command,
            Command::Tick {
                events: Some(_),
                store_query: true,
                query: Some(_),
                ..
            }
        ));

        let report =
            Cli::try_parse_from(["vagus", "ticks", "--limit", "7", "--all", "--json"]).unwrap();
        assert!(matches!(
            report.command,
            Command::Ticks {
                limit: 7,
                all: true,
                json: true
            }
        ));
    }

    #[test]
    fn eval_gate_requires_two_reports_and_accepts_json_flag() {
        assert!(Cli::try_parse_from(["vagus", "eval-gate", "baseline.json"]).is_err());
        let cli = Cli::try_parse_from([
            "vagus",
            "eval-gate",
            "baseline.json",
            "candidate.json",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::EvalGate {
                baseline,
                candidate,
                json: true,
            } if baseline.as_path() == Path::new("baseline.json")
                && candidate.as_path() == Path::new("candidate.json")
        ));
    }
}
