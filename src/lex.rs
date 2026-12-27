//! Full-text (BM25) index via tantivy.
//!
//! tantivy has no in-place update: per changed file we `delete_term` on the exact `path` term, then
//! re-`add_document` the file's chunks, then a single `commit()` (guardrail G6). The index is keyed
//! by the same vault-relative `path` and `chunk_id` as the SQLite store so the two stay consistent
//! off one hash-diff (G5).

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use tantivy::TantivyError;
use tantivy::collector::TopDocs;
use tantivy::directory::error::OpenDirectoryError;
use tantivy::query::QueryParser;
use tantivy::schema::{
    Field, IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing, TextOptions, Value,
};
use tantivy::{DocAddress, Index, IndexWriter, ReloadPolicy, TantivyDocument, Term, doc};

use thiserror::Error;

use crate::chunk::Chunk;
use crate::path_error::{PathError, at};

#[derive(Debug, Error)]
pub enum Error {
    #[error("opening tantivy dir {}", path.display())]
    OpenDir {
        path: PathBuf,
        source: OpenDirectoryError,
    },
    #[error("open_or_create tantivy index")]
    OpenIndex(#[source] TantivyError),
    #[error(transparent)]
    Path(#[from] PathError),
    #[error(transparent)]
    Tantivy(#[from] TantivyError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

type Result<T> = std::result::Result<T, Error>;

const WRITER_HEAP: usize = 50_000_000;

struct Fields {
    path: Field,
    chunk_id: Field,
    heading: Field,
    body: Field,
}

pub struct Lex {
    index: Index,
    fields: Fields,
}

fn schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    // `path`: exact single-token string, indexed so we can delete-by-term.
    let path = b.add_text_field("path", STRING);
    // `chunk_id`: stored so search can retrieve it and join back to SQLite.
    let chunk_id = b.add_text_field("chunk_id", STRING | STORED);
    let text_opts = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("en_stem")
            .set_index_option(IndexRecordOption::WithFreqsAndPositions),
    );
    let heading = b.add_text_field("heading", text_opts.clone());
    let body = b.add_text_field("body", text_opts);
    let schema = b.build();
    (
        schema,
        Fields {
            path,
            chunk_id,
            heading,
            body,
        },
    )
}

impl Lex {
    pub fn open(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir).map_err(at("creating", &dir))?;
        let (schema, fields) = schema();
        let mmap =
            tantivy::directory::MmapDirectory::open(dir).map_err(|source| Error::OpenDir {
                path: dir.to_path_buf(),
                source,
            })?;
        let index = Index::open_or_create(mmap, schema).map_err(Error::OpenIndex)?;
        Ok(Self { index, fields })
    }

    pub fn writer(&self) -> Result<IndexWriter> {
        Ok(self.index.writer(WRITER_HEAP)?)
    }

    /// Delete a file's existing docs (by exact path term).
    pub fn delete_file(&self, writer: &IndexWriter, path: &str) {
        writer.delete_term(Term::from_field_text(self.fields.path, path));
    }

    /// Delete-then-add a file's chunks. Caller commits once after a batch.
    pub fn replace_file(&self, writer: &IndexWriter, path: &str, chunks: &[Chunk]) -> Result<()> {
        writer.delete_term(Term::from_field_text(self.fields.path, path));
        for c in chunks {
            writer.add_document(doc!(
                self.fields.path => path,
                self.fields.chunk_id => c.id.as_str(),
                self.fields.heading => c.heading_path.as_str(),
                self.fields.body => c.body.as_str(),
            ))?;
        }
        Ok(())
    }

    /// BM25 search over body + heading. Returns (chunk_id, bm25_score) in rank order (best first).
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<(String, f32)>> {
        let reader = self.index.reader()?;
        let searcher = reader.searcher();
        // OR-by-default (QueryParser default): better recall; BM25 ranks, and RRF fuses with the
        // semantic side. The fallback below only handles parse errors from query punctuation.
        let parser =
            QueryParser::for_index(&self.index, vec![self.fields.body, self.fields.heading]);

        let parsed = match parser.parse_query(query) {
            Ok(q) => q,
            Err(_) => {
                // Sanitize: keep alphanumerics + spaces, OR the terms.
                let safe: String = query
                    .chars()
                    .map(|c| if c.is_alphanumeric() { c } else { ' ' })
                    .collect();
                let or_parser = QueryParser::for_index(
                    &self.index,
                    vec![self.fields.body, self.fields.heading],
                );
                match or_parser.parse_query(safe.trim()) {
                    Ok(q) => q,
                    Err(_) => return Ok(vec![]),
                }
            }
        };

        // 0.26: plain TopDocs is not a Collector; pick an ordering (relevance).
        let hits: Vec<(f32, DocAddress)> = searcher.search(
            &*parsed,
            &TopDocs::with_limit(limit.max(1)).order_by_score(),
        )?;
        let mut out = Vec::with_capacity(hits.len());
        for (score, addr) in hits {
            let doc: TantivyDocument = searcher.doc(addr)?;
            if let Some(id) = doc.get_first(self.fields.chunk_id).and_then(|v| v.as_str()) {
                out.push((id.to_string(), score));
            }
        }
        Ok(out)
    }

    /// Live (non-deleted) documents across committed segments. Compared with SQLite's chunk count to
    /// detect BM25 docs stranded by an interrupted run (ADR 0029).
    pub fn num_docs(&self) -> Result<u64> {
        Ok(self
            .index
            .searchable_segment_metas()?
            .iter()
            .map(|meta| u64::from(meta.num_docs()))
            .sum())
    }

    /// Live document count per exact `path` term across committed segments. Walks the term
    /// dictionary instead of stored fields (`path` is not stored), so the cost is one posting list per
    /// indexed note; the indexer pays it only when [`Self::num_docs`] disagrees with SQLite.
    pub fn doc_counts_by_path(&self) -> Result<HashMap<String, u64>> {
        let reader = self
            .index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        let searcher = reader.searcher();
        let mut counts: HashMap<String, u64> = HashMap::new();
        for segment in searcher.segment_readers() {
            let inverted = segment.inverted_index(self.fields.path)?;
            let mut terms = inverted.terms().stream()?;
            while terms.advance() {
                let postings = inverted
                    .read_postings_from_terminfo(terms.value(), IndexRecordOption::Basic)?;
                let live = match segment.alive_bitset() {
                    Some(alive) => postings.doc_freq_given_deletes(alive),
                    None => postings.doc_freq(),
                };
                if live > 0 {
                    let path = String::from_utf8_lossy(terms.key()).into_owned();
                    *counts.entry(path).or_default() += u64::from(live);
                }
            }
        }
        Ok(counts)
    }

    /// Segment-level stats from the tantivy index. A high segment count = fragmentation (per-file
    /// commits create segments until tantivy's merge policy consolidates them).
    pub fn segment_stats(&self) -> Result<SegmentStats> {
        let metas = self.index.searchable_segment_metas()?;
        Ok(SegmentStats {
            segments: metas.len(),
            docs: metas.iter().map(|m| m.num_docs()).sum(),
            deleted: metas.iter().map(|m| m.num_deleted_docs()).sum(),
        })
    }

    /// Force-merge all segments into one and garbage-collect the old files — physically dropping
    /// tombstoned docs. Cheap vs `reindex`: it only rewrites the inverted index, not the embeddings.
    pub fn compact(&self) -> Result<()> {
        let ids = self.index.searchable_segment_ids()?;
        let mut writer: IndexWriter = self.index.writer(WRITER_HEAP)?;
        if ids.len() > 1 {
            writer.merge(&ids).wait()?;
        }
        writer.garbage_collect_files().wait()?;
        writer.wait_merging_threads()?;
        Ok(())
    }
}

/// Tantivy segment statistics (segment count indicates fragmentation).
#[derive(Debug, Default)]
pub struct SegmentStats {
    pub segments: usize,
    pub docs: u32,
    pub deleted: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::{ChunkKind, chunk_markdown};
    use crate::util::testdir::TempDir;

    #[test]
    fn bm25_finds_projected_producer_metadata_but_not_lifecycle_fields() {
        let dir = TempDir::new("lex-producer-metadata");
        let lex = Lex::open(dir.path()).unwrap();
        let chunks = chunk_markdown(
            "transcript.md",
            concat!(
                "---\n",
                "created: 2026-08-07T12:00\n",
                "status: inbox\n",
                "corti: {\"models\":{\"asr\":{\"id\":\"nvidia/parakeet-tdt-0.6b-v3\"}}}\n",
                "---\n\n# Call\n\nordinary spoken words\n",
            ),
        );
        let metadata = chunks
            .iter()
            .find(|chunk| chunk.kind == ChunkKind::ProducerMetadata)
            .unwrap();
        let mut writer = lex.writer().unwrap();
        lex.replace_file(&writer, "transcript.md", &chunks).unwrap();
        writer.commit().unwrap();
        writer.wait_merging_threads().unwrap();

        let hits = lex.search("parakeet", 10).unwrap();
        assert_eq!(hits.first().map(|(id, _)| id), Some(&metadata.id));
        assert!(lex.search("inbox", 10).unwrap().is_empty());
    }
}
