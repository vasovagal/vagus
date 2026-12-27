# Changelog

All notable, user-noticeable changes to `vagus` are recorded here. Internal refactors and test-only
changes are intentionally omitted (CLAUDE.md → Conventions).

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). The most recent tagged release is `v0.15.1`;
entries above it accumulate under **Unreleased** until the next `vX.Y.Z` tag.

## [Unreleased]

### Changed

- **Failures that vagus used to hide are now reported.** On stderr: a similar-notes search that failed
  under `vagus file --suggest`, an unreadable vector index (search still falls back to scanning every
  vector), and a `--smart` expansion that couldn't be cached or read back. As errors: a database that
  can't be read while vagus looks up its settings, and an old full-text or vector index that
  `vagus reindex` can't remove. Other messages, exit codes and all `--json` output are unchanged.
- **`vagus-plugin-protocol` and `vagus-plugin` 0.2.0:** `Event::to_line` returns a `Result`. The wire
  format is unchanged.

### Fixed

- **The Linux x86_64 build starts on Ubuntu 24.04 again.** 0.15.1 needs glibc 2.43, because GitHub's
  default Linux machine moved to Ubuntu 26.04. Both Linux builds are now made on 24.04 (glibc 2.39).

### Security

- Updated the TLS, HTTP/2, zstd, URL and JSON libraries past their published advisories.

## [0.15.1] — 2026-12-25

### Fixed

- **The macOS build is back.** 0.15.0 has none, because GitHub no longer runs the macOS 14 machine it was
  built on. It never reached Homebrew.

## [0.15.0] — 2026-12-25

### Changed

- **Namespaced note skills with broader intent triggers.** `vagus-create-note`, `vagus-search`, and
  manual-only `vagus-process-inbox` replace the generic skill names. “Make a note” / “save this”
  default to Vagus capture; “my notes” retrieval does not authorize creation. Explicit repo files,
  release notes, and other notes apps override the default; filing still requires per-move approval.
  Reinstall after upgrading to receive the changes. The installer backs up and retires recognized
  unmodified legacy skills, but preserves unknown/custom copies and symlinks with a manual
  reconciliation warning. CLI command names are unchanged.
- **Codex replaces pi as the second skills target.** `vagus skills install --agent codex` writes the
  bundled skills to `$CODEX_HOME/skills` (default `~/.codex/skills`), and `vagus skills list --agent
  codex` reports their status. `--agent pi` and `PI_CODING_AGENT_DIR` are gone; the skills now name
  Codex's `$vagus-search`-style mentions instead of pi's `/skill:` commands. Claude Code stays the
  default target.
- **The three note skills are much shorter**, and so are their descriptions, which load into every
  session. What they do is the same: one retry, no padding, a yes for each move.

### Fixed

- **Bounded search skill fallback.** Removed contradictory instructions to search again via
  `find`/`grep`/`Read` after the one allowed retry. Primary presented notes retain their existing
  provenance/counter bookkeeping; the bounded retry remains unticked and preserves any exact
  `--since` window.

## [0.14.1] — 2026-09-12

### Fixed

- **Bundled skills: pi argument wording, a create-note duplicate-on-retry warning, and
  canonical-source headers.** pi appends `/skill:create-note` arguments as plain text after the
  expanded skill block, not as `User:` text; the skill and `skills/README.md` now say so. The
  create-note skill also warns that `add-note` writes the note before indexing it, so a killed or
  timed-out call can leave the note in `00-Inbox/` without printing its path. Check the inbox before
  retrying, because a retry creates a duplicate. Every bundled skill now opens with the same
  canonical-source comment naming `skills/<name>/SKILL.md` in this repo, so drift found in an
  installed copy gets fixed here. It replaces the search skill's old comment, which named only the
  Claude Code copy and said a hand edit was silently overwritten; `vagus skills install` actually
  moves it to `SKILL.md.bak`. Re-run `vagus skills install` to pick up the changes.

## [0.14.0] — 2026-09-12

### Fixed

