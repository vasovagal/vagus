use std::collections::HashMap;
use std::io::IsTerminal;
use std::num::{ParseFloatError, ParseIntError};
#[cfg(feature = "generate")]
use std::thread::JoinHandle;
use std::time::Instant;

use clap::ValueEnum;
use serde::Serialize;
use thiserror::Error;

use crate::config::Config;
use crate::db::{self, ChunkText, Db};
use crate::embed::{self, Embedder};
use crate::index;
use crate::lex::{self, Lex};
use crate::provenance::{
    FUSION_CANDIDATE_POOL, HitRankProvenance, Invalid, MAX_PROVENANCE_LIMIT, RESULT_POLICY,
    SCHEMA_VERSION, SearchRunProvenance,
};
use crate::rerank::{self, Reranker, sigmoid};
#[cfg(feature = "generate")]
use crate::rewrite;
use crate::scope::Scope;
use crate::util::{FingerprintError, SinceDuration};
use crate::vector::{self, VectorIndex};

#[derive(Debug, Error)]
pub enum Error {
    #[error("index lacks {key} provenance; run vagus reindex")]
    UnpinnedIndex { key: &'static str },
    #[error("index embed_dims provenance is invalid; run vagus reindex")]
    InvalidDims(#[source] ParseIntError),
    #[error("missing internal fusion rank for tick provenance")]
    NoFusionRank,
    #[error("--rerank-context requires --rerank or --smart")]
    ContextWithoutRerank,
    #[error(
        "--tick-provenance requires --json --full --rerank --exact with note-level hybrid search, limit 1..={MAX_PROVENANCE_LIMIT}, and no smart/filter/score/relevance floor"
    )]
    ProvenanceFlags,
    #[error("--relevance/--min-relevance require --mode hybrid or --mode vec")]
    RelevanceNeedsCosine,
    #[error(
        "--relevance/--min-relevance are unavailable with --smart because multi-query fusion does not retain original-query cosine; use --rerank"
    )]
    RelevanceWithSmart,
    #[error("index changed during provenance search; discard the run and retry")]
    IndexChanged,
    #[error(transparent)]
    Index(#[from] index::Error),
    #[error(transparent)]
    Provenance(#[from] Invalid),
    #[error(transparent)]
    Fingerprint(#[from] FingerprintError),
    #[error(transparent)]
    Db(#[from] db::Error),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Lex(#[from] lex::Error),
    #[error(transparent)]
    Embed(#[from] embed::Error),
    #[error(transparent)]
    Vector(#[from] vector::Error),
    #[error(transparent)]
    Rerank(#[from] rerank::Error),
    #[cfg(feature = "generate")]
    #[error(transparent)]
    Rewrite(#[from] rewrite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl Error {
    pub fn interrupted(&self) -> Option<&index::Interrupted> {
        match self {
            Self::Index(error) => error.interrupted(),
            #[cfg(feature = "generate")]
            Self::Rewrite(_) => None,
            Self::UnpinnedIndex { .. }
            | Self::InvalidDims(_)
            | Self::NoFusionRank
            | Self::ContextWithoutRerank
            | Self::ProvenanceFlags
            | Self::RelevanceNeedsCosine
            | Self::RelevanceWithSmart
            | Self::IndexChanged
            | Self::Provenance(_)
            | Self::Fingerprint(_)
            | Self::Db(_)
            | Self::Sqlite(_)
            | Self::Lex(_)
            | Self::Embed(_)
            | Self::Vector(_)
            | Self::Rerank(_)
            | Self::Json(_) => None,
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
pub enum UnitIntervalError {
    #[error("`{raw}` is not a number")]
    NotANumber {
        raw: String,
        source: ParseFloatError,
    },
    #[error("must be a finite number in 0.0..=1.0 (got {raw})")]
    OutOfRange { raw: String },
}

fn unit_interval(raw: &str) -> std::result::Result<f32, UnitIntervalError> {
    let value: f32 = raw
        .parse()
        .map_err(|source| UnitIntervalError::NotANumber {
            raw: raw.to_owned(),
            source,
        })?;
    if value.is_finite() && (0.0..=1.0).contains(&value) {
        Ok(value)
    } else {
        Err(UnitIntervalError::OutOfRange {
            raw: raw.to_owned(),
        })
    }
}

#[derive(clap::Args)]
pub struct SearchArgs {
    /// The query text.
    pub query: String,
    /// Which retriever(s) to use.
    #[arg(long, value_enum, default_value_t = Mode::Hybrid)]
    pub mode: Mode,
    /// Emit machine-readable JSON (stable shape unless explicit --tick-provenance wraps it).
    #[arg(long)]
    pub json: bool,
    /// Emit a versioned `{run,hits}` wrapper with truthful fused/source/rerank/final ranks for
    /// presentation ticks. Requires the exact+reranked full-body tier-2 pipeline (ADR 0021/G25).
    #[arg(long)]
    pub tick_provenance: bool,
    /// Max results: distinct notes by default; individual chunks with --chunks.
    #[arg(long, default_value_t = 10)]
    pub limit: usize,
    /// Skip the automatic incremental index refresh before searching.
    #[arg(long)]
    pub no_index: bool,
    /// Show full detail: full vault path, full heading breadcrumb, and the full snippet (the
    /// pre-compaction layout — no width truncation, no same-note grouping).
    #[arg(long, short = 'l')]
    pub verbose: bool,
    /// Show results from every context, ignoring any inherited .vagus exclusion rules.
    #[arg(long)]
    pub all: bool,
    /// Reorder results with the in-core cross-encoder reranker (tier-1; loads a ~150MB model on
    /// first use). Re-scores a deeper candidate pool against full chunk bodies. RRF is untouched.
    #[arg(long)]
    pub rerank: bool,
    /// Give the reranker up to N adjacent chunks on each side of the matched chunk (0-2).
    /// Search results still return only the matched chunk body. Requires --rerank or --smart.
    #[arg(long, default_value_t = 0, value_parser = rerank::parse_context_radius)]
    pub rerank_context: usize,
    /// Include each hit's full chunk body in the output (the `--json` skill path consumes this;
    /// human output prints the untruncated body). Default output is unchanged.
    #[arg(long)]
    pub full: bool,
    /// Drop hits scoring below this percent of the top hit (relative-to-top; mode-dependent feel).
    #[arg(long)]
    pub min_score: Option<f32>,
    /// Show each hit's bounded semantic relevance: finite EmbeddingGemma cosine clamped to
    /// [0,1]. A heuristic, not a probability; JSON names the policy. Opt-in so default
    /// human/JSON output stays stable. Unsupported with --mode bm25 or --smart, which has no
    /// retained original-query cosine.
    #[arg(long)]
    pub relevance: bool,
    /// Drop hits below this bounded semantic relevance floor (0.0..=1.0); implies --relevance.
    /// A positive floor drops hits without an original-query cosine and disables adaptive tidy.
    #[arg(long, value_parser = unit_interval)]
    pub min_relevance: Option<f32>,
    /// Tier-1 "smart" search: a local model expands the query (lex/vec/HyDE variants), each is
    /// retrieved and fused, then reranked. Offline, no coding agent. Implies --rerank. Requires the
    /// `generate` build feature (falls back to --rerank if absent).
    #[arg(long)]
    pub smart: bool,
    /// Keep only notes created within this window (e.g. `10h`, `5d`, `3m`, or `1y`). Uses the
    /// frontmatter `created` time, falling back to file mtime for notes without it (ADR 0017).
    /// A post-rank filter — ranking (RRF) is unchanged.
    #[arg(long, value_name = "DURATION")]
    pub since: Option<SinceDuration>,
    /// Keep only notes whose frontmatter `source` matches (case-insensitive). Notes without a
    /// `source` are excluded when this is set (ADR 0017). A post-rank filter — RRF is unchanged.
    #[arg(long, value_name = "STR")]
    pub source: Option<String>,
    /// Print a per-stage timing breakdown to stderr (rewrite/embed/rerank load + compute, fuse,
    /// total). Diagnostic for `--smart`/`--rerank`; stdout and the `--json` shape are unchanged.
    #[arg(long)]
    pub timings: bool,
    /// Force exact brute-force semantic search in every mode instead of usearch HNSW (ADR 0019).
    /// Exact is already automatic below 10k embedded chunks; this is the large-corpus oracle.
    #[arg(long)]
    pub exact: bool,
    /// Return individual chunk hits instead of one best-chunk hit per note; --limit then counts
    /// chunks (the pre-0.7 behavior — ADR 0020).
    #[arg(long)]
    pub chunks: bool,
    /// Fill up to --limit by disabling the adaptive low-signal RRF-tail cutoff. Only affects
    /// plain hybrid note results; ranking and scores are unchanged (ADR 0023).
    #[arg(long)]
    pub exhaustive: bool,
}

#[derive(Clone, Copy)]
pub struct Query<'a> {
    pub text: &'a str,
    pub mode: Mode,
    pub limit: usize,
    pub scope: &'a Scope,
    pub full: bool,
    pub rerank: bool,
    pub rerank_context: usize,
    pub since: Option<i64>,
    pub source: Option<&'a str>,
    pub exact: bool,
    pub timings: bool,
    pub chunks: bool,
    pub score_floor: bool,
}

impl<'a> Query<'a> {
    pub fn new(text: &'a str, mode: Mode, limit: usize, scope: &'a Scope) -> Self {
        Self {
            text,
            mode,
            limit,
            scope,
            full: false,
            rerank: false,
            rerank_context: 0,
            since: None,
            source: None,
            exact: false,
            timings: false,
            chunks: false,
            score_floor: false,
        }
    }
}

pub struct Answer {
    pub hits: Vec<Hit>,
    elided: usize,
    meta: QueryMeta,
}

const RRF_K: f32 = 60.0;
// An experiment must report another id.
pub const FUSION_POLICY: &str = "rrf_k60";

fn fusion_supports_adaptive_tidy(policy: &str) -> bool {
    policy == "rrf_k60"
}

// Deliberately conservative: a cliff must leave a real head and tail and stand out from this list's
// other gaps.
const TIDY_MIN_SIDE: usize = 3;
// Protects a strong hit that only one retriever found.
const TIDY_PROTECTED_CHANNEL_RANK: usize = 3;
const TIDY_MIN_LOG_DROP: f64 = 0.105_360_515_657_826_3; // ln(10/9): at least a 10% score ratio gap
const TIDY_MAD_SCALE: f64 = 1.4826; // normal-consistent median absolute deviation
const TIDY_OUTLIER_SIGMA: f64 = 3.0;

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[mid - 1] + values[mid]) / 2.0
    } else {
        values[mid]
    }
}

// Invalid, short or smooth input keeps everything.
fn tidy_rrf_prefix_len(scores: &[f32], protected_through: usize) -> usize {
    let n = scores.len();
    if n < TIDY_MIN_SIDE * 2 {
        return n;
    }

    let mut gaps = Vec::with_capacity(n - 1);
    for pair in scores.windows(2) {
        let (a, b) = (pair[0] as f64, pair[1] as f64);
        if !a.is_finite() || !b.is_finite() || a <= 0.0 || b <= 0.0 || b > a {
            return n;
        }
        let gap = (a / b).ln();
        if !gap.is_finite() {
            return n;
        }
        gaps.push(gap);
    }

    let mut ordered = gaps.clone();
    let center = median(&mut ordered);
    let mut deviations: Vec<f64> = gaps.iter().map(|g| (g - center).abs()).collect();
    let mad = median(&mut deviations);
    let threshold = TIDY_MIN_LOG_DROP.max(center + TIDY_OUTLIER_SIGMA * TIDY_MAD_SCALE * mad);

    // On a tie the later cliff wins, which keeps more.
    let mut best: Option<(usize, f64)> = None;
    for (i, &gap) in gaps.iter().enumerate() {
        let keep = i + 1;
        if keep < TIDY_MIN_SIDE || n - keep < TIDY_MIN_SIDE {
            continue;
        }
        if best.is_none_or(|(_, best_gap)| gap >= best_gap) {
            best = Some((keep, gap));
        }
    }
    match best {
        Some((keep, gap)) if gap > threshold && protected_through <= keep => keep,
        _ => n,
    }
}

pub(crate) const RERANK_POOL_MIN: usize = 30;

// The forward pass dominates `--rerank`, and only `limit` notes survive.
const RERANK_CAP_PER_LIMIT: usize = 2;

// With a score floor the whole pool is scored: raw RRF scores in the tail would all fall below
// sigmoid scores in the head.
pub(crate) fn rerank_cap(limit: usize, pool_len: usize, score_floor: bool) -> usize {
    if score_floor {
        pool_len
    } else {
        (limit * RERANK_CAP_PER_LIMIT).max(16).min(pool_len)
    }
}

#[derive(Default)]
struct SmartTimings {
    rewrite_load_ms: f64,
    rewrite_decode_ms: f64,
    embed_load_ms: f64,
    retrieval_ms: f64,
    fuse_ms: f64,
    rerank_load_ms: f64,
    rerank_ms: f64,
    total_ms: f64,
}

impl SmartTimings {
    fn print(&self, label: &str) {
        eprintln!("vagus --timings ({label}):");
        let rows: [(&str, f64); 7] = [
            ("rewrite_load", self.rewrite_load_ms),
            ("rewrite_decode", self.rewrite_decode_ms),
            ("embed_load", self.embed_load_ms),
            ("retrieval", self.retrieval_ms),
            ("fuse", self.fuse_ms),
            ("rerank_load", self.rerank_load_ms),
            ("rerank", self.rerank_ms),
        ];
        for (name, ms) in rows {
            if ms > 0.0 {
                eprintln!("  {name:<15} {ms:>9.1} ms");
            }
        }
        eprintln!("  {:<15} {:>9.1} ms", "total", self.total_ms);
    }
}

fn ms_since(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Mode {
    /// BM25 + semantic, fused with RRF.
    Hybrid,
    /// Full-text (BM25) only.
    Bm25,
    /// Semantic (embeddings) only.
    Vec,
}

impl Mode {
    pub fn reads_vectors(self) -> bool {
        match self {
            Self::Hybrid | Self::Vec => true,
            Self::Bm25 => false,
        }
    }

    fn is_fused(self) -> bool {
        match self {
            Self::Hybrid => true,
            Self::Bm25 | Self::Vec => false,
        }
    }
}

#[derive(Serialize, Clone)]
pub struct Hit {
    pub chunk_id: String,
    pub path: String,
    pub heading: String,
    pub score: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relevance: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relevance_policy: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rrf: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cosine: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bm25: Option<f32>,
    // Never serialized: this would widen the stable JSON shape.
    #[serde(skip)]
    bm25_rank: Option<usize>,
    #[serde(skip)]
    cosine_rank: Option<usize>,
    // Serialized only under `--tick-provenance`.
    #[serde(skip)]
    fusion_rank: Option<usize>,
    #[serde(skip)]
    rerank_rank: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rerank: Option<f32>,
    pub snippet: String,
    // Left out unless asked for, so that the default JSON stays byte-identical.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub siblings: Option<usize>,
}

fn source_champion_through(hits: &[Hit]) -> usize {
    hits.iter()
        .rposition(|h| {
            h.bm25_rank
                .is_some_and(|r| r <= TIDY_PROTECTED_CHANNEL_RANK)
                || h.cosine_rank
                    .is_some_and(|r| r <= TIDY_PROTECTED_CHANNEL_RANK)
        })
        .map_or(0, |i| i + 1)
}

struct Scored {
    id: String,
    score: f32,
    rrf: Option<f32>,
    cosine: Option<f32>,
    bm25: Option<f32>,
    bm25_rank: Option<usize>,
    cosine_rank: Option<usize>,
    fusion_rank: Option<usize>,
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct QueryMeta {
    pub source_limit: usize,
    pub fusion_limit: usize,
    pub candidate_pool: usize,
    pub rerank_cap: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProvenanceIndexSnapshot {
    corpus_sha256: String,
    indexed_files: usize,
    indexed_chunks: usize,
    embedded_chunks: usize,
    embed_model: String,
    embed_dims: usize,
    chunk_version: String,
    tantivy_version: String,
}

fn provenance_index_snapshot(cfg: &Config) -> Result<ProvenanceIndexSnapshot> {
    let db = Db::open(&cfg.db_path())?;
    // One read transaction, so that a concurrent index run can't mix generations.
    let tx = db.conn.unchecked_transaction()?;
    let files = db.existing_files()?;
    let snapshot = ProvenanceIndexSnapshot {
        corpus_sha256: crate::util::corpus_fingerprint(&files),
        indexed_files: files.len(),
        indexed_chunks: db.count("SELECT count(*) FROM chunks")? as usize,
        embedded_chunks: db.count("SELECT count(*) FROM chunks WHERE embedding IS NOT NULL")?
            as usize,
        embed_model: db
            .meta_get("embed_model")?
            .ok_or(Error::UnpinnedIndex { key: "embed_model" })?,
        embed_dims: db
            .meta_get("embed_dims")?
            .ok_or(Error::UnpinnedIndex { key: "embed_dims" })?
            .parse()
            .map_err(Error::InvalidDims)?,
        chunk_version: db.meta_get("chunk_version")?.ok_or(Error::UnpinnedIndex {
            key: "chunk_version",
        })?,
        tantivy_version: db
            .meta_get("tantivy_version")?
            .ok_or(Error::UnpinnedIndex {
                key: "tantivy_version",
            })?,
    };
    tx.commit()?;
    Ok(snapshot)
}

#[derive(Serialize)]
struct ProvenanceHit<'a> {
    #[serde(flatten)]
    hit: &'a Hit,
    provenance: HitRankProvenance,
}

#[derive(Serialize)]
struct ProvenanceResponse<'a> {
    run: SearchRunProvenance,
    hits: Vec<ProvenanceHit<'a>>,
}

fn emit_tick_provenance(
    answer: &Answer,
    args: &SearchArgs,
    scope: &Scope,
    snapshot: ProvenanceIndexSnapshot,
    index_refresh_succeeded: bool,
    binary_sha256: String,
) -> Result<()> {
    let Answer { hits, elided, meta } = answer;
    let mut run = SearchRunProvenance {
        schema_version: SCHEMA_VERSION,
        pipeline_id: String::new(),
        binary_version: env!("CARGO_PKG_VERSION").to_owned(),
        binary_sha256,
        corpus_sha256: snapshot.corpus_sha256,
        indexed_files: snapshot.indexed_files,
        indexed_chunks: snapshot.indexed_chunks,
        embedded_chunks: snapshot.embedded_chunks,
        embed_model: snapshot.embed_model,
        embed_dims: snapshot.embed_dims,
        chunk_version: snapshot.chunk_version,
        tantivy_version: snapshot.tantivy_version,
        fusion_policy: FUSION_POLICY.to_owned(),
        fusion_candidate_pool: FUSION_CANDIDATE_POOL.to_owned(),
        vector_backend: "exact".to_owned(),
        exact_requested: true,
        automatic_exact_cutoff: vector::EXACT_SCAN_CUTOFF,
        rerank_model: rerank::MODEL_ID.to_owned(),
        rerank_policy: rerank::policy_id(args.rerank_context)?,
        relevance_policy: crate::relevance::POLICY.to_owned(),
        source_limit: meta.source_limit,
        fusion_limit: meta.fusion_limit,
        candidate_pool: meta.candidate_pool,
        rerank_cap: meta.rerank_cap,
        limit: args.limit,
        returned: hits.len(),
        full_body: true,
        note_level: true,
        metadata_filters: args.since.is_some() || args.source.is_some(),
        cwd_scope: !args.all,
        scope_policy: scope.policy_id(),
        scope_elided: *elided,
        index_refresh_requested: !args.no_index,
        index_refresh_succeeded,
        result_policy: RESULT_POLICY.to_owned(),
    };
    run.set_pipeline_id();
    run.validate()?;

    let mut wrapped = Vec::with_capacity(hits.len());
    for (i, hit) in hits.iter().enumerate() {
        let mut provenance = HitRankProvenance {
            event_id: String::new(),
            fusion_rank: hit.fusion_rank.ok_or(Error::NoFusionRank)?,
            bm25_rank: hit.bm25_rank,
            cosine_rank: hit.cosine_rank,
            rerank_rank: hit.rerank_rank,
            final_rank: i + 1,
            rerank_scored: hit.rerank_rank.is_some(),
        };
        provenance.bind_to(&run, &hit.path);
        provenance.validate_for_path(&run, &hit.path)?;
        wrapped.push(ProvenanceHit { hit, provenance });
    }
    let response = ProvenanceResponse { run, hits: wrapped };
    // Compact because an agent reads this on every search.
    println!("{}", serde_json::to_string(&response)?);
    Ok(())
}

fn snippet(body: &str, n: usize) -> String {
    let one_line = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() > n {
        let cut: String = one_line.chars().take(n).collect();
        format!("{cut}…")
    } else {
        one_line
    }
}

fn rel(score: f32, top: f32) -> i32 {
    (100.0 * score / top.max(f32::EPSILON))
        .round()
        .clamp(0.0, 100.0) as i32
}

fn relevance_pct(hit: &Hit, top: f32) -> (i32, bool) {
    match hit.relevance {
        Some(value) => ((100.0 * value).round().clamp(0.0, 100.0) as i32, true),
        None => (rel(hit.score, top), false),
    }
}

// A hit with no cosine passes only a floor of zero.
fn passes_min_relevance(hit: &Hit, floor: f32) -> bool {
    hit.relevance.is_some_and(|value| value >= floor) || floor == 0.0
}

// Drops a key whose chunk is gone.
fn vec_topk(
    vindex: &dyn VectorIndex,
    db: &Db,
    qv: &[f32],
    limit: usize,
) -> Result<Vec<(String, f32)>> {
    let hits = vindex.search(qv, limit)?;
    let keys: Vec<u64> = hits.iter().map(|(k, _)| *k).collect();
    let map = db.chunk_ids_for_keys(&keys)?;
    Ok(hits
        .into_iter()
        .filter_map(|(k, cos)| map.get(&k).map(|id| (id.clone(), cos)))
        .collect())
}

fn vec_search(
    cfg: &Config,
    db: &Db,
    query: &str,
    limit: usize,
    exact: bool,
) -> Result<Vec<(String, f32)>> {
    let mut emb = Embedder::new(&cfg.cache_dir)?;
    let qv = emb.embed_query(query)?;
    let vindex = vector::open_for_search(cfg, db, exact)?;
    vec_topk(vindex.as_ref(), db, &qv, limit)
}

fn rrf(lists: &[Vec<String>], limit: usize) -> Vec<(String, f32)> {
    let mut score: HashMap<String, f32> = HashMap::new();
    for list in lists {
        for (i, id) in list.iter().enumerate() {
            *score.entry(id.clone()).or_insert(0.0) += 1.0 / (RRF_K + (i as f32 + 1.0));
        }
    }
    let mut fused: Vec<(String, f32)> = score.into_iter().collect();
    // Equal sums are common and HashMap order is random, so the chunk id breaks ties.
    fused.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    fused.truncate(limit);
    fused
}

fn hydrate(db: &Db, ranked: Vec<Scored>, keep_body: bool) -> Result<Vec<Hit>> {
    let mut hits = Vec::new();
    for s in ranked {
        if let Some(ChunkText {
            path,
            heading,
            body,
        }) = db.chunk_row(&s.id)?
        {
            let (created, source) = db.chunk_filter_fields(&s.id)?.unwrap_or((None, None));
            let snippet = snippet(&body, 200);
            hits.push(Hit {
                chunk_id: s.id,
                path,
                heading,
                score: s.score,
                relevance: crate::relevance::from_cosine(s.cosine),
                relevance_policy: None,
                rrf: s.rrf,
                cosine: s.cosine,
                bm25: s.bm25,
                bm25_rank: s.bm25_rank,
                cosine_rank: s.cosine_rank,
                fusion_rank: s.fusion_rank,
                rerank_rank: None,
                rerank: None,
                snippet,
                body: keep_body.then_some(body),
                created,
                source,
                siblings: None,
            });
        }
    }
    Ok(hits)
}

fn rerank_documents(
    db: &Db,
    reranker: &Reranker,
    query: &str,
    hits: &[Hit],
) -> Result<Vec<String>> {
    if reranker.context_radius() == 0 {
        return Ok(hits
            .iter()
            .map(|hit| hit.body.clone().unwrap_or_default())
            .collect());
    }

    let mut documents = Vec::with_capacity(hits.len());
    for hit in hits {
        let center_body = hit.body.as_deref().unwrap_or_default();
        let window = db.chunk_window(&hit.path, &hit.chunk_id, reranker.context_radius())?;
        let Some(center_index) = window.iter().position(|chunk| chunk.id == hit.chunk_id) else {
            // Another process can replace the row between the two reads.
            documents.push(reranker.prepare_context(query, center_body, &[], &[])?);
            continue;
        };
        let before: Vec<&str> = window[..center_index]
            .iter()
            .map(|chunk| chunk.body.as_str())
            .collect();
        let after: Vec<&str> = window[center_index + 1..]
            .iter()
            .map(|chunk| chunk.body.as_str())
            .collect();
        documents.push(reranker.prepare_context(
            query,
            &window[center_index].body,
            &before,
            &after,
        )?);
    }
    Ok(documents)
}

pub fn query(cfg: &Config, query: &Query<'_>) -> Result<Answer> {
    let Query {
        text: q,
        mode,
        limit,
        scope,
        full,
        rerank,
        rerank_context,
        since,
        source,
        exact,
        timings,
        chunks,
        score_floor,
    } = *query;
    let t_total = Instant::now();
    let mut t = SmartTimings::default();
    let db = Db::open(&cfg.db_path())?;
    // Reranking, filters and note dedup all shrink the pool, so it starts deeper.
    let pool = if rerank || since.is_some() || source.is_some() || !chunks {
        (limit * 4).max(RERANK_POOL_MIN)
    } else {
        limit
    };
    let source_limit = if mode.is_fused() {
        (pool * 3).max(30)
    } else {
        pool
    };
    let t0 = Instant::now();
    let ranked: Vec<Scored> = match mode {
        Mode::Bm25 => {
            let lex = Lex::open(&cfg.tantivy_dir())?;
            lex.search(q, pool)?
                .into_iter()
                .enumerate()
                .map(|(i, (id, bm25))| Scored {
                    id,
                    score: bm25,
                    rrf: None,
                    cosine: None,
                    bm25: Some(bm25),
                    bm25_rank: Some(i + 1),
                    cosine_rank: None,
                    fusion_rank: None,
                })
                .collect()
        }
        Mode::Vec => vec_search(cfg, &db, q, pool, exact)?
            .into_iter()
            .enumerate()
            .map(|(i, (id, cosine))| Scored {
                id,
                score: cosine,
                rrf: None,
                cosine: Some(cosine),
                bm25: None,
                bm25_rank: None,
                cosine_rank: Some(i + 1),
                fusion_rank: None,
            })
            .collect(),
        Mode::Hybrid => {
            let lex = Lex::open(&cfg.tantivy_dir())?;
            let bm = lex.search(q, source_limit)?;
            let ve = vec_search(cfg, &db, q, source_limit, exact)?;
            let bm25_of: HashMap<&str, f32> = bm.iter().map(|(id, s)| (id.as_str(), *s)).collect();
            let cos_of: HashMap<&str, f32> = ve.iter().map(|(id, s)| (id.as_str(), *s)).collect();
            let bm_rank_of: HashMap<&str, usize> = bm
                .iter()
                .enumerate()
                .map(|(i, (id, _))| (id.as_str(), i + 1))
                .collect();
            let cos_rank_of: HashMap<&str, usize> = ve
                .iter()
                .enumerate()
                .map(|(i, (id, _))| (id.as_str(), i + 1))
                .collect();
            let bm_ids: Vec<String> = bm.iter().map(|(id, _)| id.clone()).collect();
            let ve_ids: Vec<String> = ve.iter().map(|(id, _)| id.clone()).collect();
            rrf(&[bm_ids, ve_ids], pool)
                .into_iter()
                .enumerate()
                .map(|(i, (id, r))| Scored {
                    cosine: cos_of.get(id.as_str()).copied(),
                    bm25: bm25_of.get(id.as_str()).copied(),
                    bm25_rank: bm_rank_of.get(id.as_str()).copied(),
                    cosine_rank: cos_rank_of.get(id.as_str()).copied(),
                    fusion_rank: Some(i + 1),
                    rrf: Some(r),
                    score: r,
                    id,
                })
                .collect()
        }
    };
    t.retrieval_ms = ms_since(t0);
    let keep_body = full || rerank;
    let t0 = Instant::now();
    let mut hits = hydrate(&db, ranked, keep_body)?;
    let candidate_pool = hits.len();
    let mut actual_rerank_cap = 0;
    t.fuse_ms = ms_since(t0);

    if rerank && !hits.is_empty() {
        let t0 = Instant::now();
        let mut rr = Reranker::new(&cfg.cache_dir, rerank_context)?;
        t.rerank_load_ms = ms_since(t0);
        let cap = rerank_cap(limit, hits.len(), score_floor);
        actual_rerank_cap = cap;
        let t0 = Instant::now();
        let docs = rerank_documents(&db, &rr, q, &hits[..cap])?;
        let order = rr.rerank(q, &docs)?;
        hits = apply_rerank_prefix(hits, cap, order);
        t.rerank_ms = ms_since(t0);
    }

    // After ranking, and before truncation so that a filtered query still fills `limit`.
    let mut hits = apply_filters(hits, since, source);

    if !chunks {
        hits = dedupe_notes(hits);
    }

    // A body kept only for reranking would change the default JSON.
    hits.truncate(limit);
    if !full {
        for h in &mut hits {
            h.body = None;
        }
    }
    t.total_ms = ms_since(t_total);
    if timings {
        t.print(if rerank { "rerank" } else { "plain" });
    }
    let (hits, elided) = apply_scope(hits, scope);
    Ok(Answer {
        hits,
        elided,
        meta: QueryMeta {
            source_limit,
            fusion_limit: pool,
            candidate_pool,
            rerank_cap: actual_rerank_cap,
        },
    })
}

fn apply_filters(hits: Vec<Hit>, since: Option<i64>, source: Option<&str>) -> Vec<Hit> {
    hits.into_iter()
        .filter(|h| match since {
            Some(cutoff) => h.created.is_some_and(|c| c >= cutoff),
            None => true,
        })
        .filter(|h| match source {
            Some(want) => h
                .source
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(want)),
            None => true,
        })
        .collect()
}

// Runs after the filters, so that a note whose best chunk was dropped is shown by its next one, and
// before truncation, so that `--limit` counts notes.
fn dedupe_notes(hits: Vec<Hit>) -> Vec<Hit> {
    fn best_rank(a: Option<usize>, b: Option<usize>) -> Option<usize> {
        match (a, b) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    let mut kept: Vec<Hit> = Vec::new();
    let mut index_of: HashMap<String, usize> = HashMap::new();
    for h in hits {
        match index_of.get(&h.path) {
            Some(&i) => {
                // A folded sibling can be the note's best source hit, which the tidy cutoff must
                // still see.
                kept[i].siblings = Some(kept[i].siblings.unwrap_or(0) + 1);
                kept[i].bm25_rank = best_rank(kept[i].bm25_rank, h.bm25_rank);
                kept[i].cosine_rank = best_rank(kept[i].cosine_rank, h.cosine_rank);
                // `rerank_rank` stays the shown chunk's own.
                kept[i].fusion_rank = best_rank(kept[i].fusion_rank, h.fusion_rank);
            }
            None => {
                index_of.insert(h.path.clone(), kept.len());
                kept.push(h);
            }
        }
    }
    kept
}

// The tail stays, in RRF order, so that dedup can still fill `limit`.
fn apply_rerank_prefix(hits: Vec<Hit>, cap: usize, order: Vec<(usize, f32)>) -> Vec<Hit> {
    let cap = cap.min(hits.len());
    // A short `order` would silently drop hits.
    debug_assert_eq!(
        order.len(),
        cap,
        "reranker returned {} of {cap} docs",
        order.len()
    );
    let mut reordered = Vec::with_capacity(hits.len());
    for (rank, (idx, score)) in order.into_iter().enumerate() {
        let mut h = hits[idx].clone();
        h.rerank = Some(score);
        h.rerank_rank = Some(rank + 1);
        h.score = sigmoid(score);
        reordered.push(h);
    }
    reordered.extend_from_slice(&hits[cap..]);
    reordered
}

#[cfg(feature = "generate")]
fn smart_query(cfg: &Config, query: &Query<'_>) -> Result<Answer> {
    use crate::rewrite::{Kind, Rewriter, Variant};

    let Query {
        text: q,
        mode: _,
        limit,
        scope,
        full,
        rerank: _,
        rerank_context,
        since,
        source,
        exact,
        timings,
        chunks,
        score_floor,
    } = *query;

    let t_total = Instant::now();
    let mut t = SmartTimings::default();
    let pool = (limit * 4).max(RERANK_POOL_MIN);
    let db = Db::open(&cfg.db_path())?;

    // This call owns both threads, which load one model each while the rewriter decodes; an early
    // error leaves them to end with the process.
    let mut emb_warm: Option<JoinHandle<std::result::Result<Embedder, embed::Error>>> = Some({
        let cache = cfg.cache_dir.clone();
        std::thread::spawn(move || Embedder::new(&cache))
    });
    let rr_warm: JoinHandle<std::result::Result<Reranker, rerank::Error>> = {
        let cache = cfg.cache_dir.clone();
        std::thread::spawn(move || Reranker::new(&cache, rerank_context))
    };

    // The rewriter's seed is fixed, so a cached expansion is exact.
    let cache_key = rewrite::expansion_cache_key(q);
    let cached: Option<Vec<Variant>> = db.expansion_cache_get(&cache_key)?.and_then(|json| {
        serde_json::from_str(&json)
            .inspect_err(|error| {
                eprintln!("vagus: expanding again, the cached expansion is unreadable: {error}");
            })
            .ok()
    });
    let variants = match cached {
        Some(v) => v,
        None => {
            let t0 = Instant::now();
            let mut rw = Rewriter::new(&cfg.cache_dir)?;
            t.rewrite_load_ms = ms_since(t0);
            let t0 = Instant::now();
            let v = rw.expand(q)?;
            t.rewrite_decode_ms = ms_since(t0);
            if let Err(error) = serde_json::to_string(&v)
                .map_err(Error::from)
                .and_then(|json| Ok(db.expansion_cache_put(&cache_key, &json)?))
            {
                eprintln!("vagus: query expansion not cached: {error}");
            }
            v
        }
    };

    let mut plans: Vec<(bool, &str)> = vec![(false, q), (true, q)];
    for v in &variants {
        let is_vec = match v.kind {
            Kind::Vec | Kind::Hyde => true,
            Kind::Lex => false,
        };
        plans.push((is_vec, v.text.as_str()));
    }

    let lex = Lex::open(&cfg.tantivy_dir())?;
    let mut semantic: Option<(Embedder, Box<dyn VectorIndex>)> = None;
    let mut lists: Vec<Vec<String>> = Vec::new();
    for (is_vec, text) in plans {
        if is_vec {
            let (emb, vindex) = match &mut semantic {
                Some(loaded) => loaded,
                None => {
                    let t0 = Instant::now();
                    // A worker that panicked is replaced by loading here.
                    let emb = match emb_warm.take().map(JoinHandle::join) {
                        Some(Ok(warmed)) => warmed?,
                        Some(Err(_)) | None => Embedder::new(&cfg.cache_dir)?,
                    };
                    // `--exact` must hold above the automatic cutoff too.
                    let vindex = vector::open_for_search(cfg, &db, exact)?;
                    t.embed_load_ms += ms_since(t0);
                    semantic.insert((emb, vindex))
                }
            };
            let t0 = Instant::now();
            let qv = emb.embed_query(text)?;
            lists.push(
                vec_topk(vindex.as_ref(), &db, &qv, pool)?
                    .into_iter()
                    .map(|(id, _)| id)
                    .collect(),
            );
            t.retrieval_ms += ms_since(t0);
        } else {
            let t0 = Instant::now();
            lists.push(
                lex.search(text, pool)?
                    .into_iter()
                    .map(|(id, _)| id)
                    .collect(),
            );
            t.retrieval_ms += ms_since(t0);
        }
    }
    // Two ONNX sessions in memory at once would raise the peak for nothing.
    drop(semantic);

    let t0 = Instant::now();
    let ranked: Vec<Scored> = rrf(&lists, pool)
        .into_iter()
        .enumerate()
        .map(|(i, (id, r))| Scored {
            id,
            score: r,
            rrf: Some(r),
            cosine: None,
            bm25: None,
            bm25_rank: None,
            cosine_rank: None,
            fusion_rank: Some(i + 1),
        })
        .collect();
    let mut hits = hydrate(&db, ranked, true)?;
    let candidate_pool = hits.len();
    let mut actual_rerank_cap = 0;
    t.fuse_ms = ms_since(t0);

    if !hits.is_empty() {
        let t0 = Instant::now();
        let mut rr = match rr_warm.join() {
            Ok(r) => r?,
            Err(_) => Reranker::new(&cfg.cache_dir, rerank_context)?,
        };
        t.rerank_load_ms = ms_since(t0);
        let cap = rerank_cap(limit, hits.len(), score_floor);
        actual_rerank_cap = cap;
        let t0 = Instant::now();
        let docs = rerank_documents(&db, &rr, q, &hits[..cap])?;
        let order = rr.rerank(q, &docs)?;
        hits = apply_rerank_prefix(hits, cap, order);
        t.rerank_ms = ms_since(t0);
    }

    let mut hits = apply_filters(hits, since, source);
    if !chunks {
        hits = dedupe_notes(hits);
    }
    hits.truncate(limit);
    if !full {
        for h in &mut hits {
            h.body = None;
        }
    }
    t.total_ms = ms_since(t_total);
    if timings {
        t.print("smart");
    }
    let (hits, elided) = apply_scope(hits, scope);
    Ok(Answer {
        hits,
        elided,
        meta: QueryMeta {
            source_limit: pool,
            fusion_limit: pool,
            candidate_pool,
            rerank_cap: actual_rerank_cap,
        },
    })
}

fn apply_scope(hits: Vec<Hit>, scope: &Scope) -> (Vec<Hit>, usize) {
    if scope.is_empty() {
        return (hits, 0);
    }
    let before = hits.len();
    let kept: Vec<Hit> = hits
        .into_iter()
        .filter(|h| !scope.is_excluded(&h.path))
        .collect();
    let elided = before - kept.len();
    (kept, elided)
}

fn run_query(cfg: &Config, request: &Query<'_>, smart: bool) -> Result<Answer> {
    #[cfg(feature = "generate")]
    if smart {
        match smart_query(cfg, request) {
            Ok(r) => return Ok(r),
            Err(e) => {
                eprintln!("vagus: local rewriter unavailable ({e}); falling back to --rerank")
            }
        }
    }
    #[cfg(not(feature = "generate"))]
    if smart {
        eprintln!(
            "vagus: built without the local rewriter (`generate` feature); --smart falls back to --rerank"
        );
    }
    query(
        cfg,
        &Query {
            rerank: request.rerank || smart,
            ..*request
        },
    )
}

pub fn run(cfg: &Config, args: &SearchArgs) -> Result<()> {
    let &SearchArgs {
        mode,
        json,
        limit,
        verbose,
        full,
        rerank,
        rerank_context,
        min_score,
        min_relevance,
        smart,
        chunks,
        ..
    } = args;
    let since = args.since.as_ref().map(SinceDuration::cutoff);
    let source = args.source.as_deref();
    if rerank_context > 0 && !rerank && !smart {
        return Err(Error::ContextWithoutRerank);
    }
    if args.tick_provenance
        && (!json
            || !full
            || !rerank
            || !args.exact
            || !mode.is_fused()
            || smart
            || chunks
            || min_score.is_some()
            || args.relevance
            || min_relevance.is_some()
            || since.is_some()
            || source.is_some()
            || !(1..=MAX_PROVENANCE_LIMIT).contains(&limit))
    {
        return Err(Error::ProvenanceFlags);
    }
    let relevance_requested = args.relevance || min_relevance.is_some();
    if relevance_requested && !mode.reads_vectors() {
        return Err(Error::RelevanceNeedsCosine);
    }
    if relevance_requested && smart {
        return Err(Error::RelevanceWithSmart);
    }
    let index_refreshed = if args.no_index {
        false
    } else {
        match index::run(cfg, index::IndexMode::AutoRefresh) {
            Ok(stats) => !stats.deferred,
            // Ctrl-C stops the search, not only the refresh.
            Err(error) if error.interrupted().is_some() => return Err(error.into()),
            Err(error) => {
                eprintln!("vagus: index refresh skipped ({error})");
                false
            }
        }
    };
    // Taken before retrieval: a binary replaced meanwhile must not be credited with this run.
    let provenance = if args.tick_provenance {
        Some((
            crate::util::executable_fingerprint()?,
            provenance_index_snapshot(cfg)?,
        ))
    } else {
        None
    };
    let scope = if args.all {
        Scope::none()
    } else {
        Scope::discover()
    };
    // A floor of zero drops nothing, so it keeps the capped path.
    let score_floor = min_score.is_some_and(|f| f > 0.0);
    let mut answer = run_query(
        cfg,
        &Query {
            text: &args.query,
            mode,
            limit,
            scope: &scope,
            full,
            rerank,
            rerank_context,
            since,
            source,
            exact: args.exact,
            timings: args.timings,
            chunks,
            score_floor,
        },
        smart,
    )?;
    let hits = &mut answer.hits;
    // An explicit floor owns the cut, so the tidy cutoff below stays out.
    if let Some(floor) = min_score {
        let top = hits.first().map(|h| h.score).unwrap_or(1.0);
        hits.retain(|h| rel(h.score, top) as f32 >= floor);
    }
    // After truncation, like `--min-score`: no backfill.
    if let Some(floor) = min_relevance {
        hits.retain(|hit| passes_min_relevance(hit, floor));
    }

    // Only the plain hybrid note list has scores this cutoff understands.
    let tidy_omitted = if !args.exhaustive
        && fusion_supports_adaptive_tidy(FUSION_POLICY)
        && min_score.is_none()
        && min_relevance.is_none()
        && mode.is_fused()
        && !rerank
        && !smart
        && !chunks
        && hits.len() == limit
    {
        let scores: Vec<f32> = hits.iter().filter_map(|h| h.rrf).collect();
        let protected_through = source_champion_through(hits);
        let keep = if scores.len() == hits.len() {
            tidy_rrf_prefix_len(&scores, protected_through)
        } else {
            hits.len()
        };
        let omitted = hits.len() - keep;
        hits.truncate(keep);
        omitted
    } else {
        0
    };

    // Relevance shows only on request, so that the default JSON stays the same.
    for hit in hits {
        if relevance_requested {
            hit.relevance_policy = Some(crate::relevance::POLICY);
        } else {
            hit.relevance = None;
            hit.relevance_policy = None;
        }
    }
    match provenance {
        Some((binary_sha256, before)) => {
            let after = provenance_index_snapshot(cfg)?;
            if before != after {
                return Err(Error::IndexChanged);
            }
            emit_tick_provenance(&answer, args, &scope, after, index_refreshed, binary_sha256)?;
        }
        None => emit(&answer.hits, args, relevance_requested)?,
    }
    if tidy_omitted > 0 {
        let msg = format!(
            "{tidy_omitted} low-signal tail hit(s) omitted by adaptive cutoff (--exhaustive to show)"
        );
        if json {
            // stdout stays a pure array of hits.
            eprintln!("vagus: {msg}");
        } else {
            println!("{}", Style::detect().dim(&format!("— {msg}")));
        }
    }
    if answer.elided > 0 {
        let msg = format!(
            "{} hit(s) elided by inherited config (--all to show)",
            answer.elided
        );
        if json {
            eprintln!("vagus: {msg}");
        } else {
            let st = Style::detect();
            println!("{}", st.dim(&format!("— {msg}")));
            if verbose && let Some(src) = scope.source.as_deref() {
                println!("{}", st.dim(&format!("  (scope: {})", src.display())));
            }
        }
    }
    Ok(())
}

struct Style {
    on: bool,
}
impl Style {
    fn detect() -> Self {
        Self {
            on: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
        }
    }
    fn dim(&self, s: &str) -> String {
        if self.on {
            format!("\x1b[2m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    fn bold(&self, s: &str) -> String {
        if self.on {
            format!("\x1b[1m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
}

fn term_width() -> usize {
    if let Some((terminal_size::Width(w), _)) = terminal_size::terminal_size() {
        return (w as usize).clamp(40, 140);
    }
    if let Ok(n) = std::env::var("COLUMNS")
        .unwrap_or_default()
        .parse::<usize>()
    {
        return n.clamp(40, 140);
    }
    100
}

fn para_bucket(path: &str) -> &str {
    path.split('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("")
}

// The stamp is `YYYYMMDD-HHMMSS-`.
fn strip_timestamp(s: &str) -> &str {
    let b = s.as_bytes();
    if b.len() > 16
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'-'
        && b[9..15].iter().all(u8::is_ascii_digit)
        && b[15] == b'-'
    {
        &s[16..]
    } else {
        s
    }
}

fn short_title(path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or(path);
    let base = base.strip_suffix(".md").unwrap_or(base);
    strip_timestamp(base).to_string()
}

fn leaf_heading(heading_path: &str) -> &str {
    heading_path
        .rsplit(" > ")
        .next()
        .unwrap_or(heading_path)
        .trim()
}

fn truncate_cols(s: &str, w: usize) -> String {
    if w == 0 {
        return String::new();
    }
    if s.chars().count() <= w {
        return s.to_string();
    }
    let cut: String = s.chars().take(w.saturating_sub(1)).collect();
    format!("{cut}…")
}

const PER_FILE_CAP: usize = 3;

fn emit(hits: &[Hit], args: &SearchArgs, show_relevance: bool) -> Result<()> {
    if args.json {
        println!("{}", serde_json::to_string_pretty(hits)?);
        return Ok(());
    }
    if hits.is_empty() {
        println!("(no results)");
        return Ok(());
    }
    let top = hits.first().map(|h| h.score).unwrap_or(1.0);
    if show_relevance {
        println!(
            "semantic relevance: bounded cosine heuristic, not probability (~ = rank-relative fallback; cosine unknown)"
        );
    }

    if args.verbose || args.full {
        for (i, h) in hits.iter().enumerate() {
            let loc = if h.heading.is_empty() {
                h.path.clone()
            } else {
                format!("{} › {}", h.path, h.heading)
            };
            if show_relevance {
                let (pct, bounded) = relevance_pct(h, top);
                if bounded {
                    println!(
                        "{:>2}. {:>3}%  {loc}  (rank {}%; bounded cosine)",
                        i + 1,
                        pct,
                        rel(h.score, top)
                    );
                } else {
                    println!(
                        "{:>2}. ~{:>2}%  {loc}  (rank-relative fallback; no cosine)",
                        i + 1,
                        pct
                    );
                }
            } else {
                println!("{:>2}. {:>3}%  {loc}", i + 1, rel(h.score, top));
            }
            let text = if args.full {
                h.body.as_deref().unwrap_or(&h.snippet)
            } else {
                &h.snippet
            };
            println!("    {text}");
        }
        return Ok(());
    }

    let st = Style::detect();
    let width = term_width();

    // RRF interleaves notes, so a note's chunks aren't adjacent.
    let mut order: Vec<&str> = Vec::new();
    let mut groups: HashMap<&str, Vec<&Hit>> = HashMap::new();
    for h in hits {
        groups
            .entry(h.path.as_str())
            .or_insert_with(|| {
                order.push(h.path.as_str());
                Vec::new()
            })
            .push(h);
    }

    for path in order {
        let group = &groups[path];

        let title = short_title(path);
        let bucket = para_bucket(path);
        let sep = "  ·  ";
        let reserved = 2 + if bucket.is_empty() {
            0
        } else {
            sep.chars().count() + bucket.chars().count()
        };
        let title = truncate_cols(&title, width.saturating_sub(reserved));
        if bucket.is_empty() {
            println!("{} {}", st.dim("▸"), st.bold(&title));
        } else {
            println!(
                "{} {}{}",
                st.dim("▸"),
                st.bold(&title),
                st.dim(&format!("{sep}{bucket}"))
            );
        }

        for h in group.iter().take(PER_FILE_CAP) {
            let prefix = if show_relevance {
                let (pct, bounded) = relevance_pct(h, top);
                format!(" {}{pct:>3}%  ", if bounded { ' ' } else { '~' })
            } else {
                format!("  {:>3}%  ", rel(h.score, top))
            };
            let leaf = leaf_heading(&h.heading);
            let body = if leaf.is_empty() {
                h.snippet.clone()
            } else {
                format!("{leaf}  — {}", h.snippet)
            };
            let body = truncate_cols(&body, width.saturating_sub(prefix.chars().count()));
            let body = if !leaf.is_empty() && body.starts_with(leaf) {
                format!("{}{}", st.bold(leaf), &body[leaf.len()..])
            } else {
                body
            };
            println!("{}{}", st.dim(&prefix), body);
        }
        // `siblings` is set only after dedup, and the display cap only bites without it.
        let more = group.len().saturating_sub(PER_FILE_CAP)
            + group.iter().map(|h| h.siblings.unwrap_or(0)).sum::<usize>();
        if more > 0 {
            println!("{}", st.dim(&format!("    …   +{more} more in this note")));
        }
    }
    Ok(())
}

#[cfg(test)]
mod scope_filter_tests {
    use super::*;
    use crate::scope::Scope;

    fn hit(path: &str) -> Hit {
        Hit {
            chunk_id: format!("id:{path}"),
            path: path.to_string(),
            heading: String::new(),
            score: 0.0,
            relevance: None,
            relevance_policy: None,
            rrf: None,
            cosine: None,
            bm25: None,
            bm25_rank: None,
            cosine_rank: None,
            fusion_rank: None,
            rerank_rank: None,
            rerank: None,
            snippet: String::new(),
            body: None,
            created: None,
            source: None,
            siblings: None,
        }
    }

    fn hit_meta(path: &str, created: Option<i64>, source: Option<&str>) -> Hit {
        Hit {
            created,
            source: source.map(str::to_string),
            ..hit(path)
        }
    }

    fn hit_chunk(path: &str, ord: usize) -> Hit {
        Hit {
            chunk_id: format!("id:{path}#{ord}"),
            ..hit(path)
        }
    }

    #[test]
    fn removes_excluded_and_counts() {
        let hits = vec![
            hit("10-Projects/scientist/a.md"),
            hit("10-Projects/viasat/b.md"),
            hit("10-Projects/scientist/c.md"),
            hit("30-Resources/rust/d.md"),
        ];
        let scope = Scope::from_words(["scientist".to_string()], None);
        let (kept, elided) = apply_scope(hits, &scope);
        assert_eq!(elided, 2);
        assert_eq!(kept.len(), 2);
        assert!(kept.iter().all(|h| !h.path.contains("scientist")));
    }

    #[test]
    fn none_is_passthrough() {
        let hits = vec![hit("10-Projects/scientist/a.md"), hit("x/b.md")];
        let (kept, elided) = apply_scope(hits, &Scope::none());
        assert_eq!(elided, 0);
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn default_json_shape_omits_rerank_and_body() {
        let h = hit("30-Resources/rust/d.md");
        let j = serde_json::to_string(&h).unwrap();
        assert!(
            !j.contains("\"rerank\""),
            "rerank leaked into default JSON: {j}"
        );
        assert!(
            !j.contains("\"body\""),
            "body leaked into default JSON: {j}"
        );
        assert!(
            !j.contains("\"siblings\""),
            "siblings leaked into default JSON: {j}"
        );
        assert!(
            !j.contains("\"relevance\""),
            "opt-in relevance leaked into default JSON: {j}"
        );
        assert!(
            !j.contains("\"relevance_policy\""),
            "opt-in relevance policy leaked into default JSON: {j}"
        );
        let mut h2 = hit("30-Resources/rust/d.md");
        h2.rerank = Some(1.5);
        h2.relevance = Some(0.42);
        h2.relevance_policy = Some(crate::relevance::POLICY);
        h2.body = Some("full text".into());
        h2.siblings = Some(2);
        h2.bm25_rank = Some(1);
        h2.cosine_rank = Some(2);
        h2.fusion_rank = Some(3);
        h2.rerank_rank = Some(1);
        let j2 = serde_json::to_string(&h2).unwrap();
        assert!(j2.contains("\"rerank\":1.5"));
        assert!(j2.contains("\"relevance\":0.42"));
        assert!(j2.contains(&format!(
            "\"relevance_policy\":\"{}\"",
            crate::relevance::POLICY
        )));
        assert!(j2.contains("\"body\":\"full text\""));
        assert!(j2.contains("\"siblings\":2"));
        assert!(!j2.contains("bm25_rank"));
        assert!(!j2.contains("cosine_rank"));
        assert!(!j2.contains("fusion_rank"));
        assert!(!j2.contains("rerank_rank"));
        assert!(!j2.contains("event_id"));

        let wrapped = ProvenanceHit {
            hit: &h2,
            provenance: HitRankProvenance {
                event_id: "a".repeat(64),
                fusion_rank: 3,
                bm25_rank: Some(1),
                cosine_rank: Some(2),
                rerank_rank: Some(1),
                final_rank: 1,
                rerank_scored: true,
            },
        };
        let explicit = serde_json::to_string(&wrapped).unwrap();
        assert!(explicit.contains("\"provenance\""));
        assert!(explicit.contains("\"event_id\""));
        assert!(explicit.contains("\"fusion_rank\":3"));

        let mut unknown = hit("lexical-only.md");
        unknown.relevance_policy = Some(crate::relevance::POLICY);
        let j3 = serde_json::to_string(&unknown).unwrap();
        assert!(j3.contains("\"relevance_policy\""));
        assert!(!j3.contains("\"relevance\":"));
    }

    #[test]
    fn explicit_provenance_refuses_to_invent_missing_index_identity() {
        let dir = crate::util::testdir::TempDir::new("search-provenance-identity");
        let cfg = Config {
            vault: dir.path().join("vault"),
            data_dir: dir.path().join("data"),
            cache_dir: dir.path().join("cache"),
        };
        Db::open(&cfg.db_path()).unwrap();
        assert!(provenance_index_snapshot(&cfg).is_err());
    }

    #[test]
    fn relevance_floor_is_fail_closed_only_when_positive() {
        let mut bounded = hit("bounded.md");
        bounded.relevance = Some(0.42);
        let unknown = hit("unknown.md");
        assert!(passes_min_relevance(&bounded, 0.3));
        assert!(!passes_min_relevance(&bounded, 0.5));
        assert!(!passes_min_relevance(&unknown, 0.3));
        assert!(passes_min_relevance(&unknown, 0.0));
    }

    #[test]
    fn explicit_relevance_percentage_marks_unknown_fallback() {
        let mut bounded = hit("bounded.md");
        bounded.score = 1.0;
        bounded.relevance = Some(0.42);
        assert_eq!(relevance_pct(&bounded, 1.0), (42, true));
        let mut unknown = hit("unknown.md");
        unknown.score = 0.5;
        assert_eq!(relevance_pct(&unknown, 1.0), (50, false));
    }

    #[test]
    fn rel_is_relative_to_top() {
        assert_eq!(rel(1.0, 1.0), 100);
        assert_eq!(rel(0.5, 1.0), 50);
        assert_eq!(rel(2.0, 1.0), 100);
        assert_eq!(rel(1.0, 0.0), 100);
    }

    #[test]
    fn sigmoid_is_monotonic_in_unit_interval() {
        assert!(sigmoid(0.0) > 0.49 && sigmoid(0.0) < 0.51);
        assert!(sigmoid(5.0) > sigmoid(-5.0));
        assert!((0.0..=1.0).contains(&sigmoid(10.0)));
    }

    #[test]
    fn rrf_equal_scores_have_a_deterministic_modality_neutral_tie_break() {
        let lists = vec![
            vec!["b".to_string(), "a".to_string()],
            vec!["a".to_string(), "b".to_string()],
        ];
        let got = rrf(&lists, 10);
        assert_eq!(got[0].0, "a");
        assert_eq!(got[1].0, "b");
        assert_eq!(got[0].1, got[1].1);
        let expected = 1.0 / (RRF_K + 1.0) + 1.0 / (RRF_K + 2.0);
        assert_eq!(got[0].1, expected);
        assert_eq!(rrf(&lists, 10), got, "same input must be repeatable");
    }

    #[test]
    fn alternate_fusion_cannot_reuse_the_rrf_score_knee() {
        assert!(fusion_supports_adaptive_tidy("rrf_k60"));
        assert!(!fusion_supports_adaptive_tidy("weighted_rrf_v1"));
    }

    #[test]
    fn source_champion_guard_tracks_only_top_three_channel_ranks() {
        let mut hits = vec![hit("a"), hit("b"), hit("c"), hit("d"), hit("e")];
        hits[1].bm25_rank = Some(3);
        hits[3].cosine_rank = Some(4);
        assert_eq!(source_champion_through(&hits), 2);
        hits[4].cosine_rank = Some(1);
        assert_eq!(source_champion_through(&hits), 5);
    }

    #[test]
    fn tidy_hunter_fixture_keeps_signal_prefix_and_cuts_context() {
        // Real scores that four judges labelled: every supporting hit is in the first seven.
        let scores = [
            0.032786883,
            0.03175403,
            0.030309988,
            0.027912386,
            0.025816994,
            0.02444842,
            0.022785103,
            0.019655071,
            0.018332252,
            0.017220989,
        ];
        assert_eq!(tidy_rrf_prefix_len(&scores, 0), 7);
        assert_eq!(
            tidy_rrf_prefix_len(&scores[..7], 0),
            7,
            "cutoff is idempotent"
        );

        let body_chars = [125, 272, 264, 2842, 944, 3124, 2905, 1027, 2814, 2786];
        let body_words = [22, 42, 35, 564, 182, 581, 577, 150, 416, 550];
        let old_chars: usize = body_chars.iter().sum();
        let new_chars: usize = body_chars[..7].iter().sum();
        assert_eq!((old_chars, new_chars), (17_103, 10_476));
        assert_eq!(
            (old_chars.div_ceil(4), new_chars.div_ceil(4)),
            (4_276, 2_619)
        );
        assert_eq!(
            (
                body_words.iter().sum::<usize>(),
                body_words[..7].iter().sum::<usize>()
            ),
            (3_119, 2_003)
        );
    }

    #[test]
    fn tidy_detects_only_a_guarded_internal_cliff() {
        let clear_head = [1.0, 0.99, 0.98, 0.50, 0.49, 0.48, 0.47, 0.46];
        assert_eq!(tidy_rrf_prefix_len(&clear_head, 0), 3);
        assert_eq!(tidy_rrf_prefix_len(&clear_head, 7), clear_head.len());

        let smooth = [1.0, 0.9, 0.81, 0.729, 0.6561, 0.59049, 0.531441, 0.4782969];
        assert_eq!(tidy_rrf_prefix_len(&smooth, 0), smooth.len());

        let endpoint_only = [1.0, 0.50, 0.49, 0.48, 0.47, 0.46, 0.45, 0.44, 0.43, 0.01];
        assert_eq!(tidy_rrf_prefix_len(&endpoint_only, 0), endpoint_only.len());
    }

    #[test]
    fn tidy_fails_open_on_invalid_short_or_unordered_scores() {
        assert_eq!(tidy_rrf_prefix_len(&[1.0, 0.5, 0.25], 0), 3);
        for invalid in [
            vec![1.0, 0.9, f32::NAN, 0.7, 0.6, 0.5],
            vec![1.0, 0.9, 0.0, 0.7, 0.6, 0.5],
            vec![1.0, 0.9, 0.8, 0.85, 0.7, 0.6],
        ] {
            assert_eq!(tidy_rrf_prefix_len(&invalid, 0), invalid.len());
        }
    }

    #[test]
    fn tidy_cutoff_is_scale_invariant() {
        let scores = [1.0, 0.99, 0.98, 0.50, 0.49, 0.48, 0.47, 0.46];
        let scaled: Vec<f32> = scores.iter().map(|s| s * 0.03125).collect();
        assert_eq!(
            tidy_rrf_prefix_len(&scores, 0),
            tidy_rrf_prefix_len(&scaled, 0)
        );
    }

    #[test]
    fn since_keeps_in_window_drops_older() {
        let hits = vec![
            hit_meta("a.md", Some(1001), None),
            hit_meta("b.md", Some(1000), None),
            hit_meta("c.md", Some(999), None),
            hit_meta("d.md", None, None),
        ];
        let kept = apply_filters(hits, Some(1000), None);
        let paths: Vec<&str> = kept.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths, ["a.md", "b.md"]);
    }

    #[test]
    fn source_matches_case_insensitively_and_excludes_null() {
        let hits = vec![
            hit_meta("a.md", None, Some("Corti")),
            hit_meta("b.md", None, Some("slack")),
            hit_meta("c.md", None, None),
        ];
        let kept = apply_filters(hits, None, Some("corti"));
        let paths: Vec<&str> = kept.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths, ["a.md"]);
    }

    #[test]
    fn filters_preserve_rank_order_of_survivors() {
        let hits = vec![
            hit_meta("first.md", Some(2000), Some("corti")),
            hit_meta("second.md", Some(500), Some("corti")),
            hit_meta("third.md", Some(3000), Some("corti")),
        ];
        let kept = apply_filters(hits, Some(1000), Some("corti"));
        let paths: Vec<&str> = kept.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths, ["first.md", "third.md"]);
    }

    #[test]
    fn no_filters_is_passthrough() {
        let hits = vec![
            hit_meta("a.md", None, None),
            hit_meta("b.md", Some(1), None),
        ];
        let kept = apply_filters(hits, None, None);
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn note_dedup_keeps_best_chunk_per_note_in_rank_order() {
        let hits = vec![
            hit_chunk("a.md", 1),
            hit_chunk("b.md", 1),
            hit_chunk("a.md", 2),
            hit_chunk("c.md", 1),
            hit_chunk("b.md", 2),
        ];
        let kept = dedupe_notes(hits);
        let paths: Vec<&str> = kept.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths, ["a.md", "b.md", "c.md"]);
        let ids: Vec<&str> = kept.iter().map(|h| h.chunk_id.as_str()).collect();
        assert_eq!(ids, ["id:a.md#1", "id:b.md#1", "id:c.md#1"]);
    }

    #[test]
    fn note_dedup_counts_folded_siblings() {
        let hits = vec![
            hit_chunk("a.md", 1),
            hit_chunk("b.md", 1),
            hit_chunk("a.md", 2),
            hit_chunk("c.md", 1),
            hit_chunk("b.md", 2),
        ];
        let kept = dedupe_notes(hits);
        let siblings: Vec<Option<usize>> = kept.iter().map(|h| h.siblings).collect();
        assert_eq!(siblings, [Some(1), Some(1), None]);
    }

    #[test]
    fn folded_source_champion_survives_dedup_and_vetoes_knee() {
        let specs = [
            ("a.md", 0, 1.00),
            ("b.md", 0, 0.99),
            ("c.md", 0, 0.98),
            ("d.md", 0, 0.50),
            ("e.md", 0, 0.49),
            ("f.md", 0, 0.48),
            ("g.md", 0, 0.47),
            ("f.md", 1, 0.46),
        ];
        let mut hits: Vec<Hit> = specs
            .into_iter()
            .map(|(path, ord, score)| Hit {
                score,
                rrf: Some(score),
                ..hit_chunk(path, ord)
            })
            .collect();
        hits.last_mut().unwrap().bm25_rank = Some(1);

        let kept = dedupe_notes(hits);
        assert_eq!(kept.len(), 7);
        assert_eq!(kept[5].path, "f.md");
        assert_eq!(kept[5].bm25_rank, Some(1));
        assert_eq!(kept[5].siblings, Some(1));
        let scores: Vec<f32> = kept.iter().map(|hit| hit.rrf.unwrap()).collect();
        assert_eq!(
            tidy_rrf_prefix_len(&scores, 0),
            3,
            "fixture has a real knee"
        );
        let protected_through = source_champion_through(&kept);
        assert_eq!(protected_through, 6);
        assert_eq!(
            tidy_rrf_prefix_len(&scores, protected_through),
            scores.len(),
            "folded champion vetoes the lossy cutoff"
        );
    }

    #[test]
    fn note_dedup_after_filters_promotes_surviving_chunk() {
        let hits = vec![
            Hit {
                created: Some(500),
                ..hit_chunk("a.md", 1)
            },
            Hit {
                created: Some(2000),
                ..hit_chunk("a.md", 2)
            },
            Hit {
                created: Some(2000),
                ..hit_chunk("b.md", 1)
            },
        ];
        let kept = dedupe_notes(apply_filters(hits, Some(1000), None));
        let ids: Vec<&str> = kept.iter().map(|h| h.chunk_id.as_str()).collect();
        assert_eq!(ids, ["id:a.md#2", "id:b.md#1"]);
        assert_eq!(kept[0].siblings, None);
    }

    #[test]
    fn note_dedup_then_truncate_fills_limit() {
        let hits = vec![
            hit_chunk("a.md", 1),
            hit_chunk("a.md", 2),
            hit_chunk("b.md", 1),
            hit_chunk("a.md", 3),
            hit_chunk("c.md", 1),
            hit_chunk("d.md", 1),
            hit_chunk("b.md", 2),
            hit_chunk("e.md", 1),
        ];
        let mut kept = dedupe_notes(hits);
        kept.truncate(3);
        let paths: Vec<&str> = kept.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths, ["a.md", "b.md", "c.md"]);
        assert_eq!(kept[0].siblings, Some(2));
    }

    #[test]
    fn rerank_cap_formula_and_floor() {
        assert_eq!(rerank_cap(15, 60, false), 30);
        assert_eq!(rerank_cap(8, 60, false), 16);
        assert_eq!(rerank_cap(4, 60, false), 16);
        assert_eq!(rerank_cap(15, 10, false), 10);
        assert_eq!(rerank_cap(15, 60, true), 60);
        assert_eq!(rerank_cap(15, 10, true), 10);
    }

    #[test]
    fn rerank_cap_scores_prefix_only_tail_keeps_rrf() {
        let mk = |path: &str, rrf: f32| Hit {
            score: rrf,
            relevance: Some(rrf),
            rrf: Some(rrf),
            ..hit(path)
        };
        let mut hits = vec![
            mk("a.md", 0.05),
            mk("b.md", 0.04),
            mk("c.md", 0.03),
            mk("d.md", 0.02),
            mk("e.md", 0.01),
        ];
        for (i, hit) in hits.iter_mut().enumerate() {
            hit.fusion_rank = Some(i + 1);
        }
        let order = vec![(1, 3.0), (0, -1.0)];
        let out = apply_rerank_prefix(hits, 2, order);
        let paths: Vec<&str> = out.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths, ["b.md", "a.md", "c.md", "d.md", "e.md"]);
        assert_eq!(out[0].rerank, Some(3.0));
        assert_eq!(out[1].rerank, Some(-1.0));
        assert_eq!(out[0].rerank_rank, Some(1));
        assert_eq!(out[1].rerank_rank, Some(2));
        assert!(
            out[2..]
                .iter()
                .all(|hit| hit.rerank.is_none() && hit.rerank_rank.is_none()),
            "unscored tail must never receive fake rerank provenance"
        );
        assert_eq!(
            out.iter().map(|hit| hit.fusion_rank).collect::<Vec<_>>(),
            [Some(2), Some(1), Some(3), Some(4), Some(5)]
        );
        assert_eq!(out[2].score, 0.03);
        assert_eq!(out[4].score, 0.01);
        assert_eq!(
            out.iter().map(|hit| hit.relevance).collect::<Vec<_>>(),
            [Some(0.04), Some(0.05), Some(0.03), Some(0.02), Some(0.01)],
            "cosine relevance survives both reranked prefix reorder and unscored tail"
        );
    }

    #[test]
    fn rerank_cap_beyond_len_reranks_all() {
        let hits = vec![hit("a.md"), hit("b.md")];
        let order = vec![(1, 2.0), (0, 1.0)];
        let out = apply_rerank_prefix(hits, 16, order);
        let paths: Vec<&str> = out.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths, ["b.md", "a.md"]);
        assert!(out.iter().all(|h| h.rerank.is_some()));
    }

    #[test]
    fn rerank_cap_then_dedup_fills_limit_from_tail() {
        let mut hits = vec![
            hit_chunk("a.md", 1),
            hit_chunk("a.md", 2),
            hit_chunk("b.md", 1),
            hit_chunk("c.md", 1),
            hit_chunk("d.md", 1),
        ];
        for (i, hit) in hits.iter_mut().enumerate() {
            hit.fusion_rank = Some(i + 1);
        }
        let order = vec![(0, 2.0), (1, 1.0), (2, 0.5)];
        let reranked = apply_rerank_prefix(hits, 3, order);
        let mut deduped = dedupe_notes(reranked);
        deduped.truncate(3);
        let paths: Vec<&str> = deduped.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths, ["a.md", "b.md", "c.md"]);
        assert_eq!(deduped[0].siblings, Some(1));
        assert_eq!(deduped[0].fusion_rank, Some(1));
        assert_eq!(deduped[2].fusion_rank, Some(4));
        assert_eq!(deduped[2].rerank_rank, None, "tail remains unscored");
    }
}
