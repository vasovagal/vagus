use std::path::{Path, PathBuf};

use thiserror::Error;
use usearch::{Index, IndexOptions, MetricKind, ScalarKind};

use crate::config::{Config, EMBED_DIMS};
use crate::db::{self, Db};
use crate::util::key_for;

type Cause = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("usearch: {action}")]
    Index { action: &'static str, source: Cause },
    #[error("usearch: {action} {}", path.display())]
    File {
        action: &'static str,
        path: PathBuf,
        source: Cause,
    },
    #[error(transparent)]
    Usearch(Cause),
    #[error(transparent)]
    Db(#[from] db::Error),
}

type Result<T> = std::result::Result<T, Error>;

const CONNECTIVITY: usize = 16;
const EXPANSION_ADD: usize = 128;
const EXPANSION_SEARCH: usize = 64;

// Below this an exact scan adds about 40 ms to a one-second command and never misses a neighbour.
pub const EXACT_SCAN_CUTOFF: usize = 10_000;

fn use_exact_scan(embedded: usize, forced: bool) -> bool {
    forced || embedded < EXACT_SCAN_CUTOFF
}

pub trait VectorIndex {
    fn search(&self, query: &[f32], k: usize) -> Result<Vec<(u64, f32)>>;
    fn backend_name(&self) -> &'static str;
    fn len(&self) -> usize;
}

fn options(dims: usize) -> IndexOptions {
    IndexOptions {
        dimensions: dims,
        metric: MetricKind::IP, // normalized vectors, so inner product is cosine
        quantization: ScalarKind::F32,
        connectivity: CONNECTIVITY,
        expansion_add: EXPANSION_ADD,
        expansion_search: EXPANSION_SEARCH,
        multi: false,
    }
}

pub struct UsearchIndex {
    index: Index,
}

impl UsearchIndex {
    pub fn view(path: &Path, dims: usize) -> Result<Self> {
        let index = Index::new(&options(dims)).map_err(|source| Error::Index {
            action: "create index",
            source: Box::new(source),
        })?;
        index
            .view(&path.to_string_lossy())
            .map_err(|source| Error::File {
                action: "view",
                path: path.to_path_buf(),
                source: Box::new(source),
            })?;
        Ok(Self { index })
    }

    pub fn open_writable(path: &Path, dims: usize) -> Result<Self> {
        let index = Index::new(&options(dims)).map_err(|source| Error::Index {
            action: "create index",
            source: Box::new(source),
        })?;
        if path.exists() {
            index
                .load(&path.to_string_lossy())
                .map_err(|source| Error::File {
                    action: "load",
                    path: path.to_path_buf(),
                    source: Box::new(source),
                })?;
        }
        Ok(Self { index })
    }

    pub fn rebuild_from_db(db: &Db, dims: usize) -> Result<Self> {
        let all = db.all_embeddings()?;
        let index = Index::new(&options(dims)).map_err(|source| Error::Index {
            action: "create index",
            source: Box::new(source),
        })?;
        index
            .reserve(all.len().max(1))
            .map_err(|source| Error::Usearch(Box::new(source)))?;
        for (id, vec) in &all {
            if vec.len() == dims {
                index
                    .add(key_for(id), vec)
                    .map_err(|source| Error::Usearch(Box::new(source)))?;
            }
        }
        Ok(Self { index })
    }

    fn ensure_capacity(&self, additional: usize) -> Result<()> {
        let needed = self.index.size() + additional;
        if needed > self.index.capacity() {
            self.index
                .reserve(needed.next_power_of_two().max(1024))
                .map_err(|source| Error::Usearch(Box::new(source)))?;
        }
        Ok(())
    }

    pub fn add(&self, key: u64, vec: &[f32]) -> Result<()> {
        self.ensure_capacity(1)?;
        self.index.add(key, vec).map_err(|source| Error::Index {
            action: "add",
            source: Box::new(source),
        })?;
        Ok(())
    }

    // An absent key is fine: usearch returns 0.
    pub fn remove(&self, key: u64) -> Result<()> {
        self.index.remove(key).map_err(|source| Error::Index {
            action: "remove",
            source: Box::new(source),
        })?;
        Ok(())
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.index
            .save(&path.to_string_lossy())
            .map_err(|source| Error::File {
                action: "save",
                path: path.to_path_buf(),
                source: Box::new(source),
            })?;
        Ok(())
    }
}

impl VectorIndex for UsearchIndex {
    fn search(&self, query: &[f32], k: usize) -> Result<Vec<(u64, f32)>> {
        if self.index.size() == 0 || k == 0 {
            return Ok(Vec::new());
        }
        let m = self.index.search(query, k).map_err(|source| Error::Index {
            action: "search",
            source: Box::new(source),
        })?;
        let mut hits: Vec<(u64, f32)> = m
            .keys
            .into_iter()
            .zip(m.distances)
            .map(|(key, dist)| (key, 1.0 - dist)) // usearch's IP distance is 1 - dot
            .collect();
        // usearch doesn't order equal distances, so this matches the exact scan's order.
        hits.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(hits)
    }

    fn backend_name(&self) -> &'static str {
        "usearch"
    }

    fn len(&self) -> usize {
        self.index.size()
    }
}

