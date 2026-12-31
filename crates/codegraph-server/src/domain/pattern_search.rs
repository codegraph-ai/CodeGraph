// Copyright 2025-2026 Andrey Vasilevsky <anvanster@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Regex-based pattern search across graph nodes — transport-agnostic.
//!
//! Searches node properties (`name`, `signature`, `body_prefix`, `doc`) using a
//! compiled `regex::Regex`. For body scopes (`"function_body"` and `"any"`),
//! `body_prefix` is used as the zero-I/O fast path; when it does not match and
//! is near/at `BODY_PREFIX_MAX_CHARS` (or absent on a function with a valid
//! path and line range), the symbol's full source is checked via a per-call
//! cached disk read.

use crate::domain::node_props;
use codegraph::{CodeGraph, Node, NodeId, NodeType};
use codegraph_parser_api::BODY_PREFIX_MAX_CHARS;
use regex::Regex;
use serde::Serialize;
use std::collections::HashMap;

/// `truncate_body_prefix` cuts at a UTF-8 char boundary, which may be up to 3 bytes
/// below `BODY_PREFIX_MAX_CHARS` (max UTF-8 scalar width is 4 bytes).
const BODY_PREFIX_TRUNCATION_THRESHOLD: usize = BODY_PREFIX_MAX_CHARS.saturating_sub(3);

// ============================================================
// Result Types
// ============================================================

#[derive(Debug, Serialize)]
pub(crate) struct PatternSearchResult {
    pub matches: Vec<PatternMatch>,
    pub total_matches: usize,
    pub has_more: bool,
    pub pattern: String,
    pub scope: String,
    /// Number of nodes whose full body was read/checked via fallback (disk or inline `source`).
    pub disk_fallback_scanned: usize,
    /// Number of potentially truncated nodes (or functions missing `body_prefix`)
    /// whose full source could not be verified on disk (missing file or invalid/stale line range).
    pub unreadable_truncated_nodes: usize,
    /// Present when `unreadable_truncated_nodes > 0`, warning that results may be incomplete.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated_warning: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct PatternMatch {
    pub node_id: String,
    pub name: String,
    pub kind: String,
    pub path: String,
    pub line_start: usize,
    pub line_end: usize,
    /// Which scope field matched: "name", "signature", "body", or "docstring".
    pub matched_in: String,
    /// Snippet centered around the match, truncated to ~200 chars.
    pub matched_text: String,
    pub signature: String,
}

// ============================================================
// Domain Function
// ============================================================

