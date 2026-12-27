use std::io;
use std::num::ParseIntError;
use std::path::{Path, PathBuf};

use fastembed::{RerankInitOptions, RerankerModel, TextRerank};
use thiserror::Error;

use crate::path_error::{PathError, at};
use crate::util::ensure;

type Cause = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("rerank context must be an integer")]
    ContextNotInteger(#[source] ParseIntError),
    #[error("rerank context must be between 0 and {MAX_CONTEXT_RADIUS}")]
    ContextOutOfRange,
    #[error("reading cached reranker revision for widened context")]
    ReadRevision(#[source] io::Error),
    #[error("invalid cached reranker revision")]
    InvalidRevision,
    #[error("parsing reranker config {}", path.display())]
    ParseConfig {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("reranker config has no integer max_position_embeddings")]
    NoCapacity,
    #[error(
        "reranker model supports {capacity} positions, but widened context requires {required}"
    )]
    Capacity { capacity: usize, required: usize },
    #[error("reranker tokenizer has no truncation policy")]
    NoTruncationPolicy,
    #[error("reranker tokenizer did not apply the {max_length}-token budget")]
    BudgetNotApplied { max_length: usize },
    #[error("reranker tokenizer removed the matched center from its encoded input")]
    CenterRemoved,
    #[error("reranker tokenizer unexpectedly truncated a fitted context document")]
    UnexpectedTruncation,
    #[error(transparent)]
    Path(#[from] PathError),
    #[error(transparent)]
    Model(Cause),
}

type Result<T> = std::result::Result<T, Error>;

// One or two chunks a side cover a section seam without turning each candidate into a whole note.
pub const MAX_CONTEXT_RADIUS: usize = 2;
pub const MODEL_ID: &str = "jinaai/jina-reranker-v1-turbo-en";

// fastembed clamps this model to 512, whatever it is asked for.
const LEGACY_MAX_LENGTH: usize = 512;
// A normal chunk is about 900 tokens; the rest is room for the query and the special tokens.
const TOKENS_PER_CHUNK_SLOT: usize = 1024;
const MODEL_MAX_LENGTH: usize = 8192;
const MODEL_CACHE_DIR: &str = "models--jinaai--jina-reranker-v1-turbo-en";
const WINDOW_SEPARATOR: &str = "\n\n";

pub fn parse_context_radius(raw: &str) -> Result<usize> {
    let radius: usize = raw.parse().map_err(Error::ContextNotInteger)?;
    if radius <= MAX_CONTEXT_RADIUS {
        Ok(radius)
    } else {
        Err(Error::ContextOutOfRange)
    }
}

fn max_length_for(radius: usize) -> Result<usize> {
    if radius > MAX_CONTEXT_RADIUS {
        return Err(Error::ContextOutOfRange);
    }
    if radius == 0 {
        Ok(LEGACY_MAX_LENGTH)
    } else {
        Ok((TOKENS_PER_CHUNK_SLOT * (2 * radius + 1)).min(MODEL_MAX_LENGTH))
    }
}

pub fn policy_id(radius: usize) -> Result<String> {
    Ok(format!(
        "capped_prefix_context_{radius}_tokenizer_max_{}",
        max_length_for(radius)?
    ))
}

// An unknown model revision is refused rather than sent a tensor longer than it was built for.
fn verify_model_capacity(cache_dir: &Path, required: usize) -> Result<()> {
    let repo = cache_dir.join(MODEL_CACHE_DIR);
    let revision = std::fs::read_to_string(repo.join("refs/main")).map_err(Error::ReadRevision)?;
    let revision = revision.trim();
    ensure(
        !revision.is_empty()
            && revision
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        Error::InvalidRevision,
    )?;
    let config_path = repo.join("snapshots").join(revision).join("config.json");
    let config: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&config_path).map_err(at("reading reranker config", &config_path))?,
    )
    .map_err(|source| Error::ParseConfig {
        path: config_path,
        source,
    })?;
    let capacity = config["max_position_embeddings"]
        .as_u64()
        .ok_or(Error::NoCapacity)? as usize;
    ensure(capacity >= required, Error::Capacity { capacity, required })
}

pub struct Reranker {
    model: TextRerank,
    context_radius: usize,
    max_length: usize,
    batch_size: Option<usize>,
}