- **An interrupted `vagus index`/`reindex` no longer strands notes outside full-text search.** SQLite
  was written file by file while tantivy committed once at the very end, so a killed run could leave
  notes fully embedded but missing from BM25 for good: every later run skipped them by mtime, and
  `vagus doctor` still printed `[ok]`. Index runs now commit every 64 files or 30 seconds and mark a
  note current only after the commit that covers it. The next run restores the uncommitted batch,
  keeping its stored embeddings unless a note changed or its embedding never finished. An index
  already in that state repairs itself on the next `vagus index` or search refresh, from stored
  chunks, without re-embedding. (ADR 0029)
- **Changing how vagus embeds documents now forces a rebuild instead of silently mixing vectors.** The
  index pinned the embedding model and dimensions but not the document prompt prefix, token limit, or
  normalization. A release that changed one would have kept every unchanged note's old vectors next to
  new notes' vectors, ranking the old notes worse while `vagus doctor` said `[ok]`. The index now pins
  the whole document recipe: `vagus index` refuses with a `vagus reindex` hint, the automatic refresh
  in `vagus search` skips, an interrupted rebuild won't resume or reuse vectors across the change, and
  `vagus doctor` flags it. Existing indexes record the recipe on their next run without re-embedding.
  (G4, ADR 0006)

### Added

- **Resumable, graceful long index runs.** Ctrl-C during an index run finishes the current note,
  commits, and exits with a resume hint (press again to exit immediately). An interrupted `vagus reindex`
  picks up from its last checkpoint on the next `vagus index` or `vagus reindex` instead of starting
  over. `vagus search`, `add-note`, and `file` warn and leave an unfinished rebuild alone rather than
  quietly embedding the rest of the vault. Long runs print progress on stderr, and `vagus doctor` now
  reports BM25 docs vs chunks and any interrupted run. (ADR 0029)

## [0.13.1] — 2026-08-25

### Fixed

- **`/search` skill: tick survives a manual fallback.** If retrieval comes up empty and the agent
  falls back to `find`/`grep`/a direct `Read` under `~/brain` to locate the cited note some other
  way, the skill now still records a counter-only `vagus tick` for it. Previously the tick step was
  only reachable from inside the retrieve→grade→present loop, so notes answered from off-script
  lookups never got ticked — undercounting `vagus fame` with no error surfaced. Re-run
  `vagus skills install` to pick up the change. Also adds a note pointing at the skill's canonical
  source (this repo) so a stale installed copy gets fixed upstream instead of hand-patched in place.

### Changed

- **Smaller release binaries.** Release builds are now stripped and compiled with ThinLTO in a single
  codegen unit. The v0.13.0 linux-x86_64 artifact was 55.5 MB unstripped, ~11 MB of which was symbol
  names; the released binary and its download both shrink with no change to behavior or to the
  self-contained linkage (G13). Release-build backtraces no longer carry symbol names.

## [0.13.0] — 2026-08-12

### Added

- `vagus inbox --since <duration>` filters inbox notes by the same
  `created`-frontmatter/filesystem-mtime rule as search. (ADR 0017)
- The bundled search and process-inbox skills recognize requested time windows and apply native
  `--since` filters immediately. Filtered search correctly uses ordinary JSON and counter-only ticks
  because rank provenance intentionally rejects metadata-filtered runs. Reinstall skills after
  upgrading. (ADRs 0012/0021)

### Changed

- **Consistent relative-time windows.** `reindex`, `search`, and `inbox` all validate `--since`
  through one CLI type and accept hours (`10h`), days (`5d`), 30-day months (`3m`), and 365-day
  years (`1y`), while retaining seconds, weeks, bare days, and unambiguous minutes (`30min`). Invalid
  operands fail before configuration or index access. `m` now means months; use `min` for minutes.
  (ADRs 0017/0022)

## [0.12.0] — 2026-08-07

### Added

- **Safe generated-note provenance.** `vagus add-note --frontmatter-json <OBJECT>` adds validated producer
  metadata without accepting raw YAML or allowing overrides of Vagus-owned fields. Integrations can pass the
  same object through the child-only `VAGUS_ADD_NOTE_FRONTMATTER_JSON` compatibility channel, so an older
  Vagus still creates the note during staggered upgrades. Valid non-owned JSON fields are projected into
  dedicated, kind-separated BM25 + semantic chunks, making model/version/config provenance searchable
  without indexing Vagus lifecycle fields or displacing body rerank neighbors. Chunk version 6 performs
  one automatic full re-embed on upgrade. (ADRs 0027/0028; G3/G9g)

