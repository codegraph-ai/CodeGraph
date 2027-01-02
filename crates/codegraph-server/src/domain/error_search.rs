// Copyright 2025-2026 Andrey Vasilevsky <anvanster@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Error pattern search — transport-agnostic.
//!
//! Finds functions that throw, catch, or handle errors by scanning
//! `body_prefix` and `signature` node properties for language-specific patterns.
//! When `body_prefix` is near/at `BODY_PREFIX_MAX_CHARS` (or absent on a
//! function with a valid path and line range) and more information is needed,
//! the function's full source is checked via a per-call cached disk read.

use crate::domain::node_props;
use codegraph::{CodeGraph, Node, NodeType};
use codegraph_parser_api::BODY_PREFIX_MAX_CHARS;
use serde::Serialize;
use std::collections::HashMap;

/// `truncate_body_prefix` cuts at a UTF-8 char boundary, which may be up to 3 bytes
/// below `BODY_PREFIX_MAX_CHARS` (max UTF-8 scalar width is 4 bytes).
const BODY_PREFIX_TRUNCATION_THRESHOLD: usize = BODY_PREFIX_MAX_CHARS.saturating_sub(3);

// ============================================================
// Response Types
// ============================================================

#[derive(Debug, Serialize)]
pub(crate) struct ErrorSearchResult {
    pub functions: Vec<ErrorFunction>,
    pub total_matches: usize,
    pub has_more: bool,
    pub truncated: bool,
    pub error_type_filter: Option<String>,
    pub mode: String,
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
pub(crate) struct ErrorFunction {
    pub node_id: String,
    pub name: String,
    pub path: String,
    pub line_start: usize,
    pub line_end: usize,
    pub signature: String,
    /// Which patterns matched in this function's body/signature.
    pub error_patterns: Vec<String>,
    /// "throws", "catches", "both", or "any"
    pub error_role: String,
}

// ============================================================
// Pattern Tables
// ============================================================

/// Patterns that indicate a function *produces* errors (throws/raises/panics).
const THROW_PATTERNS: &[&str] = &[
    // Rust
    "Err(",
    "panic!",
    "assert!",
    "unreachable!",
    "todo!",
    ".unwrap()",
    ".expect(",
    "anyhow!",
    "bail!",
    "ensure!",
    // Python
    "raise ",
    // TypeScript/JS/Java/Kotlin/C#/Go
    "throw ",
    "errors.New(",
    "fmt.Errorf(",
    "reject(",
    "Promise.reject",
];

/// Patterns that indicate a function *handles* errors (catch/except/recover).
const CATCH_PATTERNS: &[&str] = &[
    // Rust
    "map_err",
    "unwrap_or",
    // Python
    "except ",
    "try:",
    // TypeScript/JS/Java/Kotlin/C#
    "catch(",
    ".catch(",
    "catch (",
    "catch {",
    // Go
    "if err != nil",
    "errors.Is",
    "errors.As",
];

/// General patterns used for broad language-agnostic matching (mode="any" only).
/// `"err"` is matched with word boundaries so words like `override`, `preferred`,
/// `stderr`, `deferred`, and `interrupt` do not match.
const GENERAL_PATTERNS: &[&str] = &[
    "error",
    "Error",
    "err",
    "exception",
    "Exception",
    "fail",
    "failure",
];

// ============================================================
// Domain Function
// ============================================================

/// Find functions that throw, catch, or handle errors.
///
/// - `error_type`: optional specific type string to narrow results (e.g. "IoError")
/// - `mode`: "throws" | "catches" | "any" (default)
/// - `limit`: maximum results to return (default 50)
pub(crate) fn search_by_error(
    graph: &CodeGraph,
    error_type: Option<&str>,
    mode: &str,
    limit: usize,
) -> ErrorSearchResult {
    let mode_str = match mode {
        "throws" | "catches" => mode.to_string(),
        _ => "any".to_string(),
    };

    let mut file_cache: HashMap<String, Option<Vec<String>>> = HashMap::new();
    let mut disk_fallback_scanned: usize = 0;
    let mut unreadable_truncated_nodes: usize = 0;
    let mut functions: Vec<ErrorFunction> = Vec::new();

    for (&node_id, node) in graph.nodes_iter() {
        if node.node_type != NodeType::Function {
            continue;
        }

        let body_prefix = node.properties.get_string("body_prefix").unwrap_or("");
        let signature = node.properties.get_string("signature").unwrap_or("");
        let path = node_props::path(node);
        let line_start = node_props::line_start(node) as usize;
        let line_end = node_props::line_end(node) as usize;

        let fast_haystack = format!("{signature}\n{body_prefix}");
        let mut eval = evaluate_haystack(&fast_haystack, error_type);

        // If the prefix may be truncated (or is absent) and we haven't already confirmed
        // error_type plus both throw and catch roles, verify against full source on disk.
        let needs_more_info = !eval.matches_error_type || !eval.has_throws() || !eval.has_catches();
        if needs_more_info && needs_disk_fallback(body_prefix, path, line_start, line_end) {
            match read_node_full_source(node, path, line_start, line_end, &mut file_cache) {
                Some(full_body) => {
                    disk_fallback_scanned += 1;
                    let full_haystack = format!("{signature}\n{full_body}");
                    eval = evaluate_haystack(&full_haystack, error_type);
                }
                None => {
                    unreadable_truncated_nodes += 1;
                }
            }
        }

        if !eval.passes_mode(mode_str.as_str()) {
            continue;
        }

        let error_role = eval.error_role().to_string();
        let error_patterns = eval.into_patterns();
        let name = node_props::name(node).to_string();

        functions.push(ErrorFunction {
            node_id: node_id.to_string(),
            name,
            path: path.to_string(),
            line_start,
            line_end,
            signature: signature.to_string(),
            error_patterns,
            error_role,
        });
    }

    // Sort: "both" first, then "throws", then "catches", then "any"; then alphabetically by path+name.
    functions.sort_by(|a, b| {
        role_rank(&a.error_role)
            .cmp(&role_rank(&b.error_role))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.name.cmp(&b.name))
    });