/// Search graph nodes whose properties match `pattern` (a regex string).
///
/// `scope` controls which property is searched:
/// - `"name"` — node name only
/// - `"signature"` — signature property only
/// - `"function_body"` — `body_prefix` fast path, with cached full-body disk fallback
/// - `"docstring"` — doc property only
/// - `"any"` (default) — all of the above; the first matching scope is reported
///
/// `node_type_filter` restricts to a specific `NodeType` string (e.g. `"function"`,
/// `"class"`). Pass `"any"` or an empty string to search all node types.
///
/// `limit` caps the number of returned matches (default 50).
pub(crate) fn search_by_pattern(
    graph: &CodeGraph,
    pattern: &str,
    scope: Option<&str>,
    node_type_filter: Option<&str>,
    limit: usize,
) -> PatternSearchResult {
    let scope = scope.unwrap_or("any");
    let node_type_filter = node_type_filter.unwrap_or("any");

    // Compile the regex — return empty result on invalid pattern
    let re = match Regex::new(pattern) {
        Ok(r) => r,
        Err(_) => {
            return PatternSearchResult {
                matches: vec![],
                total_matches: 0,
                has_more: false,
                pattern: pattern.to_string(),
                scope: scope.to_string(),
                disk_fallback_scanned: 0,
                unreadable_truncated_nodes: 0,
                truncated_warning: None,
            }
        }
    };

    let mut matches: Vec<PatternMatch> = Vec::new();
    let mut file_cache: HashMap<String, Option<Vec<String>>> = HashMap::new();
    let mut disk_fallback_scanned: usize = 0;
    let mut unreadable_truncated_nodes: usize = 0;
    let checks_body = !matches!(scope, "name" | "signature" | "docstring");

    for (&node_id, node) in graph.nodes_iter() {
        // Node-type filter
        if !node_type_filter.is_empty() && node_type_filter != "any" {
            let kind_str = format!("{:?}", node.node_type).to_lowercase();
            if kind_str != node_type_filter {
                continue;
            }
        }

        // Skip file/module nodes unless the user explicitly requested them
        if matches!(node.node_type, NodeType::CodeFile | NodeType::Module)
            && node_type_filter == "any"
        {
            continue;
        }

        let name = node_props::name(node);
        let signature = node.properties.get_string("signature").unwrap_or("");
        let body_prefix = node.properties.get_string("body_prefix").unwrap_or("");
        let doc = node.properties.get_string("doc").unwrap_or("");
        let kind = format!("{:?}", node.node_type).to_lowercase();
        let path = node_props::path(node);
        let line_start = node_props::line_start(node) as usize;
        let line_end = node_props::line_end(node) as usize;

        if let Some(pm) = try_match(
            &re,
            scope,
            node_id,
            name,
            &kind,
            path,
            line_start,
            line_end,
            signature,
            body_prefix,
            doc,
        ) {
            matches.push(pm);
        } else if checks_body
            && needs_disk_fallback(node.node_type, body_prefix, path, line_start, line_end)
        {
            match read_node_full_source(node, path, line_start, line_end, &mut file_cache) {
                Some(full_body) => {
                    disk_fallback_scanned += 1;
                    if let Some(m) = re.find(&full_body) {
                        matches.push(PatternMatch {
                            node_id: node_id.to_string(),
                            name: name.to_string(),
                            kind,
                            path: path.to_string(),
                            line_start,
                            line_end,
                            matched_in: "body".to_string(),
                            matched_text: snippet_around_match(&full_body, m.start(), m.end(), 200),
                            signature: signature.to_string(),
                        });
                    }
                }
                None => {
                    unreadable_truncated_nodes += 1;
                }
            }
        }
    }

    // Sort for stable, useful ordering: path then line_start
    matches.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.line_start.cmp(&b.line_start))
    });

    let total_matches = matches.len();
    let has_more = total_matches > limit;
    matches.truncate(limit);

    let truncated_warning = if unreadable_truncated_nodes > 0 {
        Some(format!(
            "{unreadable_truncated_nodes} node(s) have body_prefix near/at the \
             {BODY_PREFIX_MAX_CHARS}-byte cap (or missing body_prefix) and could not be verified \
             on disk (missing file or stale/invalid line range); results may be incomplete — \
             verify with rg or read_file."
        ))
    } else {
        None
    };

    PatternSearchResult {
        matches,
        total_matches,
        has_more,
        pattern: pattern.to_string(),
        scope: scope.to_string(),
        disk_fallback_scanned,
        unreadable_truncated_nodes,
        truncated_warning,
    }
}

// ============================================================
// Private Helpers
// ============================================================

/// Return true when a non-matching `body_prefix` may have omitted code beyond the prefix cap
/// (or is absent on a `Function` node that has a valid path and line range).
fn needs_disk_fallback(
    node_type: NodeType,
    body_prefix: &str,
    path: &str,
    line_start: usize,
    line_end: usize,
) -> bool {
    if body_prefix.len() >= BODY_PREFIX_TRUNCATION_THRESHOLD {
        return true;
    }
    body_prefix.is_empty()
        && matches!(node_type, NodeType::Function)
        && !path.is_empty()
        && line_start > 0
        && line_end >= line_start
}

/// Read the full source text for a node, checking inline `source` first and caching
/// each file's lines in `file_cache` so every file is read from disk at most once.
fn read_node_full_source(
    node: &Node,
    path: &str,
    line_start: usize,
    line_end: usize,
    file_cache: &mut HashMap<String, Option<Vec<String>>>,
) -> Option<String> {
    if let Some(source) = node.properties.get_string("source") {
        return Some(source.to_string());
    }
    if path.is_empty() || line_start == 0 || line_end < line_start {
        return None;
    }
    let lines = file_cache
        .entry(path.to_string())
        .or_insert_with(|| {
            std::fs::read_to_string(path)
                .ok()
                .map(|content| content.lines().map(str::to_string).collect())
        })
        .as_deref()?;
    if line_end > lines.len() {
        return None;
    }
    Some(lines[line_start - 1..line_end].join("\n"))
}