## [0.11.0] — 2026-07-31

### Added

- **Atomic cited-note rank provenance.** The bundled search skill's fixed exact+reranked full-body
  path can now emit an explicit `{run,hits}` contract without changing default search JSON or ranking.
  Runs self-verify executable, pipeline, model, corpus, cap/context, scope, and result identity;
  path-bound event IDs reject mismatched rank/path copies, and hits distinguish real scored-prefix rerank ranks from
  the untouched RRF tail. `vagus tick --events`
  validates bounded cited-note payloads and writes the run, all events, and fame counters in one
  transaction; query storage is separately opt-in and bodies/snippets are never stored. `vagus ticks`
  reports path medians grouped by pipeline+corpus with an explicit agent-selection-bias caveat, while
  status/doctor expose counts/orphans. All three local-user-data tables survive every reindex and
  follow `vagus file` moves. Reinstall Claude/pi skills after upgrading. (ADR 0021/G9f/G25)
- **Honest opt-in semantic relevance.** `search --relevance` reports finite original-query
  EmbeddingGemma cosine clamped to `[0,1]` under a model/chunk-named policy, explicitly as a heuristic
  rather than confidence or probability. `--min-relevance 0..=1` applies an order-preserving,
  post-truncation floor with no backfill; positive floors drop unknown/BM25-only hits and disable
  adaptive tidy. Reranking carries cosine unchanged through its capped prefix and RRF tail, while
  BM25-only/`--smart` reject unsupported reporting. `eval --relevance` records the same diagnostic;
  the bundled tier-2 skill deliberately keeps its stronger full-body grade and does not request these
  flags. Default ranking and human/JSON output are unchanged. A 15+/15− development diagnostic
  suggested an exploratory 0.30 floor. On a later frozen 5+/5− holdout, it retained every positive top hit and
  dropped 4/5 plain or 5/5 radius-0 reranked negatives; the plain miss scored 0.300044, exposing the
  boundary rather than justifying calibration. All five existing known answers also survived that
  floor through rerank radii 0–2. (ADR 0026/G9e)
- **Tokenizer-safe small-to-big reranking.** `search --rerank-context 1|2` (also `--smart`) lets the
  cross-encoder judge up to one or two adjacent in-note chunks per side while returning only the
  matched chunk. Actual pair-tokenizer budgeting reserves query/special-token space and prevents a
  neighbor from truncating away the center; the audited 8,192-position model config is checked before
  overriding fastembed's stale 512-token metadata. Widened inference is batch-one, and `--smart`
  releases its embedder before that forward pass. The cap, unscored RRF tail, Hit shape/body, and all
  retrieval stages are unchanged. Radius 0 remains the byte-identical 512-token default. Schema-2
  `eval --rerank-context` records the exact policy. On five preselected 483-note-corpus qrels, radius
  0/1/2 kept R@10 at 1.0 and moved MRR@10 .429→.495→.589, but median rerank time rose
  .715s→2.806s→5.723s and one transcript answer regressed, so widening remains selective and opt-in.
  (ADR 0015/G8/G27)
- **Reproducible retrieval evaluation and a fixed fusion gate.** `vagus eval <labels.jsonl>` scores a
  fixed index with P@k/R@k/MRR@k/nDCG@k; schema-2 JSON adds full rankings plus label/corpus/index/model/
  backend/fusion/cohort provenance. `vagus eval-gate BASELINE CANDIDATE` enforces ADR 0025's held-out
  exact-hybrid k=10 sample/cohort floors, ≥.010 nDCG gain, positive paired-bootstrap lower bound, and
  recall/MRR/P/cohort nonregressions, exiting nonzero on rejection. RRF k=60 remains the only default;
  passing permits only an explicit same-pool experiment. (ADRs 0024/0025; G8/G27)
