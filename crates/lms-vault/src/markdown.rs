//! Obsidian-flavoured markdown metadata parsing: frontmatter, `#tags` and
//! `[[wikilinks]]`.
//!
//! The parser is intentionally dependency-free and lossless for metadata; the
//! note body itself is never rewritten.

use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NoteMeta {
    pub rel_path: String,
    pub title: String,
    pub tags: Vec<String>,
    pub links: Vec<String>,
    pub frontmatter: BTreeMap<String, String>,
}

impl NoteMeta {
    pub fn parse(rel_path: &str, content: &str) -> Self {
        let (frontmatter, body) = split_frontmatter(content);
        let mut tags = Vec::new();
        let mut links = Vec::new();
        extract_tags_and_links(body, &mut tags, &mut links);
        // Frontmatter tags are merged after body tags.
        if let Some(fm_tags) = frontmatter.get("tags") {
            for tag in parse_tag_list(fm_tags) {
                push_tag(&mut tags, &tag);
            }
        }
        tags.sort();
        tags.dedup();
        links.sort();
        links.dedup();

        let title = frontmatter
            .get("title")
            .map(|title| title.trim().trim_matches('"').trim_matches('\'').to_owned())
            .filter(|title| !title.is_empty())
            .or_else(|| first_heading(body))
            .unwrap_or_else(|| file_stem(rel_path));

        Self {
            rel_path: rel_path.to_owned(),
            title,
            tags,
            links,
            frontmatter,
        }
    }
}

fn file_stem(rel_path: &str) -> String {
    rel_path
        .rsplit('/')
        .next()
        .unwrap_or(rel_path)
        .trim_end_matches(".md")
        .to_owned()
}

fn first_heading(body: &str) -> Option<String> {
    body.lines()
        .map(str::trim)
        .find(|line| line.starts_with('#') && !line.starts_with("##"))
        .map(|line| line.trim_start_matches('#').trim().to_owned())
        .filter(|line| !line.is_empty())
}

/// Split YAML frontmatter from the body. Returns key/value pairs (flat) and
/// the body without the frontmatter block.
fn split_frontmatter(content: &str) -> (BTreeMap<String, String>, &str) {
    let mut lines = content.lines();
    let Some(first) = lines.next() else {
        return (BTreeMap::new(), content);
    };
    if first.trim() != "---" {
        return (BTreeMap::new(), content);
    }

    let mut frontmatter = BTreeMap::new();
    let mut last_key: Option<String> = None;
    let mut list_values: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut closed = false;

    for line in lines.by_ref() {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            closed = true;
            break;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(item) = trimmed.strip_prefix('-') {
            if let Some(key) = &last_key {
                list_values
                    .entry(key.clone())
                    .or_default()
                    .push(item.trim().trim_matches('"').trim_matches('\'').to_owned());
            }
            continue;
        }
        if let Some((key, value)) = trimmed.split_once(':') {
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim().trim_matches('"').trim_matches('\'').to_owned();
            last_key = Some(key.clone());
            frontmatter.insert(key, value);
        }
    }

    if !closed {
        return (BTreeMap::new(), content);
    }

    for (key, values) in list_values {
        if !values.is_empty() {
            frontmatter.insert(key, values.join(", "));
        }
    }

    // The body starts at the line after the closing delimiter; recomputing the
    // offset is cheaper and safer than tracking it inside the loop.
    let mut offset = 0usize;
    let mut seen_delimiters = 0usize;
    for line in content.split_inclusive('\n') {
        offset += line.len();
        if line.trim() == "---" {
            seen_delimiters += 1;
            if seen_delimiters == 2 {
                return (frontmatter, &content[offset.min(content.len())..]);
            }
        }
    }
    (BTreeMap::new(), content)
}

fn parse_tag_list(value: &str) -> Vec<String> {
    let trimmed = value.trim().trim_start_matches('[').trim_end_matches(']');
    trimmed
        .split(',')
        .flat_map(|part| part.split_whitespace())
        .map(|part| part.trim().trim_start_matches('#').to_owned())
        .filter(|part| !part.is_empty())
        .collect()
}