    let total_matches = functions.len();
    let has_more = total_matches > limit;
    let truncated = has_more;
    functions.truncate(limit);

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

    ErrorSearchResult {
        functions,
        total_matches,
        has_more,
        truncated,
        error_type_filter: error_type.map(|s| s.to_string()),
        mode: mode_str,
        disk_fallback_scanned,
        unreadable_truncated_nodes,
        truncated_warning,
    }
}

// ============================================================
// Private Helpers
// ============================================================

struct MatchEvaluation {
    matches_error_type: bool,
    throw_hits: Vec<String>,
    catch_hits: Vec<String>,
    general_hits: Vec<String>,
}

impl MatchEvaluation {
    fn has_throws(&self) -> bool {
        !self.throw_hits.is_empty()
    }

    fn has_catches(&self) -> bool {
        !self.catch_hits.is_empty()
    }

    fn has_any(&self) -> bool {
        self.has_throws() || self.has_catches() || !self.general_hits.is_empty()
    }

    fn passes_mode(&self, mode: &str) -> bool {
        if !self.matches_error_type || !self.has_any() {
            return false;
        }
        // General-only matches only pass mode="any".
        match mode {
            "throws" => self.has_throws(),
            "catches" => self.has_catches(),
            _ => true,
        }
    }

    fn error_role(&self) -> &'static str {
        match (self.has_throws(), self.has_catches()) {
            (true, true) => "both",
            (true, false) => "throws",
            (false, true) => "catches",
            (false, false) => "any",
        }
    }

    fn into_patterns(self) -> Vec<String> {
        let mut patterns = self.throw_hits;
        patterns.extend(self.catch_hits);
        patterns.extend(self.general_hits);
        patterns.sort();
        patterns.dedup();
        patterns
    }
}

fn evaluate_haystack(haystack: &str, error_type: Option<&str>) -> MatchEvaluation {
    let matches_error_type = match error_type {
        Some(et) => haystack.contains(et),
        None => true,
    };
    if !matches_error_type {
        return MatchEvaluation {
            matches_error_type: false,
            throw_hits: Vec::new(),
            catch_hits: Vec::new(),
            general_hits: Vec::new(),
        };
    }

    let throw_hits: Vec<String> = THROW_PATTERNS
        .iter()
        .filter(|&&p| haystack.contains(p))
        .map(|&p| p.to_string())
        .collect();

    let catch_hits: Vec<String> = CATCH_PATTERNS
        .iter()
        .filter(|&&p| haystack.contains(p))
        .map(|&p| p.to_string())
        .collect();

    // Fall back to general patterns when no specific match found.
    let general_hits: Vec<String> = if throw_hits.is_empty() && catch_hits.is_empty() {
        GENERAL_PATTERNS
            .iter()
            .filter(|&&p| matches_general_pattern(haystack, p))
            .map(|&p| p.to_string())
            .collect()
    } else {
        Vec::new()
    };

    MatchEvaluation {
        matches_error_type: true,
        throw_hits,
        catch_hits,
        general_hits,
    }
}