- **Fail-closed first-run setup.** `vagus init` creates the fixed PARA layout; `--icloud` uses the
  standard iCloud Drive `Brain` directory and a friendly vault symlink. It resolves aliases and
  missing paths, preflights equality/overlap/occupancy/traversal before mutation, initializes a direct
  iCloud vault in place, preserves existing iCloud notes, and never moves or recursively deletes an
  occupied local vault. Only an exact empty PARA skeleton is replaceable. (ADR 0004/G1)
- **Explicit model prefetch.** `vagus doctor --fetch-models` downloads both ONNX models, runs an
  embedder and reranker inference, validates finite output/dimensions and complete snapshots, and
  exits nonzero if either fails. Plain `doctor` never performs network-capable model construction.
  (ADRs 0006/0015/G10)
- `vagus vectors export --out DIR [--format npy|f32]`: coherent, streaming dump of the embedding
  matrix for offline analysis (clustering, calibration, eval). Writes `vectors.npy` (NumPy v1.0,
  C-order f32; `--format f32` for raw little-endian f32 instead), row-aligned `meta.jsonl`, and a
  manifest with embedding identity + shape, all from one SQLite snapshot. Fresh staging files and a
  manifest-last publication rule prevent failed exports from blessing mixed generations. `--json`
  emits a stable summary; `--force` replaces existing export artifacts without following symlinks;
  fail-closed path resolution refuses every vault-contained output spelling (G1).

### Changed

- **Personal-scale semantic retrieval is exact by default below 10,000 embedded chunks.** A five-query
  corpus audit found HNSW omitted a transcript answer from 120 vector candidates; exact cosine moved
  it from fused rank 10 to rank 3. Adaptive primary-answer recall improved 4/5→5/5, MRR .800→.867,
  and estimated full-body context fell 18,942→17,923 tokens. At the current 4,023-chunk corpus, exact
  added 42.7 ms median to an approximately one-second command; a committed synthetic 10k×768 release
  fixture measures a 20.5 ms median SQLite load plus 6.1 ms search@120 (~26.6 ms total, ~30 MiB).
  usearch remains automatic at/above 10k and `--exact` forces the oracle in every mode. (ADR 0019/G11)
- **Agent search uses a measured context budget instead of quota padding.** The bundled Claude Code/pi
  search skill now retrieves 10 exact+cross-encoded full-body candidates (down from 20), presents only
  nonredundant grade≥2 evidence (at most 6 notes), and never fills with tangential hits. It permits one
  BM25-or-vector fallback only when no first-pass candidate is useful and no longer defaults to
  `--min-score`, which forced the cross-encoder to score the whole pool. Across five grounded queries,
  primary-answer recall stayed 5/5, MRR rose 0.829→0.833, candidate-body estimates fell 39,096→20,267
  tokens (−48.16%), aggregate latency fell 12.84→9.44s (−26.45%), and the skill prompt itself shrank
  28.67%. Re-run `vagus skills install --agent <claude|pi>` after upgrading. (ADR 0012/G19)

### Fixed

- Index repair no longer stops at SQLite/Tantivy. Forced `reindex --since` refreshes now persist their
  in-memory usearch additions/removals even when no file was classified new/changed/deleted, fixing a
  reproduced 4,381-embedding/4,361-vector divergence. Ordinary incremental indexing also bypasses
  matching mtime/hash shortcuts for chunk rows left without embeddings by an interrupted prior run,
  retrying the complete replacement path automatically. (ADRs 0019/0022; G5/G26)
- Adaptive context trimming now fails open rather than crossing any note with a top-three BM25 or
  cosine source hit, including when that champion rank belongs to a folded sibling chunk. Exact
  cosine and RRF ties use stable opaque keys instead of randomized map iteration, and `--smart
  --exact` now honors the exact-oracle flag above the automatic cutoff. Scores, `rrf()`, survivor
  order, and serialized Hit fields are unchanged. (ADRs 0003/0023; G8/G9d)
- Derived data and model-cache paths are now checked with shared alias-aware resolution before any
  command can create state, closing relative/missing/`..`/symlink spellings of a G1 violation.
  `doctor` also rejects regular files as vaults and distinguishes complete, partial, and missing
  local model snapshots without turning an interrupted cache into a surprise download.

## [0.10.0] — 2026-07-29

### Added