/// Try to match `re` against the properties governed by `scope`.
///
/// Returns `Some(PatternMatch)` for the first scope that produces a match, or `None`.
#[allow(clippy::too_many_arguments)]
fn try_match(
    re: &Regex,
    scope: &str,
    node_id: NodeId,
    name: &str,
    kind: &str,
    path: &str,
    line_start: usize,
    line_end: usize,
    signature: &str,
    body_prefix: &str,
    doc: &str,
) -> Option<PatternMatch> {
    let make_match =
        |matched_in: &str, text: &str, match_start: usize, match_end: usize| PatternMatch {
            node_id: node_id.to_string(),
            name: name.to_string(),
            kind: kind.to_string(),
            path: path.to_string(),
            line_start,
            line_end,
            matched_in: matched_in.to_string(),
            matched_text: snippet_around_match(text, match_start, match_end, 200),
            signature: signature.to_string(),
        };

    match scope {
        "name" => re
            .find(name)
            .map(|m| make_match("name", name, m.start(), m.end())),
        "signature" => re
            .find(signature)
            .map(|m| make_match("signature", signature, m.start(), m.end())),
        "function_body" => re
            .find(body_prefix)
            .map(|m| make_match("body", body_prefix, m.start(), m.end())),
        "docstring" => re
            .find(doc)
            .map(|m| make_match("docstring", doc, m.start(), m.end())),
        // "any" or anything else — first matching indexed scope wins (zero-I/O fast path)
        _ => {
            if let Some(m) = re.find(name) {
                Some(make_match("name", name, m.start(), m.end()))
            } else if let Some(m) = re.find(signature) {
                Some(make_match("signature", signature, m.start(), m.end()))
            } else if let Some(m) = re.find(body_prefix) {
                Some(make_match("body", body_prefix, m.start(), m.end()))
            } else {
                re.find(doc)
                    .map(|m| make_match("docstring", doc, m.start(), m.end()))
            }
        }
    }
}