pub struct BruteForceIndex {
    keys: Vec<u64>,
    mat: Vec<f32>, // row-major, keys.len() x dims
    dims: usize,
}

impl BruteForceIndex {
    pub fn load(db: &Db, dims: usize) -> Result<Self> {
        let all = db.all_embeddings()?;
        let mut keys = Vec::with_capacity(all.len());
        let mut mat = Vec::with_capacity(all.len() * dims);
        for (id, v) in all {
            if v.len() == dims {
                keys.push(key_for(&id));
                mat.extend_from_slice(&v);
            }
        }
        Ok(Self { keys, mat, dims })
    }
}

impl VectorIndex for BruteForceIndex {
    fn search(&self, query: &[f32], k: usize) -> Result<Vec<(u64, f32)>> {
        if self.keys.is_empty() || k == 0 || query.len() != self.dims {
            return Ok(Vec::new());
        }
        let mut scored: Vec<(u64, f32)> = self
            .keys
            .iter()
            .enumerate()
            .map(|(i, &key)| {
                let row = &self.mat[i * self.dims..(i + 1) * self.dims];
                let dot: f32 = row.iter().zip(query).map(|(a, b)| a * b).sum();
                (key, dot)
            })
            .collect();
        let k = k.min(scored.len());
        let cmp = |a: &(u64, f32), b: &(u64, f32)| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0));
        if k < scored.len() {
            scored.select_nth_unstable_by(k, cmp);
            scored.truncate(k);
        }
        scored.sort_by(cmp);
        Ok(scored)
    }

    fn backend_name(&self) -> &'static str {
        "exact"
    }

    fn len(&self) -> usize {
        self.keys.len()
    }
}

// Any sidecar error falls back to an exact scan: SQLite always holds every vector.
pub fn open_for_search(cfg: &Config, db: &Db, exact: bool) -> Result<Box<dyn VectorIndex>> {
    let path = cfg.vector_path();
    let embedded = db.count("SELECT count(*) FROM chunks WHERE embedding IS NOT NULL")? as usize;
    if !use_exact_scan(embedded, exact) && path.exists() {
        match UsearchIndex::view(&path, EMBED_DIMS) {
            Ok(idx) => return Ok(Box::new(idx)),
            Err(error) => eprintln!("vagus: scanning every vector: {error}"),
        }
    }
    Ok(Box::new(BruteForceIndex::load(db, EMBED_DIMS)?))
}