- **Context-tidy adaptive search results.** Plain tier-0 hybrid note search now treats `--limit` as a
  ceiling rather than a quota: when a guarded robust RRF score knee separates a high-signal prefix
  from a real low-signal tail, vagus drops only that suffix without reordering, backfilling, changing
  scores, or touching `rrf()`. Unsupported/smooth result sets fail open. `--exhaustive` restores the
  legacy fill-up-to-limit behavior. On the motivating query this reduced ten full-body candidates
  from an estimated 4,276 to 2,619 tokens (−38.75%) while retaining all consensus/disputed useful
  evidence; an 18-query development matrix reduced aggregate body characters 30.12%. (ADR 0023/G9d)
- **Mtime-windowed forced reindex.** `vagus reindex --since <duration>` (for example `10d` or `2w`)
  snapshots every Markdown path + filesystem mtime, force-refreshes matching notes across SQLite,
  Tantivy, and usearch even when cached metadata says they are unchanged, and preserves older healthy
  embeddings. New/deleted files are still reconciled across the whole vault; plain `vagus reindex`
  remains the full rebuild. This is intended for recent iCloud synchronization/repair across machines
  without paying for a whole-vault re-embed. (ADR 0022/G26)

## [0.9.0] — 2026-07-25

### Added

- **pi Agent Skills support.** `vagus skills install --agent pi` installs the bundled create-note,
  search, and process-inbox skills into `~/.pi/agent/skills` (or `$PI_CODING_AGENT_DIR/skills`), and
  `vagus skills list --agent pi` reports their status. The existing no-flag commands still target
  Claude Code, and both agents share the same embedded, idempotently installed skill files.

### Changed

- **`vagus search --rerank` is substantially faster** — the cross-encoder now scores only the top
  `(limit*2).max(16)` fused candidates instead of the whole retrieval pool (~60 → ~30 at `--limit
  15`), roughly halving its forward-pass work. Retrieval, `--since`/`--source` filtering, and
  note-dedup still run at full pool depth, so note fill is unchanged; lower-ranked hits keep their
  RRF order after the reranked prefix. Only the top candidates are now eligible to be reranked to the
  front — a deliberate recall-vs-latency tradeoff. `--min-score` still reranks the whole pool, so its
  relative-to-top floor stays meaningful. The default (no `--rerank`) `--json` shape is byte-identical;
  under `--rerank` the un-scored tail hits omit the optional `rerank` field (G9a). (ADR 0015)

### Fixed

- Empty-bodied chunks no longer waste index space with a garbage embedding. A section with no prose
  (an H1 title lead whose content lives under H2s, or an ancestor heading) produced an empty-bodied
  chunk; where the heading's tokens already survive in a descendant chunk's breadcrumb, that empty
  chunk is now dropped. A **bodyless leaf heading** (a placeholder section like `## Open Questions`
  with nothing under it, and a bare `# Foo` stub) is instead kept as a heading-only chunk — its
  heading becomes the body — so the heading text stays searchable (previously it rode along only as
  an empty-bodied chunk's `heading` field; dropping such chunks outright would have removed those
  tokens from full-text search). A truly contentless note (no heading, no prose) now indexes nothing
  instead of injecting an empty vector. A one-time auto-reindex applies this on upgrade.

## [0.8.0] — 2026-07-08

### Added

- `vagus tick` and `vagus fame`: local usage counts for notes, recorded by the `/search` skill when
  it presents results; survive reindex, follow `vagus file` moves, never touch the vault (ADR 0021).
  Builtin `tick`/`fame` shadow any same-named plugins. Re-run `vagus skills install` to pick up the
  skill change.

## [0.7.0] — 2026-06-09

### Changed

- **`vagus search --limit N` now returns N distinct notes** instead of N chunks (ADR 0020). Each
  note appears once as its best-ranked chunk, with a `siblings` count of the other ranked chunks
  folded into it (omitted when zero, so single-chunk hits are unchanged). Previously a long note
  matching broadly could fill several of the top slots, so "10 hits" might span only 3–4 notes.
  Ranking itself is untouched — dedup is a post-rank stage like the `--since`/`--source` filters.

### Added

- `vagus search --chunks`: raw chunk-level hits — `--limit` counts chunks, the pre-0.7 behavior.
  Output (including `--json`) is byte-identical to v0.6.1.