impl Reranker {
    pub fn new(cache_dir: &Path, context_radius: usize) -> Result<Self> {
        let max_length = max_length_for(context_radius)?;
        let opts = RerankInitOptions::new(RerankerModel::JINARerankerV1TurboEn)
            .with_cache_dir(cache_dir.to_path_buf())
            .with_max_length(max_length)
            .with_show_download_progress(true);
        let mut model = TextRerank::try_new(opts).map_err(|e| Error::Model(e.into()))?;

        // fastembed clamps to 512 from the tokenizer's metadata, although this model supports 8192.
        let loaded_max = model
            .tokenizer
            .get_truncation()
            .ok_or(Error::NoTruncationPolicy)?
            .max_length;
        if max_length > LEGACY_MAX_LENGTH {
            verify_model_capacity(cache_dir, max_length)?;
        }
        if loaded_max != max_length {
            let mut truncation = model
                .tokenizer
                .get_truncation()
                .cloned()
                .ok_or(Error::NoTruncationPolicy)?;
            truncation.max_length = max_length;
            model
                .tokenizer
                .with_truncation(Some(truncation))
                .map_err(Error::Model)?;
        }
        ensure(
            model
                .tokenizer
                .get_truncation()
                .is_some_and(|p| p.max_length == max_length),
            Error::BudgetNotApplied { max_length },
        )?;

        Ok(Self {
            model,
            context_radius,
            max_length,
            // Padding would bring several long documents to one length and raise peak memory.
            batch_size: (context_radius > 0).then_some(1),
        })
    }

    pub fn context_radius(&self) -> usize {
        self.context_radius
    }

    // A neighbour is added only while the untruncated pair fits, so that truncation can never drop
    // the matched chunk.
    pub fn prepare_context(
        &self,
        query: &str,
        center: &str,
        before: &[&str],
        after: &[&str],
    ) -> Result<String> {
        if self.context_radius == 0 {
            return Ok(center.to_owned());
        }

        // Truncation is off so that every check sees the true length.
        let mut measuring = self.model.tokenizer.clone();
        measuring.with_truncation(None).map_err(Error::Model)?;
        measuring.with_padding(None);
        let fitted = fit_context(center, before, after, self.max_length, |document| {
            measuring
                .encode((query, document), true)
                .map(|encoding| encoding.len())
                .map_err(Error::Model)
        })?;

        // An oversized chunk must still keep at least one of its own tokens.
        let encoded = self
            .model
            .tokenizer
            .encode((query, fitted.document.as_str()), true)
            .map_err(Error::Model)?;
        let document_tokens = encoded
            .get_sequence_ids()
            .into_iter()
            .filter(|sequence| *sequence == Some(1))
            .count();
        ensure(
            document_tokens > 0 || center.trim().is_empty(),
            Error::CenterRemoved,
        )?;
        if fitted.center_fits {
            ensure(
                encoded.len() == fitted.encoded_len && fitted.encoded_len <= self.max_length,
                Error::UnexpectedTruncation,
            )?;
        }
        Ok(fitted.document)
    }

    // Returns raw logits, which are meaningful for order only.
    pub fn rerank(&mut self, query: &str, docs: &[String]) -> Result<Vec<(usize, f32)>> {
        let refs: Vec<&str> = docs.iter().map(String::as_str).collect();
        let results = self
            .model
            .rerank(query, &refs, false, self.batch_size)
            .map_err(|e| Error::Model(e.into()))?;
        Ok(results.into_iter().map(|r| (r.index, r.score)).collect())
    }
}

struct FittedContext {
    document: String,
    encoded_len: usize,
    center_fits: bool,
}

fn fit_context<F>(
    center: &str,
    before: &[&str],
    after: &[&str],
    max_length: usize,
    mut encoded_len: F,
) -> Result<FittedContext>
where
    F: FnMut(&str) -> Result<usize>,
{
    let center_len = encoded_len(center)?;
    if center_len > max_length {
        return Ok(FittedContext {
            document: center.to_owned(),
            encoded_len: center_len,
            center_fits: false,
        });
    }

    let mut kept_before: Vec<&str> = Vec::new();
    let mut kept_after: Vec<&str> = Vec::new();
    let mut document = center.to_owned();
    let mut fitted_len = center_len;
    let mut before_open = true;
    let mut after_open = true;

    // A neighbour that doesn't fit is never skipped to reach a farther one.
    for distance in 0..before.len().max(after.len()) {
        if before_open {
            if let Some(neighbor) = before
                .len()
                .checked_sub(1 + distance)
                .and_then(|index| before.get(index))
            {
                let mut candidate_before = kept_before.clone();
                candidate_before.insert(0, neighbor);
                let candidate = render_context(&candidate_before, center, &kept_after);
                let candidate_len = encoded_len(&candidate)?;
                if candidate_len <= max_length {
                    kept_before = candidate_before;
                    document = candidate;
                    fitted_len = candidate_len;
                } else {
                    before_open = false;
                }
            } else {
                before_open = false;
            }
        }

        if after_open {
            if let Some(neighbor) = after.get(distance) {
                let mut candidate_after = kept_after.clone();
                candidate_after.push(neighbor);
                let candidate = render_context(&kept_before, center, &candidate_after);
                let candidate_len = encoded_len(&candidate)?;
                if candidate_len <= max_length {
                    kept_after = candidate_after;
                    document = candidate;
                    fitted_len = candidate_len;
                } else {
                    after_open = false;
                }
            } else {
                after_open = false;
            }
        }
    }

    Ok(FittedContext {
        document,
        encoded_len: fitted_len,
        center_fits: true,
    })
}

