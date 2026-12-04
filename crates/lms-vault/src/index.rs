//! In-memory BM25 search index for the vault, with an on-disk snapshot in
//! `<vault>/.low-multi-space/index.json`.
//!
//! The index is rebuilt by the core worker (`RefreshIndex`) and queried from
//! the Spotlight omnibar without touching the render thread.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::markdown::NoteMeta;
use crate::{Result, Vault, VaultError};

const INDEX_VERSION: u32 = 1;
const SNIPPET_CHARS: usize = 220;
const MAX_QUERY_TERMS: usize = 12;
const MAX_EXPANSIONS: usize = 48;
const K1: f64 = 1.2;
const B: f64 = 0.75;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexEntry {
    pub rel_path: String,
    pub title: String,
    pub tags: Vec<String>,
    pub links: Vec<String>,
    pub backlinks: Vec<String>,
    pub word_count: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    pub rel_path: String,
    pub title: String,
    pub score: f32,
    pub snippet: String,
    pub matched_terms: Vec<String>,
    pub tags: Vec<String>,
    pub backlinks: Vec<String>,
    /// Full-ish note body used by the Spotlight live preview.
    pub preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SearchDoc {
    rel_path: String,
    title: String,
    body: String,
    tags: Vec<String>,
    links: Vec<String>,
    term_freq: BTreeMap<String, u32>,
    length: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Snapshot {
    version: u32,
    entries: Vec<IndexEntry>,
    docs: Vec<SearchDoc>,
}

/// Persistent in-memory BM25 index.
#[derive(Debug, Clone)]
pub struct VaultIndex {
    entries: Vec<IndexEntry>,
    docs: Vec<SearchDoc>,
    doc_freq: HashMap<String, u32>,
    average_length: f64,
}

impl VaultIndex {
    pub fn empty() -> Self {
        Self {
            entries: Vec::new(),
            docs: Vec::new(),
            doc_freq: HashMap::new(),
            average_length: 1.0,
        }
    }

    /// Scan the whole vault and build the index.
    pub fn build(root: &Path) -> Result<(Self, Vec<String>)> {
        let vault = Vault::open(root)?;
        let notes = vault.list_markdown()?;
        let mut entries = Vec::with_capacity(notes.len());
        let mut docs = Vec::with_capacity(notes.len());
        let mut warnings = Vec::new();

        for note in notes {
            let content = match vault.read_text(&note.rel_path) {
                Ok(content) => content,
                Err(error) => {
                    warnings.push(format!("{}: {error}", note.rel_path));
                    continue;
                }
            };
            let meta = NoteMeta::parse(&note.rel_path, &content);
            let mut tokens = tokenize(&content);
            let title_tokens = tokenize(&meta.title);
            for _ in 0..3 {
                tokens.extend(title_tokens.iter().cloned());
            }
            let mut term_freq: BTreeMap<String, u32> = BTreeMap::new();
            for token in &tokens {
                *term_freq.entry(token.clone()).or_insert(0) += 1;
            }
            docs.push(SearchDoc {
                rel_path: meta.rel_path.clone(),
                title: meta.title.clone(),
                body: truncate_chars(&content, 24_000),
                tags: meta.tags.clone(),
                links: meta.links.clone(),
                term_freq,
                length: tokens.len() as u32,
            });
            entries.push(IndexEntry {
                rel_path: meta.rel_path,
                title: meta.title,
                tags: meta.tags,
                links: meta.links,
                backlinks: Vec::new(),
                word_count: tokens.len() as u32,
            });
        }

        compute_backlinks(&mut entries);
        Ok((Self::from_parts(entries, docs), warnings))
    }

    fn from_parts(entries: Vec<IndexEntry>, docs: Vec<SearchDoc>) -> Self {
        let mut doc_freq: HashMap<String, u32> = HashMap::new();
        let mut total_length = 0u64;
        for doc in &docs {
            total_length += u64::from(doc.length);
            for term in doc.term_freq.keys() {
                *doc_freq.entry(term.clone()).or_insert(0) += 1;
            }
        }
        let average_length = if docs.is_empty() {
            1.0
        } else {
            (total_length as f64 / docs.len() as f64).max(1.0)
        };
        Self {
            entries,
            docs,
            doc_freq,
            average_length,
        }
    }

    pub fn entries(&self) -> &[IndexEntry] {
        &self.entries
    }

    pub fn entry(&self, rel_path: &str) -> Option<&IndexEntry> {
        self.entries.iter().find(|entry| entry.rel_path == rel_path)
    }

    /// All tags with their document counts, sorted by name.
    pub fn tags(&self) -> Vec<(String, usize)> {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for entry in &self.entries {
            for tag in &entry.tags {
                *counts.entry(tag.clone()).or_insert(0) += 1;
            }
        }
        counts.into_iter().collect()
    }

    /// Notes that share a wikilink target with `rel_path`.
    pub fn backlinks(&self, rel_path: &str) -> Vec<String> {
        self.entry(rel_path)
            .map(|entry| entry.backlinks.clone())
            .unwrap_or_default()
    }

    /// BM25 search. An empty query returns the vault in alphabetical order.
    pub fn search(&self, query: &str, limit: usize) -> Vec<SearchHit> {
        let query = query.trim();
        if query.is_empty() {
            return self.recent(limit);
        }
        if let Some(tag) = query.strip_prefix('#') {
            return self.search_tags(tag, limit);
        }
        let terms: Vec<String> = tokenize(query).into_iter().take(MAX_QUERY_TERMS).collect();
        if terms.is_empty() {
            return self.recent(limit);
        }

        let mut scores: HashMap<usize, f64> = HashMap::new();
        let mut matches: HashMap<usize, BTreeSet<String>> = HashMap::new();
        let doc_count = self.docs.len() as f64;
        for term in &terms {
            for expanded in self.expand(term) {
                let df = f64::from(self.doc_freq.get(&expanded).copied().unwrap_or(0));
                if df <= 0.0 {
                    continue;
                }
                let idf = ((doc_count - df + 0.5) / (df + 0.5) + 1.0).ln();
                for (index, doc) in self.docs.iter().enumerate() {
                    let Some(&tf) = doc.term_freq.get(&expanded) else {
                        continue;
                    };
                    let tf = f64::from(tf);
                    let dl = f64::from(doc.length);
                    let denominator = tf + K1 * (1.0 - B + B * dl / self.average_length);
                    if denominator <= 0.0 {
                        continue;
                    }
                    *scores.entry(index).or_insert(0.0) += idf * tf * (K1 + 1.0) / denominator;
                    matches
                        .entry(index)
                        .or_default()
                        .insert(expanded.clone());
                }
            }
        }

        let mut ranked: Vec<(usize, f64)> = scores.into_iter().collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        ranked
            .into_iter()
            .take(limit.max(1))
            .map(|(index, score)| {
                let terms = matches.remove(&index).unwrap_or_default();
                self.make_hit(index, score as f32, &terms)
            })
            .collect()
    }

    /// Filter by tag prefix (used by the `#` Spotlight mode).
    pub fn search_tags(&self, tag_prefix: &str, limit: usize) -> Vec<SearchHit> {
        let prefix = tag_prefix.trim().trim_start_matches('#').to_lowercase();
        let mut hits = Vec::new();
        for (index, entry) in self.entries.iter().enumerate() {
            if !entry
                .tags
                .iter()
                .any(|tag| tag.to_lowercase().starts_with(&prefix))
            {
                continue;
            }
            if let Some(hit) = self.hit_for_index(index, 1.0, &BTreeSet::new()) {
                hits.push(hit);
            }
            if hits.len() >= limit.max(1) {
                break;
            }
        }
        hits
    }

    fn recent(&self, limit: usize) -> Vec<SearchHit> {
        self.entries
            .iter()
            .take(limit.max(1))
            .enumerate()
            .filter_map(|(index, _)| self.hit_for_index(index, 0.0, &BTreeSet::new()))
            .collect()
    }

    fn hit_for_index(
        &self,
        index: usize,
        score: f32,
        matched: &BTreeSet<String>,
    ) -> Option<SearchHit> {
        let doc = self.docs.get(index)?;
        Some(SearchHit {
            rel_path: doc.rel_path.clone(),
            title: doc.title.clone(),
            score,
            snippet: make_snippet(&doc.body, matched),
            preview: truncate_chars(&doc.body, 8_000),
            matched_terms: matched.iter().cloned().collect(),
            tags: doc.tags.clone(),
            backlinks: self
                .entry(&doc.rel_path)
                .map(|entry| entry.backlinks.clone())
                .unwrap_or_default(),
        })
    }

    fn make_hit(&self, index: usize, score: f32, matched: &BTreeSet<String>) -> SearchHit {
        let doc = &self.docs[index];
        SearchHit {
            rel_path: doc.rel_path.clone(),
            title: doc.title.clone(),
            score,
            snippet: make_snippet(&doc.body, matched),
            preview: truncate_chars(&doc.body, 8_000),
            matched_terms: matched.iter().cloned().collect(),
            tags: doc.tags.clone(),
            backlinks: self
                .entry(&doc.rel_path)
                .map(|entry| entry.backlinks.clone())
                .unwrap_or_default(),
        }
    }

    fn expand(&self, term: &str) -> Vec<String> {
        let mut out = Vec::new();
        if self.doc_freq.contains_key(term) {
            out.push(term.to_owned());
        }
        for key in self.doc_freq.keys() {
            if out.len() >= MAX_EXPANSIONS {
                break;
            }
            if key != term && key.starts_with(term) {
                out.push(key.clone());
            }
        }
        out
    }

    pub fn index_path(root: &Path) -> PathBuf {
        root.join(".low-multi-space").join("index.json")
    }

    /// Persist the index snapshot next to the vault.
    pub fn save(&self, root: &Path) -> Result<PathBuf> {
        let path = Self::index_path(root);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| VaultError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let snapshot = Snapshot {
            version: INDEX_VERSION,
            entries: self.entries.clone(),
            docs: self.docs.clone(),
        };
        let bytes = serde_json::to_vec(&snapshot).map_err(|source| VaultError::CanvasParse {
            path: path.clone(),
            source,
        })?;
        std::fs::write(&path, bytes).map_err(|source| VaultError::Io {
            path: path.clone(),
            source,
        })?;
        Ok(path)
    }

    pub fn load(root: &Path) -> Result<Option<Self>> {
        let path = Self::index_path(root);
        if !path.exists() {
            return Ok(None);
        }
        let bytes = std::fs::read(&path).map_err(|source| VaultError::Io {
            path: path.clone(),
            source,
        })?;
        let snapshot: Snapshot =
            serde_json::from_slice(&bytes).map_err(|source| VaultError::CanvasParse {
                path: path.clone(),
                source,
            })?;
        if snapshot.version != INDEX_VERSION {
            return Ok(None);
        }
        Ok(Some(Self::from_parts(snapshot.entries, snapshot.docs)))
    }

    /// Load the snapshot if valid, otherwise rebuild and save.
    pub fn load_or_build(root: &Path) -> Result<Self> {
        if let Ok(Some(index)) = Self::load(root) {
            return Ok(index);
        }
        let (index, _warnings) = Self::build(root)?;
        let _ = index.save(root);
        Ok(index)
    }
}

fn compute_backlinks(entries: &mut [IndexEntry]) {
    let mut lookup: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let mut keys = vec![normalize_link(&entry.rel_path)];
        if let Some(name) = entry.rel_path.rsplit('/').next() {
            keys.push(normalize_link(name));
        }
        for key in keys {
            let bucket = lookup.entry(key).or_default();
            if !bucket.contains(&index) {
                bucket.push(index);
            }
        }
    }

    for source in 0..entries.len() {
        let source_path = entries[source].rel_path.clone();
        let links = entries[source].links.clone();
        for link in links {
            if let Some(targets) = lookup.get(&normalize_link(&link)) {
                for &target in targets {
                    if target == source {
                        continue;
                    }
                    if !entries[target].backlinks.contains(&source_path) {
                        entries[target].backlinks.push(source_path.clone());
                    }
                }
            }
        }
    }
    for entry in entries {
        entry.backlinks.sort();
        entry.backlinks.dedup();
    }
}

fn normalize_link(target: &str) -> String {
    target
        .trim()
        .trim_end_matches(".md")
        .trim_end_matches(".MD")
        .replace('\\', "/")
        .to_lowercase()
}

/// Lowercase alphanumeric tokens used by both indexing and querying.
pub fn tokenize(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == '-'))
        .filter(|token| token.chars().count() >= 2)
        .map(str::to_owned)
        .collect()
}

fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn make_snippet(body: &str, matched: &BTreeSet<String>) -> String {
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_lowercase();
        if matched.iter().any(|term| lower.contains(term)) {
            return truncate_chars(trimmed, SNIPPET_CHARS);
        }
    }
    let first = body
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    truncate_chars(first, SNIPPET_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WriteSuppressionRegistry;

    fn build_vault() -> (tempfile::TempDir, VaultIndex) {
        let dir = tempfile::tempdir().expect("tempdir");
        let vault = Vault::open(dir.path()).expect("vault");
        let registry = WriteSuppressionRegistry::new();
        vault
            .write_text_atomic(
                "Архитектура_ядра.md",
                "# Архитектура ядра\nТеги: #проект-X #rust\n\nРендер холста на wgpu под 180 Гц. [[План_MVP]]",
                &registry,
            )
            .expect("write");
        vault
            .write_text_atomic(
                "План_MVP.md",
                "---\ntags: [план, mvp]\n---\n# План MVP\n\n1. Spatial Canvas\n2. Spotlight поиск\n3. Терминал",
                &registry,
            )
            .expect("write");
        vault
            .write_text_atomic(
                "sub/Дизайн.md",
                "# Дизайн\n\nТёмная индустриальная тема. Рендер и типографика.",
                &registry,
            )
            .expect("write");
        let (index, warnings) = VaultIndex::build(dir.path()).expect("index");
        assert!(warnings.is_empty(), "{warnings:?}");
        (dir, index)
    }

    #[test]
    fn bm25_finds_cyrillic_terms() {
        let (_dir, index) = build_vault();
        let hits = index.search("рендер", 10);
        assert!(!hits.is_empty());
        assert!(hits.iter().any(|hit| hit.rel_path == "Архитектура_ядра.md"));
        assert!(hits.iter().any(|hit| hit.rel_path == "sub/Дизайн.md"));
        assert!(hits[0].score >= hits[1].score);
    }

    #[test]
    fn prefix_matching_and_highlight_terms() {
        let (_dir, index) = build_vault();
        let hits = index.search("архит", 5);
        assert_eq!(hits[0].rel_path, "Архитектура_ядра.md");
        assert!(!hits[0].matched_terms.is_empty());
        assert!(hits[0].snippet.to_lowercase().contains("архит"));
    }

    #[test]
    fn tag_filter_and_tag_counts() {
        let (_dir, index) = build_vault();
        let hits = index.search("#план", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].rel_path, "План_MVP.md");
        let tags = index.tags();
        assert!(tags.iter().any(|(tag, count)| tag == "план" && *count == 1));
        assert!(tags.iter().any(|(tag, _)| tag == "rust"));
    }

    #[test]
    fn backlinks_are_resolved_for_notes_and_stems() {
        let (_dir, index) = build_vault();
        let backlinks = index.backlinks("План_MVP.md");
        assert_eq!(backlinks, vec!["Архитектура_ядра.md".to_owned()]);
        assert_eq!(
            index
                .entry("План_MVP.md")
                .map(|entry| entry.backlinks.as_slice()),
            Some(backlinks.as_slice())
        );
    }

    #[test]
    fn save_and_load_round_trip() {
        let (dir, index) = build_vault();
        index.save(dir.path()).expect("save");
        assert!(VaultIndex::index_path(dir.path()).exists());
        let loaded = VaultIndex::load(dir.path())
            .expect("load")
            .expect("snapshot");
        assert_eq!(loaded.entries(), index.entries());
        assert_eq!(
            loaded.search("рендер", 10).len(),
            index.search("рендер", 10).len()
        );
        assert_eq!(loaded.backlinks("План_MVP.md"), index.backlinks("План_MVP.md"));
    }

    #[test]
    fn empty_query_returns_notes() {
        let (_dir, index) = build_vault();
        assert_eq!(index.search("", 10).len(), 3);
        assert_eq!(index.search("   ", 2).len(), 2);
    }

    #[test]
    fn tokenizer_handles_cyrillic_and_punctuation() {
        let tokens = tokenize("Рендер-холста, wgpu! 180Гц #тег");
        assert!(tokens.contains(&"рендер-холста".to_owned()));
        assert!(tokens.contains(&"wgpu".to_owned()));
        assert!(tokens.contains(&"тег".to_owned()));
    }
}