## [0.6.1] — 2026-06-07

### Added

- **Embedded vector index: usearch HNSW**, statically linked into the single binary (ADR 0019). Semantic
  and hybrid search now rank via an approximate-nearest-neighbour index instead of a brute-force scan,
  giving real headroom as the vault grows. The `.usearch` sidecar lives outside iCloud and is a
  rebuildable cache of the authoritative f32 vectors — upgrading **backfills it from existing embeddings
  with no re-embed and no reindex**.
- `vagus search --exact`: force exact brute-force semantic search (100% recall) instead of the
  approximate index — the ground-truth escape hatch.
- `vagus doctor` reports the usearch index health (vector count vs embedded chunks, G5 cross-check), and
  `vagus status` shows the sidecar path + size. `vagus file --stats` gains a `vector_ms` timing.

## [0.5.0] — 2026-05-31

### Added

- Multi-agent / worktree guardrails (ADR 0018): worktree-per-agent isolation as a convention
  (`worktree.baseRef = fresh`), a `git-guard` hook that blocks direct commits/pushes to `main`, a
  `worktree-janitor` that lists/prunes merged worktrees, a soft commit-time breadcrumb nudge, and a PR
  template. Documented as guardrails G21–G24.
- This `CHANGELOG.md`, plus a `CLAUDE.md` convention to run `cargo fmt` before pushing and to record
  meaningful work here.
- `vagus search --timings`: print a per-stage wall-clock breakdown (rewrite/embed/rerank load +
  compute, fuse, total) to stderr for `--smart`/`--rerank`. A diagnostic + regression guard; stdout
  and the `--json` Hit shape are unchanged (G9a).

### Changed

- `vagus search --smart` is substantially faster — **~9.5 s → ~5 s on a cold query and ~2.3 s on a
  repeat** on a small vault, with ranking (RRF + rerank) unchanged. Four changes (ADR 0016):
  - The embedder and cross-encoder reranker now load on background threads that overlap the local
    LLM's query-expansion decode, so their cold loads (~2 s embedder + ~0.15 s reranker) no longer sit
    serially on the critical path. Not a daemon — the threads are joined within the one-shot process
    (G14).
  - On macOS the quantized rewriter now decodes on the **Apple GPU via candle's Metal backend** (~2.5×
    faster decode), falling back to CPU if Metal can't initialize. macOS-only; Linux/lean builds are
    unchanged, and the binary stays self-contained (system frameworks only — G13).
  - The deterministic query expansion is **cached** (`meta.db`, keyed on query + model identity +
    sampling params), so a repeat query skips the LLM entirely.
  - The rewriter's token ceiling is capped (512 → 192) to bound a pathological non-terminating
    generation; real output is never clipped.

## [0.4.0] — 2026-05-30

- M3 Opus `/search` skill (tier-2 reranking), `search --since`/`--source` frontmatter filters
  (ADR 0017), and `vagus file --stats` per-step timing. See git history for detail; entries before this
  release predate the changelog.

[Unreleased]: https://github.com/vasovagal/vagus/compare/v0.15.1...HEAD
[0.15.1]: https://github.com/vasovagal/vagus/compare/v0.15.0...v0.15.1
[0.15.0]: https://github.com/vasovagal/vagus/compare/v0.14.1...v0.15.0
[0.14.1]: https://github.com/vasovagal/vagus/compare/v0.14.0...v0.14.1
[0.14.0]: https://github.com/vasovagal/vagus/compare/v0.13.1...v0.14.0
[0.13.1]: https://github.com/vasovagal/vagus/compare/v0.13.0...v0.13.1
[0.13.0]: https://github.com/vasovagal/vagus/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/vasovagal/vagus/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/vasovagal/vagus/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/vasovagal/vagus/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/vasovagal/vagus/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/vasovagal/vagus/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/vasovagal/vagus/compare/v0.6.1...v0.7.0
[0.6.1]: https://github.com/vasovagal/vagus/compare/v0.5.0...v0.6.1
[0.5.0]: https://github.com/vasovagal/vagus/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/vasovagal/vagus/releases/tag/v0.4.0
