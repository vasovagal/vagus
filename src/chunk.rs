use pulldown_cmark::{Event, HeadingLevel, Parser, Tag, TagEnd};

use crate::frontmatter::producer_search_text;
use crate::util::sha256_hex;

// Well under the embedder's 2048-token context.
const CHUNK_BUDGET_TOKENS: usize = 900;
const CHUNK_OVERLAP_TOKENS: usize = 128;

// About 3.5 characters a token over-counts technical text, which keeps a chunk under the hard
// context limit without a tokenizer.
fn estimate_tokens(s: &str) -> usize {
    ((s.chars().count() as f32) / 3.5).ceil() as usize
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkKind {
    Content,
    ProducerMetadata,
}

impl ChunkKind {
    pub fn as_i64(self) -> i64 {
        match self {
            Self::Content => 0,
            Self::ProducerMetadata => 1,
        }
    }

    pub fn from_i64(value: i64) -> Self {
        if value == Self::ProducerMetadata.as_i64() {
            Self::ProducerMetadata
        } else {
            Self::Content
        }
    }
}

#[derive(Debug, Clone)]
pub struct Chunk {
    pub id: String,
    pub ord: usize,
    pub kind: ChunkKind,
    pub heading_path: String,
    pub body: String,
}

#[derive(Debug, Clone)]
enum Seg {
    Prose(String),
    Code(String),
}

fn level_num(l: HeadingLevel) -> usize {
    match l {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProducerMetadata {
    pub key: String,
    pub search_text: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Frontmatter {
    pub created: Option<String>,
    pub source: Option<String>,
    pub producer_metadata: Vec<ProducerMetadata>,
}

// An absent or unclosed block yields the default, matching `strip_frontmatter`.
pub fn parse_frontmatter(text: &str) -> Frontmatter {
    let mut parsed = Frontmatter::default();
    let mut lines = text.lines();
    if lines.next() != Some("---") {
        return parsed;
    }
    for line in lines {
        if line.trim_end() == "---" {
            return parsed;
        }
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let raw = val.trim();
        if raw.is_empty() {
            continue;
        }
        match key {
            "created" => {
                parsed
                    .created
                    .get_or_insert_with(|| raw.trim_matches(|c| c == '"' || c == '\'').to_string());
            }
            "source" => {
                parsed
                    .source
                    .get_or_insert_with(|| raw.trim_matches(|c| c == '"' || c == '\'').to_string());
            }
            _ => {
                if let Some(search_text) = producer_search_text(key, raw) {
                    parsed.producer_metadata.push(ProducerMetadata {
                        key: key.to_owned(),
                        search_text,
                    });
                }
            }
        }
    }
    Frontmatter::default()
}

fn strip_frontmatter(text: &str) -> String {
    let mut lines = text.lines();
    if lines.next() == Some("---") {
        let mut body = Vec::new();
        let mut closed = false;
        for line in lines {
            if !closed {
                if line.trim_end() == "---" {
                    closed = true;
                }
                continue;
            }
            body.push(line);
        }
        if closed {
            return body.join("\n");
        }
    }
    text.to_string()
}

pub fn chunk_markdown(path: &str, text: &str) -> Vec<Chunk> {
    let producer_metadata = parse_frontmatter(text).producer_metadata;
    let md = strip_frontmatter(text);

    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut sections: Vec<(String, Vec<Seg>)> = Vec::new();
    let mut segs: Vec<Seg> = Vec::new();
    let mut prose = String::new();
    let mut code = String::new();
    let mut heading_buf = String::new();
    let mut in_heading: Option<usize> = None;
    let mut in_code = false;

    let heading_path = |stack: &[(usize, String)]| -> String {
        stack
            .iter()
            .map(|(_, t)| t.trim())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join(" > ")
    };

    fn flush_prose(segs: &mut Vec<Seg>, prose: &mut String) {
        if !prose.trim().is_empty() {
            segs.push(Seg::Prose(std::mem::take(prose)));
        } else {
            prose.clear();
        }
    }

    for ev in Parser::new(&md) {
        #[expect(
            clippy::wildcard_enum_match_arm,
            reason = "pulldown-cmark's markup events carry no text to index"
        )]
        match ev {
            Event::Start(Tag::Heading { level, .. }) => {
                in_heading = Some(level_num(level));
                heading_buf.clear();
            }
            Event::End(TagEnd::Heading(level)) => {
                let lvl = level_num(level);
                in_heading = None;
                let title = heading_buf.trim().to_string();
                if lvl <= 3 {
                    flush_prose(&mut segs, &mut prose);
                    sections.push((heading_path(&stack), std::mem::take(&mut segs)));
                    stack.retain(|(l, _)| *l < lvl);
                    stack.push((lvl, title));
                } else {
                    prose.push_str(&title);
                    prose.push('\n');
                }
            }
            Event::Start(Tag::CodeBlock(_)) => {
                flush_prose(&mut segs, &mut prose);
                in_code = true;
                code.clear();
            }
            Event::End(TagEnd::CodeBlock) => {
                in_code = false;
                if !code.trim().is_empty() {
                    segs.push(Seg::Code(std::mem::take(&mut code)));
                } else {
                    code.clear();
                }
            }
            Event::Text(t) => {
                if in_heading.is_some() {
                    heading_buf.push_str(&t);
                } else if in_code {
                    code.push_str(&t);
                } else {
                    prose.push_str(&t);
                }
            }
            Event::Code(t) => {
                if in_heading.is_some() {
                    heading_buf.push_str(&t);
                } else {
                    prose.push_str(&t);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if in_code {
                    code.push('\n');
                } else {
                    prose.push('\n');
                }
            }
            Event::End(TagEnd::Paragraph) | Event::Rule => prose.push_str("\n\n"),
            _ => {}
        }
    }
    flush_prose(&mut segs, &mut prose);
    sections.push((heading_path(&stack), segs));

    let mut chunks = Vec::new();
    for (heading_path, segs) in &sections {
        let before = chunks.len();
        for body in pack_section(segs) {
            let body = body.trim().to_string();
            if body.is_empty() {
                continue;
            }
            push_chunk(
                &mut chunks,
                path,
                ChunkKind::Content,
                heading_path.clone(),
                body,
            );
        }
        if chunks.len() > before {
            continue;
        }
        // A heading with no body is searchable only through a chunk of its own, unless a
        // descendant's breadcrumb repeats it.
        let covered_by_descendant = sections.iter().any(|(hp, _)| {
            hp.len() > heading_path.len()
                && hp.starts_with(heading_path.as_str())
                && (heading_path.is_empty() || hp[heading_path.len()..].starts_with(" > "))
        });
        if covered_by_descendant {
            continue;
        }
        let leaf = heading_path.rsplit(" > ").next().unwrap_or_default();
        if !leaf.is_empty() {
            push_chunk(
                &mut chunks,
                path,
                ChunkKind::Content,
                heading_path.clone(),
                leaf.to_string(),
            );
        }
    }
    // Metadata goes last so that content chunks keep their ord, and so their id.
    for metadata in producer_metadata {
        let heading_path = format!("Frontmatter > {}", metadata.key);
        for body in pack_section(&[Seg::Prose(metadata.search_text)]) {
            let body = body.trim().to_owned();
            if !body.is_empty() {
                push_chunk(
                    &mut chunks,
                    path,
                    ChunkKind::ProducerMetadata,
                    heading_path.clone(),
                    body,
                );
            }
        }
    }

    chunks
}

fn push_chunk(
    chunks: &mut Vec<Chunk>,
    path: &str,
    kind: ChunkKind,
    heading_path: String,
    body: String,
) {
    let ord = chunks.len();
    chunks.push(Chunk {
        id: sha256_hex(format!("{path}#{ord}").as_bytes()),
        ord,
        kind,
        heading_path,
        body,
    });
}

fn pack_section(segs: &[Seg]) -> Vec<String> {
    let budget = CHUNK_BUDGET_TOKENS;
    let pieces = to_pieces(segs, budget);
    if pieces.is_empty() {
        return vec![String::new()];
    }

    // `cur` holds only new content, so a chunk that is nothing but overlap is never emitted.
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut overlap = String::new();
    for p in &pieces {
        let oversize = estimate_tokens(p) > budget;
        let would = estimate_tokens(&overlap) + estimate_tokens(&cur) + estimate_tokens(p);
        if !cur.is_empty() && (oversize || would > budget) {
            let full = assemble(&overlap, &cur);
            overlap = overlap_tail(&full);
            out.push(full);
            cur.clear();
        }
        if !cur.is_empty() {
            cur.push_str("\n\n");
        }
        cur.push_str(p);
        if oversize {
            let full = assemble(&overlap, &cur);
            overlap = overlap_tail(&full);
            out.push(full);
            cur.clear();
        }
    }
    if !cur.is_empty() {
        out.push(assemble(&overlap, &cur));
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn assemble(overlap: &str, cur: &str) -> String {
    if overlap.trim().is_empty() {
        cur.trim().to_string()
    } else {
        format!("{}\n\n{}", overlap.trim(), cur.trim())
    }
}

fn to_pieces(segs: &[Seg], budget: usize) -> Vec<String> {
    let mut pieces = Vec::new();
    for seg in segs {
        match seg {
            Seg::Code(t) => {
                let t = t.trim_end();
                if !t.is_empty() {
                    pieces.push(t.to_string());
                }
            }
            Seg::Prose(t) => {
                for para in t.split("\n\n") {
                    let para = para.trim();
                    if para.is_empty() {
                        continue;
                    }
                    if estimate_tokens(para) <= budget {
                        pieces.push(para.to_string());
                    } else {
                        pieces.extend(hard_split_words(para, budget));
                    }
                }
            }
        }
    }
    pieces
}

fn hard_split_words(para: &str, budget: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let max_chars = ((budget as f32) * 3.5).floor().max(1.0) as usize;
    for word in para.split_whitespace() {
        if estimate_tokens(word) > budget {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            // JSON strings, URLs and hashes can be one whitespace-free token larger than the
            // budget.
            let mut piece = String::new();
            let mut piece_chars = 0;
            for ch in word.chars() {
                piece.push(ch);
                piece_chars += 1;
                if piece_chars == max_chars {
                    out.push(std::mem::take(&mut piece));
                    piece_chars = 0;
                }
            }
            if !piece.is_empty() {
                out.push(piece);
            }
            continue;
        }
        if !cur.is_empty() && estimate_tokens(&cur) + estimate_tokens(word) + 1 > budget {
            out.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn overlap_tail(prev: &str) -> String {
    let overlap_chars = ((CHUNK_OVERLAP_TOKENS as f32) * 3.5) as usize;
    let total = prev.chars().count();
    if total <= overlap_chars {
        return prev.to_string();
    }
    let start = total - overlap_chars;
    let tail: String = prev.chars().skip(start).collect();
    match tail.find(char::is_whitespace) {
        Some(i) => tail[i..].trim_start().to_string(),
        None => tail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_headings_yields_one_chunk() {
        let c = chunk_markdown("a.md", "just a bare idea, no frontmatter");
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].heading_path, "");
        assert!(c[0].body.contains("bare idea"));
    }

    #[test]
    fn headings_build_breadcrumbs_and_keep_code() {
        let md = "# Title\nintro\n## Sub\n```rust\nlet x = 1;\n```\nmore\n";
        let c = chunk_markdown("a.md", md);
        assert!(c.len() >= 2);
        let sub = c.iter().find(|c| c.heading_path == "Title > Sub").unwrap();
        assert!(sub.body.contains("let x = 1;"));
    }

    #[test]
    fn stable_ids_for_stable_file() {
        let md = "# A\nx\n# B\ny\n";
        let a = chunk_markdown("p.md", md);
        let b = chunk_markdown("p.md", md);
        assert_eq!(
            a.iter().map(|c| c.id.clone()).collect::<Vec<_>>(),
            b.iter().map(|c| c.id.clone()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn vagus_lifecycle_frontmatter_is_not_indexed() {
        let md = "---\ncreated: 2026-05-29T18:02\nstatus: inbox\nsource: chat\n---\n\n# Title\n\nbody text\n";
        let c = chunk_markdown("p.md", md);
        let all: String = c
            .iter()
            .map(|c| format!("{} {}", c.heading_path, c.body))
            .collect();
        assert!(
            !all.contains("status"),
            "frontmatter leaked into chunks: {all}"
        );
        assert!(
            !all.contains("created"),
            "frontmatter leaked into chunks: {all}"
        );
        assert!(!all.contains("chat"), "source leaked into chunks: {all}");
        assert!(all.contains("Title"));
        assert!(all.contains("body text"));
    }

    #[test]
    fn producer_json_is_a_dedicated_searchable_chunk_after_content() {
        let md = concat!(
            "---\n",
            "created: 2026-05-29T18:02\n",
            "status: inbox\n",
            "corti: {\"schema\":1,\"mode\":\"live\",\"models\":{\"asr\":{\"id\":\"nvidia/parakeet-tdt-0.6b-v3\"}}}\n",
            "---\n\n# Transcript\n\nspoken words\n",
        );
        let chunks = chunk_markdown("p.md", md);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].kind, ChunkKind::Content);
        assert_eq!(chunks[0].id, sha256_hex(b"p.md#0"));
        assert_eq!(chunks[0].body, "spoken words");
        assert_eq!(chunks[1].kind, ChunkKind::ProducerMetadata);
        assert_eq!(chunks[1].id, sha256_hex(b"p.md#1"));
        assert_eq!(chunks[1].heading_path, "Frontmatter > corti");
        assert!(chunks[1].body.contains("parakeet-tdt-0.6b-v3"));
        assert!(chunks[1].body.contains("mode live"));
        assert!(!chunks[1].body.contains("created"));
        assert!(!chunks[1].body.contains("status"));
    }

    #[test]
    fn unclosed_frontmatter_does_not_create_a_producer_metadata_chunk() {
        let chunks = chunk_markdown(
            "broken.md",
            "---\ncorti: {\"models\":{\"asr\":\"parakeet\"}}\n# Body\nwords\n",
        );
        assert!(chunks.iter().all(|c| c.kind == ChunkKind::Content));
    }

    #[test]
    fn long_unbroken_producer_value_stays_inside_the_chunk_budget() {
        let value = "x".repeat(10_000);
        let md = format!("---\nproducer: {{\"value\":\"{value}\"}}\n---\n");
        let chunks = chunk_markdown("large.md", &md);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|c| c.kind == ChunkKind::ProducerMetadata));
        for chunk in chunks {
            assert!(
                estimate_tokens(&chunk.body) <= CHUNK_BUDGET_TOKENS + CHUNK_OVERLAP_TOKENS + 5,
                "metadata chunk over budget: {} tokens",
                estimate_tokens(&chunk.body)
            );
        }
    }

    #[test]
    fn long_headingless_note_splits_into_multiple_chunks() {
        let para = "This is a sentence of reasonably typical prose that carries some weight and \
                    fills out a paragraph so the estimator counts a good number of tokens here.";
        let md = (0..30).map(|_| para).collect::<Vec<_>>().join("\n\n");
        let c = chunk_markdown("long.md", &md);
        assert!(c.len() > 1, "expected multiple chunks, got {}", c.len());
        for ch in &c {
            assert!(
                estimate_tokens(&ch.body) <= CHUNK_BUDGET_TOKENS + CHUNK_OVERLAP_TOKENS + 5,
                "chunk over budget: {} tokens",
                estimate_tokens(&ch.body)
            );
        }
        let again = chunk_markdown("long.md", &md);
        assert_eq!(c.len(), again.len());
        assert_eq!(c[0].id, again[0].id);
    }

    #[test]
    fn empty_leaf_section_keeps_its_heading_for_search() {
        let md = "# T\n## A\nalpha\n## Empty\n## B\nbeta\n";
        let c = chunk_markdown("m.md", md);
        assert_eq!(c.len(), 3);
        assert_eq!(c[0].heading_path, "T > A");
        assert_eq!(c[1].heading_path, "T > Empty");
        assert_eq!(
            c[1].body, "Empty",
            "bodyless leaf keeps its heading as body"
        );
        assert_eq!(c[2].heading_path, "T > B");
        assert_eq!(c[0].id, sha256_hex(b"m.md#0"));
        assert_eq!(c[1].id, sha256_hex(b"m.md#1"));
        assert_eq!(c[2].id, sha256_hex(b"m.md#2"));
    }

    #[test]
    fn outline_stub_keeps_every_leaf_heading_findable() {
        let md = "# Meeting\n## Agenda\n## Notes\n## Actions\n";
        let c = chunk_markdown("o.md", md);
        assert_eq!(
            c.iter()
                .map(|c| c.heading_path.as_str())
                .collect::<Vec<_>>(),
            vec!["Meeting > Agenda", "Meeting > Notes", "Meeting > Actions"]
        );
        assert_eq!(
            c.iter().map(|c| c.body.as_str()).collect::<Vec<_>>(),
            vec!["Agenda", "Notes", "Actions"]
        );
    }

    #[test]
    fn h1_title_with_prose_only_under_h2_has_no_empty_preamble() {
        let md = "# Title\n## Section\nthe actual prose\n";
        let c = chunk_markdown("t.md", md);
        assert_eq!(c.len(), 1, "the ord-0 title preamble must not be emitted");
        assert_eq!(c[0].heading_path, "Title > Section");
        assert!(c[0].body.contains("actual prose"));
        assert_eq!(c[0].id, sha256_hex(b"t.md#0"));
    }

    #[test]
    fn bare_title_only_note_stays_findable_with_one_chunk() {
        let c = chunk_markdown("foo.md", "# Foo\n");
        assert_eq!(c.len(), 1, "a title-only stub must keep exactly one chunk");
        assert_eq!(c[0].heading_path, "Foo");
        assert_eq!(c[0].body, "Foo");
    }

    #[test]
    fn whitespace_only_body_is_treated_as_empty() {
        let md = "# T\n## S\n   \n## Real\ncontent\n";
        let c = chunk_markdown("w.md", md);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].heading_path, "T > S");
        assert_eq!(c[0].body, "S");
        assert_eq!(c[1].heading_path, "T > Real");
        assert!(c[1].body.contains("content"));
    }

    #[test]
    fn truly_empty_note_yields_no_chunks() {
        assert!(chunk_markdown("e.md", "").is_empty());
        assert!(chunk_markdown("e.md", "   \n\n \t\n").is_empty());
    }

    #[test]
    fn no_emitted_chunk_has_empty_body_the_bodyless_leaf_keeps_its_heading() {
        let md = "# Root\n## One\nfirst\n## Two\n## Three\nthird\n#### inline\n";
        let c = chunk_markdown("s.md", md);
        assert!(c.iter().all(|c| !c.body.trim().is_empty()));
        let two = c.iter().find(|c| c.heading_path == "Root > Two").unwrap();
        assert_eq!(two.body, "Two");
    }

    #[test]
    fn oversize_code_block_stays_in_one_chunk() {
        let big_code = (0..400)
            .map(|i| format!("    let v{i} = compute_value({i}) + offset; // line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let md =
            format!("# Code\n\nbefore the block\n\n```rust\n{big_code}\n```\n\nafter the block\n");
        let c = chunk_markdown("code.md", &md);
        let with_first: Vec<_> = c.iter().filter(|ch| ch.body.contains("let v0 =")).collect();
        assert_eq!(
            with_first.len(),
            1,
            "code start appears in >1 chunk (was split)"
        );
        assert!(
            with_first[0].body.contains("let v399 ="),
            "code block was split across chunks"
        );
    }
}
