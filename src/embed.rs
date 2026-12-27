use std::path::Path;

use fastembed::{EmbeddingModel, TextEmbedding, TextInitOptions};

use thiserror::Error;

use crate::config::{EMBED_DIMS, EMBED_MODEL};

#[derive(Debug, Error)]
#[error(transparent)]
pub struct Error(Box<dyn std::error::Error + Send + Sync>);

type Result<T> = std::result::Result<T, Error>;

// fastembed doesn't apply EmbeddingGemma's prompts itself; this one is never stored, so changing it
// needs no reindex.
const GEMMA_QUERY_PREFIX: &str = "task: search result | query: ";

// Editing a value makes incremental runs refuse until `vagus reindex`; bump `CHUNK_VERSION` with it
// to make that automatic.
pub struct DocRecipe {
    pub model_id: &'static str,
    pub model: EmbeddingModel,
    pub dims: usize,
    pub prefix: &'static str,
    // fastembed's default is 512.
    pub max_length: usize,
    pub l2_normalize: bool,
}

pub const DOC_RECIPE: DocRecipe = DocRecipe {
    model_id: EMBED_MODEL,
    model: EmbeddingModel::EmbeddingGemma300M,
    dims: EMBED_DIMS,
    prefix: "title: none | text: ",
    max_length: 2048,
    l2_normalize: true,
};

// Frozen: an index with no stored recipe was built by this one.
pub const PRE_PINNING_RECIPE: DocRecipe = DocRecipe {
    model_id: "google/embeddinggemma-300m",
    model: EmbeddingModel::EmbeddingGemma300M,
    dims: 768,
    prefix: "title: none | text: ",
    max_length: 2048,
    l2_normalize: true,
};

impl DocRecipe {
    // Destructured without `..` so that a new field can't be left out; reformatting the string
    // forces a reindex.
    pub fn identity(&self) -> String {
        let Self {
            model_id,
            model,
            dims,
            prefix,
            max_length,
            l2_normalize,
        } = self;
        format!(
            "{model_id} ({model:?}) dims={dims} max_length={max_length} l2_normalize={l2_normalize} prefix={prefix:?}"
        )
    }
}

pub struct Embedder {
    model: TextEmbedding,
}

impl Embedder {
    pub fn new(cache_dir: &Path) -> Result<Self> {
        let opts = TextInitOptions::new(DOC_RECIPE.model)
            .with_cache_dir(cache_dir.to_path_buf())
            .with_max_length(DOC_RECIPE.max_length)
            .with_show_download_progress(true);
        let model = TextEmbedding::try_new(opts).map_err(|e| Error(e.into()))?;
        Ok(Self { model })
    }

    pub fn embed_documents(&mut self, texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
        let DocRecipe {
            prefix,
            l2_normalize,
            ..
        } = DOC_RECIPE;
        let prefixed: Vec<String> = texts.into_iter().map(|t| format!("{prefix}{t}")).collect();
        let mut out = self
            .model
            .embed(prefixed, None)
            .map_err(|e| Error(e.into()))?;
        if l2_normalize {
            for v in out.iter_mut() {
                normalize(v);
            }
        }
        Ok(out)
    }

    pub fn embed_query(&mut self, text: &str) -> Result<Vec<f32>> {
        let q = format!("{GEMMA_QUERY_PREFIX}{text}");
        let mut out = self
            .model
            .embed(vec![q], None)
            .map_err(|e| Error(e.into()))?;
        let mut v = out
            .pop()
            .ok_or_else(|| Error("the model returned no embedding".into()))?;
        normalize(&mut v);
        Ok(v)
    }
}

pub fn normalize(v: &mut [f32]) {
    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_document_input_changes_the_recipe_identity() {
        let pinned = DOC_RECIPE.identity();
        for changed in [
            DocRecipe {
                model_id: "google/embeddinggemma-300m-v2",
                ..DOC_RECIPE
            },
            DocRecipe {
                model: EmbeddingModel::AllMiniLML6V2,
                ..DOC_RECIPE
            },
            DocRecipe {
                dims: 512,
                ..DOC_RECIPE
            },
            DocRecipe {
                prefix: "title: {title} | text: ",
                ..DOC_RECIPE
            },
            DocRecipe {
                max_length: 1024,
                ..DOC_RECIPE
            },
            DocRecipe {
                l2_normalize: false,
                ..DOC_RECIPE
            },
        ] {
            assert_ne!(changed.identity(), pinned);
        }
    }

    #[test]
    fn changing_only_the_query_prefix_leaves_the_recipe_alone() {
        assert_eq!(
            DOC_RECIPE.identity(),
            r#"google/embeddinggemma-300m (EmbeddingGemma300M) dims=768 max_length=2048 l2_normalize=true prefix="title: none | text: ""#
        );
        assert!(!DOC_RECIPE.identity().contains(GEMMA_QUERY_PREFIX));
    }
}