fn push_tag(tags: &mut Vec<String>, tag: &str) {
    let normalized = tag.trim().trim_start_matches('#').trim();
    if normalized.is_empty() {
        return;
    }
    if !tags
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(normalized))
    {
        tags.push(normalized.to_owned());
    }
}

fn extract_tags_and_links(body: &str, tags: &mut Vec<String>, links: &mut Vec<String>) {
    let mut in_fence = false;
    for line in body.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        extract_links(line, links);
        extract_tags(line, tags);
    }
}

fn extract_links(line: &str, links: &mut Vec<String>) {
    let mut rest = line;
    while let Some(start) = rest.find("[[") {
        rest = &rest[start + 2..];
        let Some(end) = rest.find("]]") else {
            break;
        };
        let inner = &rest[..end];
        let target = inner
            .split('|')
            .next()
            .unwrap_or(inner)
            .split('#')
            .next()
            .unwrap_or("")
            .trim();
        if !target.is_empty() {
            links.push(target.to_owned());
        }
        rest = &rest[end + 2..];
    }
}

fn extract_tags(line: &str, tags: &mut Vec<String>) {
    let chars: Vec<char> = line.chars().collect();
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] != '#' {
            index += 1;
            continue;
        }
        let preceded_ok = index == 0
            || chars[index - 1].is_whitespace()
            || matches!(
                chars[index - 1],
                '(' | '[' | '{' | ',' | ';' | ':' | '"' | '\''
            );
        if !preceded_ok {
            index += 1;
            continue;
        }
        let mut end = index + 1;
        while end < chars.len()
            && (chars[end].is_alphanumeric() || matches!(chars[end], '_' | '-' | '/' | '.'))
        {
            end += 1;
        }
        if end > index + 1 {
            let tag: String = chars[index + 1..end].iter().collect();
            let tag = tag.trim_matches(['.', '-', '/']);
            if !tag.is_empty() && tag.chars().any(char::is_alphabetic) {
                push_tag(tags, tag);
            }
        }
        index = end.max(index + 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frontmatter_tags_links_and_title() {
        let content = r#"---
title: "Архитектура ядра"
tags: [проект-X, rust]
status: draft
aliases:
  - Core
---
# Архитектура ядра

Связано с [[План_MVP.md]] и [[sub/Дизайн|дизайном]].
Теги: #рендер #проект-X

```rust
// #not-a-tag [[not-a-link]]
```
"#;
        let meta = NoteMeta::parse("notes/Архитектура_ядра.md", content);
        assert_eq!(meta.title, "Архитектура ядра");
        assert_eq!(
            meta.frontmatter.get("status").map(String::as_str),
            Some("draft")
        );
        assert!(meta.tags.contains(&"rust".to_owned()));
        assert!(meta.tags.contains(&"рендер".to_owned()));
        assert!(meta.tags.contains(&"проект-X".to_owned()));
        assert!(!meta.tags.iter().any(|tag| tag == "not-a-tag"));
        assert_eq!(
            meta.links,
            vec!["sub/Дизайн".to_owned(), "План_MVP.md".to_owned()]
        );
    }

    #[test]
    fn falls_back_to_first_heading_then_stem() {
        let meta = NoteMeta::parse("folder/Заметка.md", "# Заголовок\n\ntext");
        assert_eq!(meta.title, "Заголовок");
        let meta = NoteMeta::parse("folder/Заметка.md", "no heading");
        assert_eq!(meta.title, "Заметка");
    }

    #[test]
    fn yaml_list_tags_and_quoted_values() {
        let content = "---\ntags:\n  - '#one'\n  - two\n---\nbody";
        let meta = NoteMeta::parse("n.md", content);
        assert_eq!(meta.tags, vec!["one".to_owned(), "two".to_owned()]);
    }

    #[test]
    fn tags_ignore_headings_and_anchors_inside_links() {
        let meta = NoteMeta::parse("n.md", "# Heading\n[[Note#Section]]\n#tag, #tag2.");
        assert_eq!(meta.tags, vec!["tag".to_owned(), "tag2".to_owned()]);
    }

    #[test]
    fn unclosed_frontmatter_is_treated_as_body() {
        let content = "---\ntitle: broken\nno closing";
        let meta = NoteMeta::parse("broken.md", content);
        assert!(meta.frontmatter.is_empty());
        assert_eq!(meta.title, "broken");
    }
}