fn render_context(before: &[&str], center: &str, after: &[&str]) -> String {
    let mut parts = Vec::with_capacity(before.len() + 1 + after.len());
    parts.extend_from_slice(before);
    parts.push(center);
    parts.extend_from_slice(after);
    parts.join(WINDOW_SEPARATOR)
}

pub fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::testdir::TempDir;

    fn words(document: &str) -> Result<usize> {
        Ok(document.split_whitespace().count())
    }

    #[test]
    fn context_radius_parser_and_budgets_are_bounded() {
        assert_eq!(parse_context_radius("0").unwrap(), 0);
        assert_eq!(parse_context_radius("2").unwrap(), 2);
        assert!(parse_context_radius("3").is_err());
        assert!(parse_context_radius("nope").is_err());
        assert_eq!(max_length_for(0).unwrap(), 512);
        assert_eq!(max_length_for(1).unwrap(), 3072);
        assert_eq!(max_length_for(2).unwrap(), 5120);
        assert_eq!(
            policy_id(1).unwrap(),
            "capped_prefix_context_1_tokenizer_max_3072"
        );
        assert!(max_length_for(3).is_err());
    }

    #[test]
    fn widened_capacity_check_is_revision_specific_and_fail_closed() {
        let temp = TempDir::new("rerank-capacity");
        let repo = temp.path().join(MODEL_CACHE_DIR);
        let revision = "abc123";
        std::fs::create_dir_all(repo.join("refs")).unwrap();
        std::fs::create_dir_all(repo.join("snapshots").join(revision)).unwrap();
        std::fs::write(repo.join("refs/main"), revision).unwrap();
        let config = repo.join("snapshots").join(revision).join("config.json");
        std::fs::write(&config, r#"{"max_position_embeddings":8192}"#).unwrap();
        assert!(verify_model_capacity(temp.path(), 5120).is_ok());
        std::fs::write(&config, r#"{"max_position_embeddings":2048}"#).unwrap();
        assert!(verify_model_capacity(temp.path(), 3072).is_err());
        std::fs::write(repo.join("refs/main"), "../escape").unwrap();
        assert!(verify_model_capacity(temp.path(), 512).is_err());
    }

    #[test]
    fn planner_keeps_natural_order_while_growing_center_out() {
        let fitted = fit_context(
            "center",
            &["previous two", "previous one"],
            &["next one", "next two"],
            20,
            words,
        )
        .unwrap();
        assert_eq!(
            fitted.document,
            "previous two\n\nprevious one\n\ncenter\n\nnext one\n\nnext two"
        );
        assert!(fitted.center_fits);
    }

    #[test]
    fn oversized_neighbor_cannot_push_center_out_of_encoded_budget() {
        let huge = "previous ".repeat(100);
        let fitted = fit_context(
            "CENTER_MARKER answer",
            &[huge.as_str()],
            &["next context"],
            8,
            |document| Ok(3 + document.split_whitespace().count()),
        )
        .unwrap();
        assert_eq!(fitted.document, "CENTER_MARKER answer\n\nnext context");
        assert!(fitted.encoded_len <= 8);
        assert!(fitted.document.contains("CENTER_MARKER answer"));
    }

    #[test]
    fn planner_never_skips_an_oversized_nearest_neighbor() {
        let huge = "too-large ".repeat(20);
        let fitted =
            fit_context("center", &["far previous", huge.as_str()], &[], 5, words).unwrap();
        assert_eq!(fitted.document, "center");
    }

    #[test]
    fn center_over_budget_is_returned_alone() {
        let center = "center ".repeat(20);
        let fitted = fit_context(&center, &["before"], &["after"], 5, words).unwrap();
        assert_eq!(fitted.document, center);
        assert!(!fitted.center_fits);
        assert!(fitted.encoded_len > 5);
    }
}