fn matches_general_pattern(haystack: &str, pattern: &str) -> bool {
    if pattern == "err" {
        contains_word(haystack, pattern)
    } else {
        haystack.contains(pattern)
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn contains_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut search_start = 0;
    while let Some(rel_idx) = haystack[search_start..].find(needle) {
        let start = search_start + rel_idx;
        let end = start + needle.len();
        let before_ok = match haystack[..start].chars().next_back() {
            Some(c) => !is_word_char(c),
            None => true,
        };
        let after_ok = match haystack[end..].chars().next() {
            Some(c) => !is_word_char(c),
            None => true,
        };
        if before_ok && after_ok {
            return true;
        }
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        search_start = start + step;
    }
    false
}

/// Return true when `body_prefix` may have omitted code beyond the prefix cap
/// (or is absent on a function node that has a valid path and line range).
fn needs_disk_fallback(
    body_prefix: &str,
    path: &str,
    line_start: usize,
    line_end: usize,
) -> bool {
    if body_prefix.len() >= BODY_PREFIX_TRUNCATION_THRESHOLD {
        return true;
    }
    body_prefix.is_empty() && !path.is_empty() && line_start > 0 && line_end >= line_start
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

fn role_rank(role: &str) -> u8 {
    match role {
        "both" => 0,
        "throws" => 1,
        "catches" => 2,
        _ => 3,
    }
}

// ============================================================
// Tests
// ============================================================

#[cfg(test)]
mod tests {
    use super::*;
    use codegraph::PropertyMap;

    fn add_fn(graph: &mut CodeGraph, name: &str, signature: &str, body_prefix: &str) {
        graph
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", name)
                    .with("path", "test.rs")
                    .with("line_start", 1i64)
                    .with("line_end", 2i64)
                    .with("signature", signature)
                    .with("body_prefix", body_prefix),
            )
            .expect("add fn");
    }

    fn add_fn_at(
        graph: &mut CodeGraph,
        name: &str,
        path: &str,
        lines: (i64, i64),
        body_prefix: &str,
    ) {
        let mut props = PropertyMap::new()
            .with("name", name)
            .with("path", path)
            .with("line_start", lines.0)
            .with("line_end", lines.1);
        if !body_prefix.is_empty() {
            props = props.with("body_prefix", body_prefix);
        }
        graph.add_node(NodeType::Function, props).expect("add fn");
    }

    #[test]
    fn test_role_rank_ordering() {
        assert!(role_rank("both") < role_rank("throws"));
        assert!(role_rank("throws") < role_rank("catches"));
        assert!(role_rank("catches") < role_rank("any"));
    }

    #[test]
    fn test_pattern_tables_non_empty_and_deduped() {
        assert!(!THROW_PATTERNS.is_empty());
        assert!(!CATCH_PATTERNS.is_empty());
        assert!(!GENERAL_PATTERNS.is_empty());

        let mut catch_sorted = CATCH_PATTERNS.to_vec();
        catch_sorted.sort();
        catch_sorted.dedup();
        assert_eq!(catch_sorted.len(), CATCH_PATTERNS.len());
    }

    #[test]
    fn test_mode_filtering_excludes_general_only_and_preserves_role() {
        let mut graph = CodeGraph::in_memory().expect("in-memory graph");
        add_fn(&mut graph, "gen_fn", "fn gen_fn()", "let error_code = 1;");
        add_fn(&mut graph, "throw_fn", "fn throw_fn()", "panic!(\"boom\");");
        add_fn(
            &mut graph,
            "catch_fn",
            "fn catch_fn()",
            "if err != nil { return; }",
        );
        add_fn(
            &mut graph,
            "both_fn",
            "def both_fn():",
            "try: x\nexcept E:\n    raise E",
        );

        let throws = search_by_error(&graph, None, "throws", 50);
        let throw_names: Vec<&str> = throws.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(throw_names, vec!["both_fn", "throw_fn"]);
        assert_eq!(throws.functions[0].error_role, "both");
        assert_eq!(throws.functions[1].error_role, "throws");

        let catches = search_by_error(&graph, None, "catches", 50);
        let catch_names: Vec<&str> = catches.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(catch_names, vec!["both_fn", "catch_fn"]);
        assert_eq!(catches.functions[0].error_role, "both");
        assert_eq!(catches.functions[1].error_role, "catches");

        let any = search_by_error(&graph, None, "any", 50);
        let any_roles: Vec<(&str, &str)> = any
            .functions
            .iter()
            .map(|f| (f.name.as_str(), f.error_role.as_str()))
            .collect();
        assert_eq!(
            any_roles,
            vec![
                ("both_fn", "both"),
                ("throw_fn", "throws"),
                ("catch_fn", "catches"),
                ("gen_fn", "any"),
            ]
        );
    }

    #[test]
    fn test_false_positive_exclusions() {
        let mut graph = CodeGraph::in_memory().expect("in-memory graph");
        add_fn(
            &mut graph,
            "result_only",
            "fn result_only() -> Result<i32, ()>",
            "Ok(1)",
        );
        add_fn(
            &mut graph,
            "ternary",
            "fn ternary(c: bool) -> i32",
            "let x = c ? 1 : 2;",
        );
        add_fn(
            &mut graph,
            "err_substrings",
            "fn override_cfg()",
            "let stderr = preferred + deferred + interrupt;",
        );
        add_fn(
            &mut graph,
            "anyhow_import",
            "fn anyhow_import()",
            "use anyhow::Result;",
        );
        add_fn(
            &mut graph,
            "thiserror_import",
            "fn thiserror_import()",
            "use thiserror::Error;",
        );
        add_fn(&mut graph, "real_err", "fn real_err(err: T)", "log(err);");

        let throws = search_by_error(&graph, None, "throws", 50);
        assert_eq!(throws.total_matches, 0);

        let catches = search_by_error(&graph, None, "catches", 50);
        assert_eq!(catches.total_matches, 0);

        let any = search_by_error(&graph, None, "any", 50);
        let any_roles: Vec<(&str, &str)> = any
            .functions
            .iter()
            .map(|f| (f.name.as_str(), f.error_role.as_str()))
            .collect();
        assert_eq!(
            any_roles,
            vec![("real_err", "any"), ("thiserror_import", "any")]
        );
        assert_eq!(any.functions[0].error_patterns, vec!["err"]);
    }

    #[test]
    fn test_new_throw_and_catch_patterns() {
        let mut graph = CodeGraph::in_memory().expect("in-memory graph");
        add_fn(&mut graph, "t_assert", "fn t_assert()", "assert!(ok);");
        add_fn(
            &mut graph,
            "t_unreachable",
            "fn t_unreachable()",
            "unreachable!();",
        );
        add_fn(&mut graph, "t_todo", "fn t_todo()", "todo!();");
        add_fn(&mut graph, "t_bail", "fn t_bail()", "bail!(\"x\");");
        add_fn(
            &mut graph,
            "t_ensure",
            "fn t_ensure()",
            "ensure!(ok, \"x\");",
        );
        add_fn(&mut graph, "t_anyhow", "fn t_anyhow()", "anyhow!(\"x\");");
        add_fn(
            &mut graph,
            "t_promise_reject",
            "function f()",
            "return Promise.reject(x);",
        );

        add_fn(&mut graph, "c_catch_brace", "function g()", "catch { ok(); }");
        add_fn(&mut graph, "c_errors_is", "func h()", "errors.Is(e, target)");
        add_fn(&mut graph, "c_errors_as", "func i()", "errors.As(e, &t)");
        add_fn(&mut graph, "c_map_err", "fn j()", "res.map_err(f)");
        add_fn(&mut graph, "c_unwrap_or", "fn k()", "res.unwrap_or(0)");

        let throws = search_by_error(&graph, None, "throws", 50);
        assert_eq!(throws.total_matches, 7);
        assert!(throws.functions.iter().all(|f| f.error_role == "throws"));

        let catches = search_by_error(&graph, None, "catches", 50);
        assert_eq!(catches.total_matches, 5);
        assert!(catches.functions.iter().all(|f| f.error_role == "catches"));
    }

    #[test]
    fn test_has_more_and_truncated_reflect_limit() {
        let mut graph = CodeGraph::in_memory().expect("in-memory graph");
        for i in 0..3 {
            add_fn(&mut graph, &format!("fn_{i}"), "fn f()", "panic!(\"x\");");
        }

        let limited = search_by_error(&graph, None, "throws", 2);
        assert_eq!(limited.total_matches, 3);
        assert_eq!(limited.functions.len(), 2);
        assert!(limited.has_more);
        assert!(limited.truncated);

        let exact = search_by_error(&graph, None, "throws", 3);
        assert_eq!(exact.total_matches, 3);
        assert_eq!(exact.functions.len(), 3);
        assert!(!exact.has_more);
        assert!(!exact.truncated);
    }

    #[test]
    fn test_disk_fallback_beyond_body_prefix_cap_and_missing_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file_path = tmp.path().join("errors.rs");
        let missing_path = tmp.path().join("missing.rs");

        // Lines 1..=4: ASCII body > 1024 bytes; throw past cap.
        let long_body = format!(
            "fn long_throw() {{\n//{}\n    panic!(\"late\");\n}}\n",
            "a".repeat(1100)
        );
        // Lines 5..=8: general match ("error") in prefix, real throw past cap.
        let upgrade_body = format!(
            "fn long_upgrade() {{\n    let error = 0; //{}\n    bail!(\"late\");\n}}\n",
            "u".repeat(1100)
        );
        // Lines 9..=12: UTF-8 boundary truncation at BODY_PREFIX_MAX_CHARS - 3.
        let utf8_header = "fn utf8_fn() {\n//";
        let utf8_pad = "b".repeat(BODY_PREFIX_MAX_CHARS - 3 - utf8_header.len());
        let utf8_body = format!("{utf8_header}{utf8_pad}🚀\n    errors.Is(e, t);\n}}\n");
        // Lines 13..=15: empty body_prefix node.
        let empty_prefix_body = "fn empty_prefix() {\n    errors.As(e, &t);\n}\n";
        // Lines 16..=18: short clean function (must not trigger disk fallback).
        let short_body = "fn clean() {\n    let x = 1;\n}\n";

        let long_prefix = codegraph_parser_api::truncate_body_prefix(&long_body).to_string();
        let upgrade_prefix = codegraph_parser_api::truncate_body_prefix(&upgrade_body).to_string();
        let utf8_prefix = codegraph_parser_api::truncate_body_prefix(&utf8_body).to_string();
        assert_eq!(long_prefix.len(), BODY_PREFIX_MAX_CHARS);
        assert!(!long_prefix.contains("panic!"));
        assert!(upgrade_prefix.contains("error"));
        assert!(!upgrade_prefix.contains("bail!"));
        assert_eq!(utf8_prefix.len(), BODY_PREFIX_MAX_CHARS - 3);
        assert!(!utf8_prefix.contains("errors.Is"));

        let content = format!("{long_body}{upgrade_body}{utf8_body}{empty_prefix_body}{short_body}");
        std::fs::write(&file_path, content).expect("write errors.rs");
        let path_str = file_path.to_string_lossy().to_string();
        let missing_str = missing_path.to_string_lossy().to_string();

        let mut graph = CodeGraph::in_memory().expect("in-memory graph");
        add_fn_at(&mut graph, "long_throw", &path_str, (1, 4), &long_prefix);
        add_fn_at(&mut graph, "long_upgrade", &path_str, (5, 8), &upgrade_prefix);
        add_fn_at(&mut graph, "utf8_fn", &path_str, (9, 12), &utf8_prefix);
        add_fn_at(&mut graph, "empty_prefix", &path_str, (13, 15), "");
        add_fn_at(&mut graph, "clean", &path_str, (16, 18), short_body);
        add_fn_at(
            &mut graph,
            "missing_file_fn",
            &missing_str,
            (1, 10),
            &"a".repeat(BODY_PREFIX_MAX_CHARS),
        );

        let any = search_by_error(&graph, None, "any", 50);
        assert_eq!(any.total_matches, 4);
        assert!(!any.has_more);
        assert!(!any.truncated);
        assert_eq!(any.disk_fallback_scanned, 4);
        assert_eq!(any.unreadable_truncated_nodes, 1);
        assert!(any
            .truncated_warning
            .as_deref()
            .expect("truncated_warning must be set")
            .contains("1"));
        let names: Vec<&str> = any.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["long_throw", "long_upgrade", "empty_prefix", "utf8_fn"]
        );
        assert_eq!(any.functions[0].error_role, "throws");
        assert_eq!(any.functions[1].error_role, "throws");
        assert_eq!(any.functions[1].error_patterns, vec!["bail!"]);
        assert_eq!(any.functions[2].error_role, "catches");
        assert_eq!(any.functions[3].error_role, "catches");

        let throws = search_by_error(&graph, None, "throws", 50);
        let throw_names: Vec<&str> = throws.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(throw_names, vec!["long_throw", "long_upgrade"]);
        assert_eq!(throws.disk_fallback_scanned, 4);
        assert_eq!(throws.unreadable_truncated_nodes, 1);

        let et_res = search_by_error(&graph, Some("errors.Is"), "catches", 50);
        assert_eq!(et_res.total_matches, 1);
        assert_eq!(et_res.functions[0].name, "utf8_fn");
    }
}
