use std::path::Path;

use candle_core::quantized::gguf_file;
use candle_core::{Device, Tensor};
use candle_transformers::generation::{LogitsProcessor, Sampling};
use candle_transformers::models::quantized_qwen3::ModelWeights;
use candle_transformers::utils::apply_repeat_penalty;
use hf_hub::Repo;
use hf_hub::api::sync::{ApiBuilder, ApiError};
use thiserror::Error;
use tokenizers::Tokenizer;

use crate::config::Config;
use crate::path_error::{PathError, at};

#[derive(Debug, Error)]
pub enum Error {
    #[error("init hf-hub api")]
    Api(#[source] ApiError),
    #[error("downloading {what}")]
    Download { what: String, source: ApiError },
    #[error("tokenizer missing <|im_end|>")]
    NoEndToken,
    #[error(transparent)]
    Tokenizer(#[from] tokenizers::Error),
    #[error(transparent)]
    Candle(#[from] candle_core::Error),
    #[error(transparent)]
    Path(#[from] PathError),
}

type Result<T> = std::result::Result<T, Error>;

// The GGUF repository ships no tokenizer.
const GGUF_REPO: &str = "tobil/qmd-query-expansion-1.7B-gguf";
const GGUF_FILE: &str = "qmd-query-expansion-1.7B-q4_k_m.gguf";
const TOKENIZER_REPO: &str = "Qwen/Qwen3-1.7B";

// Greedy decoding loops, so sampling stays on; only a generation that never ends reaches this token
// limit.
const MAX_NEW_TOKENS: usize = 192;
const REPEAT_LAST_N: usize = 64;
const REPEAT_PENALTY: f32 = 1.1;
const TEMPERATURE: f64 = 0.7;
const TOP_K: usize = 20;
const TOP_P: f64 = 0.8;
const SEED: u64 = 299_792_458;

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum Kind {
    Lex,
    Vec,
    Hyde,
}

impl Kind {
    pub fn tag(self) -> &'static str {
        match self {
            Kind::Lex => "lex",
            Kind::Vec => "vec",
            Kind::Hyde => "hyde",
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Variant {
    pub kind: Kind,
    pub text: String,
}

// Covers everything that shapes the output, so that a change of model or sampling never serves a
// stale expansion.
pub fn expansion_cache_key(query: &str) -> String {
    let repo = std::env::var("VAGUS_REWRITE_REPO").unwrap_or_else(|_| GGUF_REPO.to_string());
    let file = std::env::var("VAGUS_REWRITE_FILE").unwrap_or_else(|_| GGUF_FILE.to_string());
    let tok =
        std::env::var("VAGUS_REWRITE_TOKENIZER").unwrap_or_else(|_| TOKENIZER_REPO.to_string());
    let canonical = format!(
        "v1|{repo}|{file}|{tok}|max={MAX_NEW_TOKENS}|seed={SEED}|temp={TEMPERATURE}|topk={TOP_K}|topp={TOP_P}|rp={REPEAT_PENALTY}|rln={REPEAT_LAST_N}|q={query}"
    );
    crate::util::sha256_hex(canonical.as_bytes())
}

// candle's Metal kernels decode far faster than its CPU path.
#[cfg(target_os = "macos")]
fn select_device() -> Device {
    match Device::new_metal(0) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("vagus: Metal GPU unavailable ({e}); using CPU for the rewriter");
            Device::Cpu
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn select_device() -> Device {
    Device::Cpu
}

pub struct Rewriter {
    model: ModelWeights,
    tokenizer: Tokenizer,
    device: Device,
    eos: u32,
}

impl Rewriter {
    pub fn new(cache_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(cache_dir).map_err(at("creating", cache_dir))?;
        let repo = std::env::var("VAGUS_REWRITE_REPO").unwrap_or_else(|_| GGUF_REPO.to_string());
        let file = std::env::var("VAGUS_REWRITE_FILE").unwrap_or_else(|_| GGUF_FILE.to_string());
        let tok_repo =
            std::env::var("VAGUS_REWRITE_TOKENIZER").unwrap_or_else(|_| TOKENIZER_REPO.to_string());

        let api = ApiBuilder::new()
            .with_cache_dir(cache_dir.to_path_buf())
            .build()
            .map_err(Error::Api)?;
        let gguf_path = api
            .repo(Repo::model(repo.clone()))
            .get(&file)
            .map_err(|source| Error::Download {
                what: format!("{repo}/{file}"),
                source,
            })?;
        let tok_path = api
            .repo(Repo::model(tok_repo.clone()))
            .get("tokenizer.json")
            .map_err(|source| Error::Download {
                what: format!("{tok_repo}/tokenizer.json"),
                source,
            })?;

        let tokenizer = Tokenizer::from_file(&tok_path)?;
        let device = select_device();
        let mut fh = std::fs::File::open(&gguf_path).map_err(at("open", &gguf_path))?;
        let content = gguf_file::Content::read(&mut fh).map_err(|e| e.with_path(&gguf_path))?;
        let model = ModelWeights::from_gguf(content, &mut fh, &device)?;

        let eos = tokenizer
            .get_vocab(true)
            .get("<|im_end|>")
            .copied()
            .ok_or(Error::NoEndToken)?;
        Ok(Self {
            model,
            tokenizer,
            device,
            eos,
        })
    }

    pub fn expand(&mut self, query: &str) -> Result<Vec<Variant>> {
        let raw = self.generate(query)?;
        let mut variants = parse_variants(&raw, query);
        if variants.is_empty() {
            variants = fallback(query);
        }
        Ok(variants)
    }

    fn generate(&mut self, query: &str) -> Result<String> {
        self.model.clear_kv_cache();
        // `/no_think` turns off the model's reasoning.
        let prompt = format!(
            "<|im_start|>user\n/no_think Expand this search query: {query}<|im_end|>\n<|im_start|>assistant\n"
        );
        let prompt_ids = self.tokenizer.encode(prompt, true)?.get_ids().to_vec();

        let mut lp = LogitsProcessor::from_sampling(
            SEED,
            Sampling::TopKThenTopP {
                k: TOP_K,
                p: TOP_P,
                temperature: TEMPERATURE,
            },
        );

        // `offset` is the position in the KV cache.
        let input = Tensor::new(prompt_ids.as_slice(), &self.device)?.unsqueeze(0)?;
        let logits = self.model.forward(&input, 0)?.squeeze(0)?;
        let mut next = lp.sample(&logits)?;

        let mut all = prompt_ids.clone();
        let mut generated: Vec<u32> = Vec::new();
        for index in 0..MAX_NEW_TOKENS {
            if next == self.eos {
                break;
            }
            generated.push(next);
            all.push(next);
            let input = Tensor::new(&[next], &self.device)?.unsqueeze(0)?;
            let logits = self
                .model
                .forward(&input, prompt_ids.len() + index)?
                .squeeze(0)?;
            let logits = if REPEAT_PENALTY == 1.0 {
                logits
            } else {
                let start = all.len().saturating_sub(REPEAT_LAST_N);
                apply_repeat_penalty(&logits, REPEAT_PENALTY, &all[start..])?
            };
            next = lp.sample(&logits)?;
        }
        Ok(self.tokenizer.decode(&generated, true)?)
    }
}

pub fn run_cli(cfg: &Config, query: &str) -> Result<()> {
    let mut rw = Rewriter::new(&cfg.cache_dir)?;
    for v in rw.expand(query)? {
        println!("{}: {}", v.kind.tag(), v.text);
    }
    Ok(())
}

// A lex or vec line that shares no word with the query is drift; a hyde passage is exempt.
fn parse_variants(raw: &str, query: &str) -> Vec<Variant> {
    let q_tokens = tokenize_lower(query);
    let mut out = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.contains("<|") {
            continue;
        }
        let Some(colon) = line.find(':') else {
            continue;
        };
        let kind = match line[..colon].trim().to_ascii_lowercase().as_str() {
            "lex" => Kind::Lex,
            "vec" => Kind::Vec,
            "hyde" => Kind::Hyde,
            _ => continue,
        };
        let text = line[colon + 1..].trim().to_string();
        if text.is_empty() {
            continue;
        }
        if kind != Kind::Hyde && !shares_token(&text, &q_tokens) {
            continue;
        }
        out.push(Variant { kind, text });
    }
    out
}

fn fallback(query: &str) -> Vec<Variant> {
    vec![
        Variant {
            kind: Kind::Hyde,
            text: format!("Information about {query}"),
        },
        Variant {
            kind: Kind::Lex,
            text: query.to_string(),
        },
        Variant {
            kind: Kind::Vec,
            text: query.to_string(),
        },
    ]
}

fn tokenize_lower(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() > 2)
        .map(|t| t.to_ascii_lowercase())
        .collect()
}

fn shares_token(text: &str, q_tokens: &[String]) -> bool {
    if q_tokens.is_empty() {
        return true;
    }
    let t = text.to_ascii_lowercase();
    q_tokens.iter().any(|qt| t.contains(qt.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_typed_lines_and_drops_leakage() {
        let raw = "hyde: A vasovagal response is a reflex causing fainting.\n\
                   lex: vasovagal syncope causes\n\
                   vec: why does the vagus nerve cause fainting\n\
                   <|im_end|>\n\
                   note: should be dropped";
        let v = parse_variants(raw, "vasovagal fainting");
        assert_eq!(v.len(), 3, "expected 3 typed variants");
        assert_eq!(v[0].kind, Kind::Hyde);
        assert!(
            v.iter()
                .any(|x| x.kind == Kind::Lex && x.text.contains("syncope"))
        );
        assert!(v.iter().all(|x| !x.text.contains("<|")));
    }

    #[test]
    fn anti_drift_drops_unrelated_lex_but_keeps_hyde() {
        let raw = "lex: completely unrelated terms\nhyde: an unrelated passage\nvec: about rust ownership";
        let v = parse_variants(raw, "rust ownership");
        assert!(v.iter().any(|x| x.kind == Kind::Vec));
        assert!(v.iter().any(|x| x.kind == Kind::Hyde));
        assert!(!v.iter().any(|x| x.kind == Kind::Lex));
    }

    #[test]
    fn empty_output_falls_back() {
        let v = parse_variants("garbage with no typed lines", "my query");
        assert!(v.is_empty());
        let fb = fallback("my query");
        assert_eq!(fb.len(), 3);
        assert_eq!(fb[0].kind, Kind::Hyde);
    }

    #[test]
    fn expansion_cache_key_is_deterministic_and_query_sensitive() {
        let a = expansion_cache_key("vice");
        assert_eq!(a, expansion_cache_key("vice"));
        assert_ne!(a, expansion_cache_key("vice president"));
        assert_eq!(a.len(), 64);
    }

    #[test]
    fn variant_round_trips_through_json() {
        let v = vec![
            Variant {
                kind: Kind::Lex,
                text: "vice leadership".into(),
            },
            Variant {
                kind: Kind::Hyde,
                text: "a passage about vice".into(),
            },
        ];
        let json = serde_json::to_string(&v).unwrap();
        let back: Vec<Variant> = serde_json::from_str(&json).unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].kind, Kind::Lex);
        assert_eq!(back[0].text, "vice leadership");
        assert_eq!(back[1].kind, Kind::Hyde);
    }
}