pub fn backend_name_for_search(cfg: &Config, db: &Db, exact: bool) -> Result<&'static str> {
    Ok(open_for_search(cfg, db, exact)?.backend_name())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn personal_scale_prefers_exact_scan_until_cutoff() {
        assert!(use_exact_scan(0, false));
        assert!(use_exact_scan(EXACT_SCAN_CUTOFF - 1, false));
        assert!(!use_exact_scan(EXACT_SCAN_CUTOFF, false));
        assert!(use_exact_scan(EXACT_SCAN_CUTOFF, true));
        assert!(use_exact_scan(1_000_000, true));
    }

    fn normalize(v: &mut [f32]) {
        let n: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if n > 0.0 {
            for x in v.iter_mut() {
                *x /= n;
            }
        }
    }

    fn fixture(n: usize, dims: usize) -> Vec<(u64, Vec<f32>)> {
        let mut out = Vec::with_capacity(n);
        let mut state: u64 = 0x9e3779b97f4a7c15;
        for i in 0..n {
            let mut v = vec![0.0f32; dims];
            for x in v.iter_mut() {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                *x = ((state >> 40) as f32 / (1u64 << 24) as f32) - 0.5;
            }
            normalize(&mut v);
            out.push((i as u64 + 1, v));
        }
        out
    }

    fn brute_topk(data: &[(u64, Vec<f32>)], q: &[f32], k: usize) -> Vec<u64> {
        let mut s: Vec<(u64, f32)> = data
            .iter()
            .map(|(key, v)| (*key, v.iter().zip(q).map(|(a, b)| a * b).sum::<f32>()))
            .collect();
        s.sort_by(|a, b| b.1.total_cmp(&a.1));
        s.into_iter().take(k).map(|(key, _)| key).collect()
    }

    #[test]
    fn usearch_recall_and_cosine_sign_match_exact_oracle() {
        let dims = 64;
        let data = fixture(3_000, dims);

        let index = Index::new(&options(dims)).unwrap();
        index.reserve(data.len()).unwrap();
        for (key, v) in &data {
            index.add(*key, v).unwrap();
        }
        let usearch = UsearchIndex { index };

        let mut total = 0usize;
        let mut hit = 0usize;
        for (qkey, q) in data.iter().take(50) {
            let exact = brute_topk(&data, q, 10);
            let got = usearch.search(q, 10).unwrap();
            let (top_key, top_cos) = got[0];
            assert_eq!(
                top_key, *qkey,
                "nearest neighbour of a stored vector is itself"
            );
            assert!(
                (top_cos - 1.0).abs() < 1e-3,
                "self-cosine should be ≈1, got {top_cos} (sign/conversion bug?)"
            );
            let got_keys: Vec<u64> = got.iter().map(|(key, _)| *key).collect();
            for key in &exact {
                total += 1;
                if got_keys.contains(key) {
                    hit += 1;
                }
            }
        }
        let recall = hit as f32 / total as f32;
        assert!(recall >= 0.98, "recall@10 = {recall} (< 0.98)");
    }

    // Timing evidence for the cutoff: cargo test --release benchmark_exact_backend_at_cutoff --
    // --ignored --nocapture
    #[test]
    #[ignore = "manual vector-cutoff benchmark"]
    fn benchmark_exact_backend_at_cutoff() {
        use std::time::Instant;

        use crate::util::testdir::TempDir;

        let data = fixture(EXACT_SCAN_CUTOFF, EMBED_DIMS);
        let dir = TempDir::new("vector-cutoff-benchmark");
        let db = Db::open(&dir.path().join("meta.db")).unwrap();
        db.upsert_file("fixture.md", 1.0, "fixture", 1).unwrap();
        let tx = db.conn.unchecked_transaction().unwrap();
        {
            let mut insert = tx
                .prepare(
                    "INSERT INTO chunks(id,path,ord,kind,heading_path,body,embedding,vec_key)
                     VALUES(?1,'fixture.md',?2,0,'fixture','fixture',?3,?4)",
                )
                .unwrap();
            for (ord, (key, vector)) in data.iter().enumerate() {
                let id = format!("{key:016x}{:048x}", 0);
                let bytes: Vec<u8> = vector
                    .iter()
                    .flat_map(|value| value.to_le_bytes())
                    .collect();
                insert
                    .execute(rusqlite::params![id, ord as i64, bytes, *key as i64])
                    .unwrap();
            }
        }
        tx.commit().unwrap();

        let started = Instant::now();
        let exact = BruteForceIndex::load(&db, EMBED_DIMS).unwrap();
        let load_ms = started.elapsed().as_secs_f64() * 1000.0;
        let query = &data[7].1;
        let mut samples = Vec::new();
        for _ in 0..21 {
            let started = Instant::now();
            assert_eq!(exact.search(query, 120).unwrap().len(), 120);
            samples.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        samples.sort_by(f64::total_cmp);
        let median_search_ms = samples[samples.len() / 2];
        eprintln!(
            "exact cutoff benchmark: vectors={} dims={} matrix_mib={:.1} sqlite_load_ms={load_ms:.3} median_search120_ms={median_search_ms:.3} load_plus_search_ms={:.3}",
            EXACT_SCAN_CUTOFF,
            EMBED_DIMS,
            EXACT_SCAN_CUTOFF * EMBED_DIMS * 4 / 1024 / 1024,
            load_ms + median_search_ms
        );
    }

    #[test]
    fn usearch_equal_scores_break_ties_by_stable_key() {
        let index = Index::new(&options(2)).unwrap();
        index.reserve(3).unwrap();
        for key in [9, 3, 7] {
            index.add(key, &[1.0, 0.0]).unwrap();
        }
        let ann = UsearchIndex { index };
        assert_eq!(ann.backend_name(), "usearch");
        let got = ann.search(&[1.0, 0.0], 3).unwrap();
        assert_eq!(
            got.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
            [3, 7, 9]
        );
    }

    #[test]
    fn brute_force_equal_scores_break_ties_by_stable_key() {
        let exact = BruteForceIndex {
            keys: vec![9, 3, 7],
            mat: vec![1.0, 0.0, 1.0, 0.0, 1.0, 0.0],
            dims: 2,
        };
        assert_eq!(exact.backend_name(), "exact");
        let got = exact.search(&[1.0, 0.0], 3).unwrap();
        assert_eq!(
            got.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
            [3, 7, 9]
        );
    }

    #[test]
    fn brute_force_matches_oracle_exactly() {
        let dims = 64;
        let data = fixture(500, dims);
        let bf = BruteForceIndex {
            keys: data.iter().map(|(k, _)| *k).collect(),
            mat: data.iter().flat_map(|(_, v)| v.clone()).collect(),
            dims,
        };
        let (_, q) = &data[7];
        let exact = brute_topk(&data, q, 10);
        let got: Vec<u64> = bf
            .search(q, 10)
            .unwrap()
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(got, exact, "brute-force backend must be exact");
    }
}