/// Extract a snippet of at most `max_chars` Unicode scalar values from `s`,
/// centered around the byte range `[match_start, match_end)`.
/// Adds `'…'` at the start and/or end when characters are omitted.
fn snippet_around_match(
    s: &str,
    match_start: usize,
    match_end: usize,
    max_chars: usize,
) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let total_chars = s.chars().count();
    if total_chars <= max_chars {
        return s.to_string();
    }

    let match_start_char = s[..match_start].chars().count();
    let match_end_char = match_start_char + s[match_start..match_end].chars().count();
    let match_len_chars = match_end_char - match_start_char;

    let start_char = if match_end_char <= max_chars {
        0
    } else if match_len_chars >= max_chars {
        match_start_char
    } else {
        let context = max_chars - match_len_chars;
        let before = context / 2;
        let ideal_start = match_start_char.saturating_sub(before);
        ideal_start.min(total_chars.saturating_sub(max_chars))
    };
    let end_char = (start_char + max_chars).min(total_chars);

    let core: String = s
        .chars()
        .skip(start_char)
        .take(end_char - start_char)
        .collect();

    match (start_char > 0, end_char < total_chars) {
        (true, true) => format!("…{core}…"),
        (true, false) => format!("…{core}"),
        (false, true) => format!("{core}…"),
        (false, false) => core,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codegraph::PropertyMap;

    #[test]
    fn test_snippet_short() {
        assert_eq!(snippet_around_match("hello", 0, 5, 200), "hello");
    }

    #[test]
    fn test_snippet_long_prefix() {
        let long: String = "a".repeat(300);
        let result = snippet_around_match(&long, 0, 5, 200);
        // 200 chars + ellipsis
        assert!(result.ends_with('…'));
        assert!(!result.starts_with('…'));
        assert_eq!(result.chars().count(), 201);
    }

    #[test]
    fn test_snippet_centered_past_200_and_multibyte() {
        let text = format!("{}TARGET{}", "x".repeat(1500), "y".repeat(200));
        let start = text.find("TARGET").expect("target");
        let end = start + "TARGET".len();
        let snippet = snippet_around_match(&text, start, end, 200);
        assert!(snippet.contains("TARGET"));
        assert!(snippet.starts_with('…'));
        assert!(snippet.ends_with('…'));
        assert_eq!(snippet.chars().count(), 202);

        let mb = format!("{}TARGET{}", "é🚀".repeat(200), "中".repeat(200));
        let mb_start = mb.find("TARGET").expect("mb target");
        let mb_end = mb_start + "TARGET".len();
        let mb_snippet = snippet_around_match(&mb, mb_start, mb_end, 200);
        assert!(mb_snippet.contains("TARGET"));
        assert!(mb_snippet.starts_with('…'));
        assert!(mb_snippet.ends_with('…'));
        assert_eq!(mb_snippet.chars().count(), 202);

        let at_end = format!("{}TARGET", "z".repeat(1500));
        let e_start = at_end.find("TARGET").expect("end target");
        let e_end = e_start + "TARGET".len();
        let e_snippet = snippet_around_match(&at_end, e_start, e_end, 200);
        assert!(e_snippet.contains("TARGET"));
        assert!(e_snippet.starts_with('…'));
        assert!(!e_snippet.ends_with('…'));
        assert_eq!(e_snippet.chars().count(), 201);
    }

    #[test]
    fn test_invalid_pattern_returns_empty() {
        let graph = CodeGraph::in_memory().expect("in-memory graph");
        let result = search_by_pattern(&graph, "[invalid(", None, None, 50);
        assert_eq!(result.total_matches, 0);
        assert!(!result.has_more);
        assert!(result.matches.is_empty());
        assert_eq!(result.disk_fallback_scanned, 0);
        assert_eq!(result.unreadable_truncated_nodes, 0);
        assert!(result.truncated_warning.is_none());
    }

    #[test]
    fn test_disk_fallback_finds_matches_past_body_prefix_cap_and_utf8_boundary() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file_path = tmp.path().join("sample.py");

        // Function 1: ASCII body > 1200 bytes; match on line 3 past byte 1024.
        let fn1_body = format!(
            "def fn_one(cfg):\n#{}\n    return build_model_from_config(cfg)\n",
            "a".repeat(1200)
        );
        // Function 2: 1021 ASCII bytes before a 4-byte emoji so truncate_body_prefix
        // cuts at BODY_PREFIX_MAX_CHARS - 3 (1021 bytes).
        let fn2_body = format!(
            "def fn_two(cfg):\n#{}🚀\n    return build_model_from_config(cfg)\n",
            "b".repeat(1003)
        );
        // Function 3: short body without a match (must not trigger disk fallback).
        let fn3_body = "def fn_short():\n    return 1\n";

        let fn1_prefix = codegraph_parser_api::truncate_body_prefix(&fn1_body).to_string();
        let fn2_prefix = codegraph_parser_api::truncate_body_prefix(&fn2_body).to_string();
        assert_eq!(fn1_prefix.len(), BODY_PREFIX_MAX_CHARS);
        assert_eq!(fn2_prefix.len(), BODY_PREFIX_MAX_CHARS - 3);
        assert!(!fn1_prefix.contains("build_model_from_config("));
        assert!(!fn2_prefix.contains("build_model_from_config("));

        let content = format!("{fn1_body}{fn2_body}{fn3_body}");
        std::fs::write(&file_path, &content).expect("write sample.py");
        let path_str = file_path.to_string_lossy().to_string();

        let mut graph = CodeGraph::in_memory().expect("in-memory graph");
        graph
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "fn_one")
                    .with("path", path_str.clone())
                    .with("line_start", 1i64)
                    .with("line_end", 3i64)
                    .with("body_prefix", fn1_prefix),
            )
            .expect("add fn_one");
        graph
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "fn_two")
                    .with("path", path_str.clone())
                    .with("line_start", 4i64)
                    .with("line_end", 6i64)
                    .with("body_prefix", fn2_prefix),
            )
            .expect("add fn_two");
        graph
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "fn_short")
                    .with("path", path_str)
                    .with("line_start", 7i64)
                    .with("line_end", 8i64)
                    .with("body_prefix", fn3_body.to_string()),
            )
            .expect("add fn_short");

        let res = search_by_pattern(
            &graph,
            r"build_model_from_config\(",
            Some("function_body"),
            Some("function"),
            50,
        );
        assert_eq!(res.total_matches, 2);
        assert!(!res.has_more);
        assert_eq!(res.disk_fallback_scanned, 2);
        assert_eq!(res.unreadable_truncated_nodes, 0);
        assert!(res.truncated_warning.is_none());
        assert_eq!(res.matches[0].name, "fn_one");
        assert_eq!(res.matches[1].name, "fn_two");
        assert_eq!(res.matches[0].matched_in, "body");
        assert!(res.matches[0]
            .matched_text
            .contains("build_model_from_config("));
        assert!(res.matches[1]
            .matched_text
            .contains("build_model_from_config("));

        // Scope "any" also uses disk fallback.
        let any_res = search_by_pattern(&graph, r"build_model_from_config\(", None, None, 50);
        assert_eq!(any_res.total_matches, 2);
        assert_eq!(any_res.disk_fallback_scanned, 2);

        // Non-body scopes never touch disk.
        let name_res = search_by_pattern(
            &graph,
            r"build_model_from_config\(",
            Some("name"),
            Some("function"),
            50,
        );
        assert_eq!(name_res.total_matches, 0);
        assert_eq!(name_res.disk_fallback_scanned, 0);
        assert_eq!(name_res.unreadable_truncated_nodes, 0);
        assert!(name_res.truncated_warning.is_none());
    }

    #[test]
    fn test_empty_body_prefix_function_uses_disk_fallback() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file_path = tmp.path().join("missing_prefix.py");
        std::fs::write(&file_path, "def hidden_fn():\n    return hidden_call()\n")
            .expect("write file");
        let path_str = file_path.to_string_lossy().to_string();

        let mut graph = CodeGraph::in_memory().expect("in-memory graph");
        graph
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "hidden_fn")
                    .with("path", path_str)
                    .with("line_start", 1i64)
                    .with("line_end", 2i64),
            )
            .expect("add hidden_fn");

        let res = search_by_pattern(
            &graph,
            r"hidden_call\(\)",
            Some("function_body"),
            Some("function"),
            50,
        );
        assert_eq!(res.total_matches, 1);
        assert_eq!(res.disk_fallback_scanned, 1);
        assert_eq!(res.unreadable_truncated_nodes, 0);
        assert_eq!(res.matches[0].matched_in, "body");
        assert!(res.matches[0].matched_text.contains("hidden_call()"));
    }

    #[test]
    fn test_missing_file_and_stale_line_range_emit_warning() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing_path = tmp.path().join("does_not_exist.py");
        let real_file = tmp.path().join("short.py");
        std::fs::write(&real_file, "line1\nline2\nline3\n").expect("write short.py");

        let mut graph = CodeGraph::in_memory().expect("in-memory graph");
        graph
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "missing_file_fn")
                    .with("path", missing_path.to_string_lossy().to_string())
                    .with("line_start", 1i64)
                    .with("line_end", 50i64)
                    .with("body_prefix", "a".repeat(BODY_PREFIX_MAX_CHARS)),
            )
            .expect("add missing_file_fn");
        graph
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "stale_end_fn")
                    .with("path", real_file.to_string_lossy().to_string())
                    .with("line_start", 1i64)
                    .with("line_end", 20i64)
                    .with("body_prefix", "b".repeat(BODY_PREFIX_MAX_CHARS)),
            )
            .expect("add stale_end_fn");
        graph
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "inverted_range_fn")
                    .with("path", real_file.to_string_lossy().to_string())
                    .with("line_start", 5i64)
                    .with("line_end", 2i64)
                    .with("body_prefix", "c".repeat(BODY_PREFIX_MAX_CHARS)),
            )
            .expect("add inverted_range_fn");

        let res = search_by_pattern(&graph, "needle", Some("function_body"), Some("function"), 50);
        assert_eq!(res.total_matches, 0);
        assert!(!res.has_more);
        assert_eq!(res.disk_fallback_scanned, 0);
        assert_eq!(res.unreadable_truncated_nodes, 3);
        let warning = res
            .truncated_warning
            .as_deref()
            .expect("truncated_warning must be set");
        assert!(warning.contains("3"));
        assert!(warning.contains("rg"));
        assert!(warning.contains("read_file"));
    }

    #[test]
    fn test_has_more_when_matches_exceed_limit() {
        let mut graph = CodeGraph::in_memory().expect("in-memory graph");
        for i in 0..3 {
            graph
                .add_node(
                    NodeType::Function,
                    PropertyMap::new()
                        .with("name", format!("match_fn_{i}"))
                        .with("path", format!("file_{i}.rs"))
                        .with("line_start", 1i64)
                        .with("line_end", 2i64),
                )
                .expect("add match_fn");
        }

        let limited = search_by_pattern(&graph, "match_fn_", Some("name"), Some("function"), 2);
        assert_eq!(limited.total_matches, 3);
        assert_eq!(limited.matches.len(), 2);
        assert!(limited.has_more);

        let exact = search_by_pattern(&graph, "match_fn_", Some("name"), Some("function"), 3);
        assert_eq!(exact.total_matches, 3);
        assert_eq!(exact.matches.len(), 3);
        assert!(!exact.has_more);
    }
}
