// Copyright 2025-2026 Andrey Vasilevsky <anvanster@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Edit context assembly — transport-agnostic.
//!
//! Extracts get_edit_context from MCP server.
//! Composes: symbol source, callers, tests, memories, recent git changes.

use crate::ai_query::QueryEngine;
use crate::domain::{node_props, source_code, unused_code};
use crate::git_mining::GitExecutor;
use crate::memory::MemoryManager;
use codegraph::{CodeGraph, NodeId, NodeType};
use serde::Serialize;
use std::path::PathBuf;
use tokio::sync::RwLock;

// ============================================================
// Response Types
// ============================================================

/// A position within a file (line + character).
#[derive(Debug, Serialize)]
pub(crate) struct EditContextPosition {
    pub line: i64,
    pub character: i64,
}

/// A range within a file.
#[derive(Debug, Serialize)]
pub(crate) struct EditContextRange {
    pub start: EditContextPosition,
    pub end: EditContextPosition,
}

/// Location of the target symbol.
#[derive(Debug, Serialize)]
pub(crate) struct EditContextLocation {
    pub uri: String,
    pub range: EditContextRange,
}

/// The primary symbol section of the edit context.
#[derive(Debug, Serialize)]
pub(crate) struct EditContextSymbol {
    pub name: String,
    #[serde(rename = "type")]
    pub symbol_type: String,
    pub code: String,
    pub language: String,
    pub location: EditContextLocation,
}

/// A caller entry.
#[derive(Debug, Serialize)]
pub(crate) struct EditContextCaller {
    pub name: String,
    pub code: Option<String>,
    pub file: String,
    pub line: u32,
}

/// A related test entry.
#[derive(Debug, Serialize)]
pub(crate) struct EditContextTest {
    pub name: String,
    pub relationship: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// A memory entry.
#[derive(Debug, Serialize)]
pub(crate) struct EditContextMemory {
    pub id: String,
    pub title: String,
    pub content: String,
    pub kind: String,
    pub score: f32,
}

/// A recent git change entry.
#[derive(Debug, Serialize)]
pub(crate) struct EditContextGitChange {
    pub hash: String,
    pub subject: String,
    pub author: String,
    pub date: String,
}

/// Section presence flags in metadata.
#[derive(Debug, Serialize)]
pub(crate) struct EditContextSections {
    pub symbol: bool,
    pub callers: bool,
    pub tests: bool,
    pub memories: bool,
    #[serde(rename = "recentChanges")]
    pub recent_changes: bool,
}

/// Metadata about the edit context response.
#[derive(Debug, Serialize)]
pub(crate) struct EditContextMetadata {
    #[serde(rename = "totalTokens")]
    pub total_tokens: usize,
    #[serde(rename = "maxTokens")]
    pub max_tokens: usize,
    #[serde(rename = "queryTime")]
    pub query_time: u64,
    pub sections: EditContextSections,
    #[serde(rename = "usedFallback", skip_serializing_if = "Option::is_none")]
    pub used_fallback: Option<bool>,
    #[serde(rename = "fallbackMessage", skip_serializing_if = "Option::is_none")]
    pub fallback_message: Option<String>,
    #[serde(rename = "totalCallers", skip_serializing_if = "Option::is_none")]
    pub total_callers: Option<usize>,
    #[serde(rename = "callersTruncated", skip_serializing_if = "Option::is_none")]
    pub callers_truncated: Option<bool>,
    #[serde(rename = "totalTests", skip_serializing_if = "Option::is_none")]
    pub total_tests: Option<usize>,
    #[serde(rename = "testsTruncated", skip_serializing_if = "Option::is_none")]
    pub tests_truncated: Option<bool>,
}

/// Successful edit context result.
#[derive(Debug, Serialize)]
pub(crate) struct EditContextResult {
    pub symbol: EditContextSymbol,
    pub callers: Vec<EditContextCaller>,
    pub tests: Vec<EditContextTest>,
    pub memories: Vec<EditContextMemory>,
    #[serde(rename = "recentChanges")]
    pub recent_changes: Vec<EditContextGitChange>,
    pub metadata: EditContextMetadata,
}

/// Error result for edit context (symbol not found, etc.).
#[derive(Debug, Serialize)]
pub(crate) struct EditContextError {
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

// ============================================================
// Token Budgeting Helpers
// ============================================================

const TRUNCATION_MARKER: &str = "\n... [truncated]";
const COMPACT_TRUNCATION_MARKER: &str = "... [truncated]";
const ENVELOPE_SHELL: &str =
    r#"{"symbol":,"callers":[],"tests":[],"memories":[],"recentChanges":[],"metadata":}"#;

#[cfg(test)]
#[inline]
fn estimate_tokens(s: &str) -> usize {
    tokens_for_bytes(s.len())
}

#[inline]
fn tokens_for_bytes(bytes: usize) -> usize {
    bytes.saturating_add(3) / 4
}

#[inline]
fn json_value_tokens<T: Serialize>(value: &T) -> usize {
    serde_json::to_vec(value)
        .map(|v| tokens_for_bytes(v.len()))
        .unwrap_or(0)
}

/// Token cost of a serialized array element including up to 1 byte for its separating comma.
#[inline]
fn json_entry_tokens<T: Serialize>(value: &T) -> usize {
    serde_json::to_vec(value)
        .map(|v| tokens_for_bytes(v.len().saturating_add(1)))
        .unwrap_or(0)
}

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Truncate primary symbol code so the serialized `EditContextSymbol` fits within `symbol_budget`.
fn truncate_symbol_code(symbol: &mut EditContextSymbol, symbol_budget: usize) {
    if json_value_tokens(symbol) <= symbol_budget {
        return;
    }

    let original = std::mem::take(&mut symbol.code);

    // If even empty code exceeds the budget, leave code empty.
    if json_value_tokens(symbol) > symbol_budget {
        return;
    }

    // Binary search the longest UTF-8 prefix that fits with the truncation marker.
    let fits = |sym: &mut EditContextSymbol, prefix_end: usize, marker: &str| -> bool {
        sym.code.clear();
        sym.code.push_str(&original[..prefix_end]);
        sym.code.push_str(marker);
        json_value_tokens(sym) <= symbol_budget
    };

    let mut best = 0usize;
    let mut lo = 0usize;
    let mut hi = original.len();
    let mut found = false;

    while lo <= hi {
        let raw_mid = lo + (hi - lo) / 2;
        let mid = floor_char_boundary(&original, raw_mid);
        if fits(symbol, mid, TRUNCATION_MARKER) {
            best = best.max(mid);
            found = true;
            if raw_mid == original.len() {
                break;
            }
            lo = raw_mid + 1;
        } else {
            if raw_mid == 0 {
                break;
            }
            hi = raw_mid - 1;
        }
    }

    if found {
        // Prefer cutting on a line boundary if it preserves at least half the prefix.
        if best > 0 {
            if let Some(nl) = original[..best].rfind('\n') {
                if nl >= best / 2 && fits(symbol, nl, TRUNCATION_MARKER) {
                    return;
                }
            }
        }
        symbol.code.clear();
        symbol.code.push_str(&original[..best]);
        symbol.code.push_str(TRUNCATION_MARKER);
    } else if fits(symbol, 0, COMPACT_TRUNCATION_MARKER) {
        // Marker-only fallback already written into symbol.code.
    } else {
        symbol.code.clear();
    }
}

fn budget_git_changes(
    commits: Vec<EditContextGitChange>,
    git_budget: usize,
    used_tokens: &mut usize,
    max_tokens: usize,
) -> Vec<EditContextGitChange> {
    let mut git_tokens_used = 0usize;
    let mut kept = Vec::new();
    for commit in commits {
        let entry_tokens = json_entry_tokens(&commit);
        if git_tokens_used.saturating_add(entry_tokens) > git_budget
            || used_tokens.saturating_add(entry_tokens) > max_tokens
        {
            break;
        }
        git_tokens_used += entry_tokens;
        *used_tokens += entry_tokens;
        kept.push(commit);
    }
    kept
}

struct CallerCandidate {
    node_id: NodeId,
    entry: EditContextCaller,
    compact_tokens: usize,
}

struct TestCandidate {
    node_id: NodeId,
    entry: EditContextTest,
    compact_tokens: usize,
}

// ============================================================
// Domain Function
// ============================================================

/// Assemble comprehensive edit context for a file + line in a single call.
///
/// `file_path` should be the resolved filesystem path (not a URI).
/// `uri` is used in the response for location references.
///
/// Composes: symbol source, callers, tests, memories, and recent git changes.
/// Token budget is allocated with priority: symbol > callers > tests > memories > git.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn get_edit_context(
    graph: &RwLock<CodeGraph>,
    query_engine: &QueryEngine,
    memory_manager: &MemoryManager,
    workspace_folders: &[PathBuf],
    file_path: &str,
    uri: &str,
    line: u32,
    max_tokens: usize,
) -> Result<EditContextResult, EditContextError> {
    use crate::domain::node_resolution;

    let start_time = std::time::Instant::now();

    // --- Resolve target symbol ---
    let (target, used_fallback) = {
        let g = graph.read().await;
        match node_resolution::find_nearest_node(&g, file_path, line) {
            Some(result) => result,
            None => {
                return Err(EditContextError {
                    error: "No symbols found at this location. Try indexing the workspace first."
                        .to_string(),
                    uri: Some(uri.to_string()),
                    line: Some(line),
                });
            }
        }
    };

    // Extract symbol metadata
    let (name, node_type, language, sym_path, line_start, line_end) = {
        let g = graph.read().await;
        let node = match g.get_node(target) {
            Ok(n) => n,
            Err(_) => {
                return Err(EditContextError {
                    error: "Could not load node".to_string(),
                    uri: None,
                    line: None,
                });
            }
        };
        let name = node_props::name(node).to_string();
        let node_type = format!("{:?}", node.node_type).to_lowercase();
        let language = node
            .properties
            .get_string("language")
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                node.properties
                    .get_string("path")
                    .and_then(|p| {
                        std::path::Path::new(p)
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.to_string())
                    })
                    .unwrap_or_else(|| "unknown".to_string())
            });
        let sym_path = node_props::path(node).to_string();
        let line_start = node_props::line_start(node) as i64;
        let line_end = {
            let e = node_props::line_end(node) as i64;
            if e == 0 {
                line_start
            } else {
                e
            }
        };
        (name, node_type, language, sym_path, line_start, line_end)
    };

    let (fallback_used, fallback_message) = if used_fallback {
        (
            Some(true),
            Some(format!(
                "No symbol at line {}. Using nearest symbol '{}' instead.",
                line, name
            )),
        )
    } else {
        (None, None)
    };

    // --- Gather primary source, callers, and related tests upfront ---
    let source_code_str = {
        let g = graph.read().await;
        source_code::get_symbol_source(&g, target)
            .unwrap_or_else(|| "<source not available>".to_string())
    };

    // Callers: direct callers (depth 1), deduplicated and sorted deterministically.
    let caller_candidates: Vec<CallerCandidate> = {
        let raw_callers = query_engine.get_callers(target, 1).await;
        let mut seen_caller_ids = std::collections::HashSet::<NodeId>::new();
        let mut list = Vec::new();

        for caller in raw_callers {
            if !seen_caller_ids.insert(caller.node_id) {
                continue;
            }
            let entry = EditContextCaller {
                name: caller.symbol.name,
                code: None,
                file: caller.symbol.location.file,
                line: caller.symbol.location.line,
            };
            let compact_tokens = json_entry_tokens(&entry);
            list.push(CallerCandidate {
                node_id: caller.node_id,
                entry,
                compact_tokens,
            });
        }

        list.sort_by(|a, b| {
            a.entry
                .file
                .cmp(&b.entry.file)
                .then_with(|| a.entry.line.cmp(&b.entry.line))
                .then_with(|| a.entry.name.cmp(&b.entry.name))
                .then_with(|| a.node_id.cmp(&b.node_id))
        });
        list
    };

    // Related tests: Stage 1 reverse caller traversal (depth 3) filtered by is_test_node,
    // followed by Stage 2 same-file test functions.
    let test_candidates: Vec<TestCandidate> = {
        let raw_test_callers = query_engine.get_callers(target, 3).await;
        let mut seen_test_ids = std::collections::HashSet::<NodeId>::new();
        seen_test_ids.insert(target);

        let g = graph.read().await;
        let mut stage1: Vec<(String, TestCandidate)> = Vec::new();
        for caller in raw_test_callers {
            if let Ok(node) = g.get_node(caller.node_id) {
                if unused_code::is_test_node(node) && seen_test_ids.insert(caller.node_id) {
                    let entry = EditContextTest {
                        name: caller.symbol.name,
                        relationship: "calls_target".to_string(),
                        code: None,
                    };
                    let compact_tokens = json_entry_tokens(&entry);
                    stage1.push((
                        node_props::path(node).to_string(),
                        TestCandidate {
                            node_id: caller.node_id,
                            entry,
                            compact_tokens,
                        },
                    ));
                }
            }
        }
        stage1.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.entry.name.cmp(&b.1.entry.name))
                .then_with(|| a.1.node_id.cmp(&b.1.node_id))
        });

        let mut list: Vec<TestCandidate> = stage1.into_iter().map(|(_, c)| c).collect();

        // Stage 2: Same-file test functions.
        if let Ok(file_nodes) = g.query().property("path", sym_path.as_str()).execute() {
            let mut stage2: Vec<(String, TestCandidate)> = Vec::new();
            for node_id in file_nodes {
                if !seen_test_ids.insert(node_id) {
                    continue;
                }
                if let Ok(node) = g.get_node(node_id) {
                    if node.node_type == NodeType::Function && unused_code::is_test_node(node) {
                        let entry = EditContextTest {
                            name: node_props::name(node).to_string(),
                            relationship: "same_file".to_string(),
                            code: None,
                        };
                        let compact_tokens = json_entry_tokens(&entry);
                        stage2.push((
                            node_props::path(node).to_string(),
                            TestCandidate {
                                node_id,
                                entry,
                                compact_tokens,
                            },
                        ));
                    }
                }
            }
            stage2.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.1.entry.name.cmp(&b.1.entry.name))
                    .then_with(|| a.1.node_id.cmp(&b.1.node_id))
            });
            list.extend(stage2.into_iter().map(|(_, c)| c));
        }

        list
    };

    // --- Budget setup (envelope + worst-case metadata overhead) ---
    let probe_metadata = EditContextMetadata {
        total_tokens: max_tokens,
        max_tokens,
        query_time: u64::MAX,
        sections: EditContextSections {
            symbol: true,
            callers: true,
            tests: true,
            memories: true,
            recent_changes: true,
        },
        used_fallback: fallback_used,
        fallback_message: fallback_message.clone(),
        total_callers: if !caller_candidates.is_empty() {
            Some(caller_candidates.len())
        } else {
            None
        },
        callers_truncated: if !caller_candidates.is_empty() {
            Some(true)
        } else {
            None
        },
        total_tests: if !test_candidates.is_empty() {
            Some(test_candidates.len())
        } else {
            None
        },
        tests_truncated: if !test_candidates.is_empty() {
            Some(true)
        } else {
            None
        },
    };
    let metadata_bytes = serde_json::to_vec(&probe_metadata)
        .map(|v| v.len())
        .unwrap_or(0);
    let envelope_tokens = tokens_for_bytes(ENVELOPE_SHELL.len().saturating_add(metadata_bytes));
    let mut used_tokens = envelope_tokens;

    let symbol_cap = max_tokens * 30 / 100;
    let caller_budget = max_tokens / 4;
    let test_budget = max_tokens / 5;
    let memory_budget = max_tokens * 15 / 100;
    let git_budget = max_tokens / 10;

    let callers_compact_total: usize = caller_candidates.iter().map(|c| c.compact_tokens).sum();
    let tests_compact_total: usize = test_candidates.iter().map(|t| t.compact_tokens).sum();

    // Reserve modest room for compact caller/test index lists when max_tokens permits.
    let remaining_after_envelope = max_tokens.saturating_sub(used_tokens);
    let compact_index_reserve = callers_compact_total
        .min(caller_budget)
        .saturating_add(tests_compact_total.min(test_budget))
        .min(remaining_after_envelope / 2);

    // --- Section 1: Symbol source code (up to 30%, respecting compact index reserve) ---
    let mut symbol = EditContextSymbol {
        name: name.clone(),
        symbol_type: node_type,
        code: source_code_str,
        language,
        location: EditContextLocation {
            uri: uri.to_string(),
            range: EditContextRange {
                start: EditContextPosition {
                    line: line_start,
                    character: 0,
                },
                end: EditContextPosition {
                    line: line_end,
                    character: 0,
                },
            },
        },
    };
    let effective_symbol_budget = symbol_cap
        .min(remaining_after_envelope.saturating_sub(compact_index_reserve));
    truncate_symbol_code(&mut symbol, effective_symbol_budget);
    used_tokens += json_value_tokens(&symbol);

    // --- Sections 2 & 3, Pass 1: compact metadata lists for ALL callers and tests ---
    // Reserve modest room for compact test entries while adding compact callers so callers
    // cannot starve tests out of the index list.
    let test_compact_reserve = tests_compact_total
        .min(test_budget)
        .min(max_tokens.saturating_sub(used_tokens) / 2);

    let total_callers_found = caller_candidates.len();
    let mut callers: Vec<EditContextCaller> = Vec::new();
    let mut caller_node_ids: Vec<NodeId> = Vec::new();
    let mut caller_entry_tokens: Vec<usize> = Vec::new();
    let mut caller_tokens_used = 0usize;

    for candidate in caller_candidates {
        let entry_tokens = candidate.compact_tokens;
        let caller_limit = max_tokens.saturating_sub(test_compact_reserve);
        if used_tokens.saturating_add(entry_tokens) > caller_limit {
            break;
        }
        used_tokens += entry_tokens;
        caller_tokens_used += entry_tokens;
        caller_node_ids.push(candidate.node_id);
        caller_entry_tokens.push(entry_tokens);
        callers.push(candidate.entry);
    }
    let callers_truncated = callers.len() < total_callers_found;

    let total_tests_found = test_candidates.len();
    let mut tests: Vec<EditContextTest> = Vec::new();
    let mut test_node_ids: Vec<NodeId> = Vec::new();
    let mut test_entry_tokens: Vec<usize> = Vec::new();
    let mut test_tokens_used = 0usize;

    for candidate in test_candidates {
        let entry_tokens = candidate.compact_tokens;
        if used_tokens.saturating_add(entry_tokens) > max_tokens {
            break;
        }
        used_tokens += entry_tokens;
        test_tokens_used += entry_tokens;
        test_node_ids.push(candidate.node_id);
        test_entry_tokens.push(entry_tokens);
        tests.push(candidate.entry);
    }
    let tests_truncated = tests.len() < total_tests_found;

    // --- Section 2, Pass 2: enrich callers with code snippets only if strictly within budget ---
    for idx in 0..callers.len() {
        if caller_tokens_used >= caller_budget || used_tokens >= max_tokens {
            break;
        }
        let raw_code = {
            let g = graph.read().await;
            source_code::get_symbol_source(&g, caller_node_ids[idx])
        };
        let Some(code) = raw_code else {
            continue;
        };
        // Fast reject obviously oversized snippets before JSON-serializing.
        let max_extra_bytes = (caller_budget
            .saturating_sub(caller_tokens_used)
            .min(max_tokens.saturating_sub(used_tokens)))
        .saturating_mul(4)
        .saturating_add(32);
        if code.len() > max_extra_bytes {
            continue;
        }
        let old_tokens = caller_entry_tokens[idx];
        let candidate = EditContextCaller {
            name: callers[idx].name.clone(),
            code: Some(code),
            file: callers[idx].file.clone(),
            line: callers[idx].line,
        };
        let new_tokens = json_entry_tokens(&candidate);
        let next_caller_used = caller_tokens_used.saturating_sub(old_tokens).saturating_add(new_tokens);
        let next_total_used = used_tokens.saturating_sub(old_tokens).saturating_add(new_tokens);
        if next_caller_used <= caller_budget && next_total_used <= max_tokens {
            caller_tokens_used = next_caller_used;
            used_tokens = next_total_used;
            caller_entry_tokens[idx] = new_tokens;
            callers[idx] = candidate;
        }
    }

    // --- Section 3, Pass 2: enrich tests with code snippets only if strictly within budget ---
    for idx in 0..tests.len() {
        if test_tokens_used >= test_budget || used_tokens >= max_tokens {
            break;
        }
        let raw_code = {
            let g = graph.read().await;
            source_code::get_symbol_source(&g, test_node_ids[idx])
        };
        let Some(code) = raw_code else {
            continue;
        };
        let max_extra_bytes = (test_budget
            .saturating_sub(test_tokens_used)
            .min(max_tokens.saturating_sub(used_tokens)))
        .saturating_mul(4)
        .saturating_add(32);
        if code.len() > max_extra_bytes {
            continue;
        }
        let old_tokens = test_entry_tokens[idx];
        let candidate = EditContextTest {
            name: tests[idx].name.clone(),
            relationship: tests[idx].relationship.clone(),
            code: Some(code),
        };
        let new_tokens = json_entry_tokens(&candidate);
        let next_test_used = test_tokens_used.saturating_sub(old_tokens).saturating_add(new_tokens);
        let next_total_used = used_tokens.saturating_sub(old_tokens).saturating_add(new_tokens);
        if next_test_used <= test_budget && next_total_used <= max_tokens {
            test_tokens_used = next_test_used;
            used_tokens = next_total_used;
            test_entry_tokens[idx] = new_tokens;
            tests[idx] = candidate;
        }
    }

    // --- Section 4: Memories (strict pre-check, up to 15% of max_tokens) ---
    let memories: Vec<EditContextMemory> = {
        let search_query = if sym_path.is_empty() {
            name.clone()
        } else {
            sym_path.clone()
        };

        let config = crate::memory::SearchConfig {
            limit: 5,
            current_only: true,
            ..Default::default()
        };

        match memory_manager.search(&search_query, &config, &[]).await {
            Ok(results) => {
                let mut mem_tokens_used = 0usize;
                let mut mem_list = Vec::new();
                let mut seen_titles = std::collections::HashSet::new();

                for r in &results {
                    if !seen_titles.insert(r.memory.title.clone()) {
                        continue;
                    }
                    let entry = EditContextMemory {
                        id: r.memory.id.to_string(),
                        title: r.memory.title.clone(),
                        content: r.memory.content.clone(),
                        kind: r.memory.kind.discriminant_name().to_string(),
                        score: r.score,
                    };
                    let entry_tokens = json_entry_tokens(&entry);
                    if mem_tokens_used.saturating_add(entry_tokens) > memory_budget
                        || used_tokens.saturating_add(entry_tokens) > max_tokens
                    {
                        break;
                    }
                    mem_tokens_used += entry_tokens;
                    used_tokens += entry_tokens;
                    mem_list.push(entry);
                }

                mem_list
            }
            Err(_) => Vec::new(),
        }
    };

    // --- Section 5: Recent git changes (strict pre-check, up to 10% of max_tokens) ---
    let recent_changes: Vec<EditContextGitChange> = {
        let raw_commits = match workspace_folders.first().cloned() {
            Some(ws) => {
                let file_path_clone = sym_path.clone();
                tokio::task::spawn_blocking(move || {
                    let executor = GitExecutor::new(&ws).ok()?;
                    let log_output = executor
                        .log(
                            "%H%x00%s%x00%an%x00%ai",
                            Some(10),
                            Some(std::path::Path::new(&file_path_clone)),
                        )
                        .ok()?;

                    let commits: Vec<EditContextGitChange> = log_output
                        .lines()
                        .filter(|l| !l.is_empty())
                        .take(5)
                        .filter_map(|line| {
                            let parts: Vec<&str> = line.split('\0').collect();
                            if parts.len() >= 4 {
                                Some(EditContextGitChange {
                                    hash: parts[0][..8.min(parts[0].len())].to_string(),
                                    subject: parts[1].to_string(),
                                    author: parts[2].to_string(),
                                    date: parts[3].to_string(),
                                })
                            } else {
                                None
                            }
                        })
                        .collect();
                    Some(commits)
                })
                .await
                .ok()
                .flatten()
                .unwrap_or_default()
            }
            None => Vec::new(),
        };
        budget_git_changes(raw_commits, git_budget, &mut used_tokens, max_tokens)
    };

    let query_time = start_time.elapsed().as_millis() as u64;
    let total_tokens = used_tokens;

    // Capture section presence booleans before moving the Vecs.
    let has_symbol = !symbol.code.is_empty();
    let has_callers = !callers.is_empty();
    let has_tests = !tests.is_empty();
    let has_memories = !memories.is_empty();
    let has_recent_changes = !recent_changes.is_empty();

    Ok(EditContextResult {
        symbol,
        callers,
        tests,
        memories,
        recent_changes,
        metadata: EditContextMetadata {
            total_tokens,
            max_tokens,
            query_time,
            sections: EditContextSections {
                symbol: has_symbol,
                callers: has_callers,
                tests: has_tests,
                memories: has_memories,
                recent_changes: has_recent_changes,
            },
            used_fallback: fallback_used,
            fallback_message,
            total_callers: if callers_truncated {
                Some(total_callers_found)
            } else {
                None
            },
            callers_truncated: if callers_truncated { Some(true) } else { None },
            total_tests: if tests_truncated {
                Some(total_tests_found)
            } else {
                None
            },
            tests_truncated: if tests_truncated { Some(true) } else { None },
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use codegraph::{EdgeType, PropertyMap};
    use std::sync::Arc;

    fn add_fn_with_source(
        graph: &mut CodeGraph,
        name: &str,
        path: &str,
        line_start: i64,
        line_end: i64,
        source: &str,
    ) -> NodeId {
        let props = PropertyMap::new()
            .with("name", name)
            .with("path", path)
            .with("line_start", line_start)
            .with("line_end", line_end)
            .with("source", source);
        graph.add_node(NodeType::Function, props).unwrap()
    }

    async fn setup_engine(
        graph: CodeGraph,
    ) -> (Arc<RwLock<CodeGraph>>, QueryEngine, MemoryManager) {
        let graph = Arc::new(RwLock::new(graph));
        let engine = QueryEngine::new(Arc::clone(&graph));
        engine.build_indexes().await;
        let memory_manager = MemoryManager::new(None);
        (graph, engine, memory_manager)
    }

    #[tokio::test]
    async fn enforces_budget_with_compact_lists_when_bodies_exceed_20kb() {
        let mut g = CodeGraph::in_memory().unwrap();
        let target_src = "pub fn target_fn(x: i32) -> i32 { x + 1 }\n".repeat(8);
        let target = add_fn_with_source(&mut g, "target_fn", "/src/lib.rs", 1, 20, &target_src);

        let large_body = format!(
            "fn big_fn() {{\n{}}}\n",
            "    let step = compute_value(1, 2, 3, 4);\n".repeat(28)
        );
        assert!(large_body.len() > 1_100);

        // 12 direct callers (~14 KB total) + 12 calling tests at depth 2 (~14 KB total) -> >28 KB.
        for i in 0..12 {
            let caller = add_fn_with_source(
                &mut g,
                &format!("caller_{i:02}"),
                "/src/callers.rs",
                i * 40 + 1,
                i * 40 + 30,
                &large_body,
            );
            g.add_edge(caller, target, EdgeType::Calls, PropertyMap::new())
                .unwrap();

            let test_fn = add_fn_with_source(
                &mut g,
                &format!("test_case_{i:02}"),
                "/tests/cases.rs",
                i * 40 + 1,
                i * 40 + 30,
                &large_body,
            );
            g.add_edge(test_fn, caller, EdgeType::Calls, PropertyMap::new())
                .unwrap();
        }

        let (graph, engine, memory_manager) = setup_engine(g).await;
        let max_tokens = 2000;
        let result = get_edit_context(
            &graph,
            &engine,
            &memory_manager,
            &[],
            "/src/lib.rs",
            "file:///src/lib.rs",
            1,
            max_tokens,
        )
        .await
        .unwrap();

        let json = serde_json::to_string(&result).unwrap();
        let actual_tokens = estimate_tokens(&json);

        assert!(
            actual_tokens <= max_tokens,
            "serialized JSON exceeded budget: {actual_tokens} > {max_tokens} ({} bytes)",
            json.len()
        );
        assert!(result.metadata.total_tokens <= max_tokens);
        assert!(
            result.metadata.total_tokens >= actual_tokens,
            "total_tokens ({}) underreported actual JSON tokens ({actual_tokens})",
            result.metadata.total_tokens
        );
        // All 12 callers and all 12 tests appear as compact entries.
        assert_eq!(result.callers.len(), 12);
        assert_eq!(result.tests.len(), 12);
        assert!(result.callers.iter().all(|c| c.code.is_none()));
        assert!(result.tests.iter().all(|t| t.code.is_none()));
        assert!(result.metadata.callers_truncated.is_none());
        assert!(result.metadata.tests_truncated.is_none());
    }

    #[tokio::test]
    async fn truncates_huge_primary_symbol_and_preserves_compact_lists() {
        let mut g = CodeGraph::in_memory().unwrap();
        let huge_target = "    let line = do_work(alpha, beta, gamma);\n".repeat(300);
        assert!(huge_target.len() > 12_000);
        let target =
            add_fn_with_source(&mut g, "huge_target", "/src/huge.rs", 1, 300, &huge_target);

        for i in 0..5 {
            let caller = add_fn_with_source(
                &mut g,
                &format!("caller_{i:02}"),
                "/src/callers.rs",
                i * 10 + 1,
                i * 10 + 5,
                "fn c() {}",
            );
            g.add_edge(caller, target, EdgeType::Calls, PropertyMap::new())
                .unwrap();

            let test_fn = add_fn_with_source(
                &mut g,
                &format!("test_huge_{i:02}"),
                "/tests/huge_test.rs",
                i * 10 + 1,
                i * 10 + 5,
                "fn t() {}",
            );
            g.add_edge(test_fn, caller, EdgeType::Calls, PropertyMap::new())
                .unwrap();
        }

        let (graph, engine, memory_manager) = setup_engine(g).await;
        let max_tokens = 2000;
        let result = get_edit_context(
            &graph,
            &engine,
            &memory_manager,
            &[],
            "/src/huge.rs",
            "file:///src/huge.rs",
            10,
            max_tokens,
        )
        .await
        .unwrap();

        let json = serde_json::to_string(&result).unwrap();
        let actual_tokens = estimate_tokens(&json);

        assert!(result.symbol.code.contains("[truncated]"));
        assert_eq!(result.callers.len(), 5);
        assert_eq!(result.tests.len(), 5);
        assert!(actual_tokens <= max_tokens);
        assert!(result.metadata.total_tokens <= max_tokens);
        assert!(result.metadata.total_tokens >= actual_tokens);
    }

    #[tokio::test]
    async fn reverse_test_discovery_finds_tests_beyond_index_20() {
        let mut g = CodeGraph::in_memory().unwrap();
        let target = add_fn_with_source(&mut g, "target_fn", "/src/lib.rs", 1, 10, "fn target() {}");

        for i in 0..30 {
            add_fn_with_source(
                &mut g,
                &format!("test_unrelated_{i:02}"),
                "/tests/unrelated.rs",
                i * 5 + 1,
                i * 5 + 4,
                "fn unrelated() {}",
            );
        }

        let helper = add_fn_with_source(&mut g, "helper", "/src/helper.rs", 1, 5, "fn h() {}");
        g.add_edge(helper, target, EdgeType::Calls, PropertyMap::new())
            .unwrap();

        for i in 0..10 {
            let t = add_fn_with_source(
                &mut g,
                &format!("test_hits_{i:02}"),
                "/tests/hits.rs",
                i * 5 + 1,
                i * 5 + 4,
                "fn hit() {}",
            );
            let callee = if i < 5 { target } else { helper };
            g.add_edge(t, callee, EdgeType::Calls, PropertyMap::new())
                .unwrap();
        }

        let (graph, engine, memory_manager) = setup_engine(g).await;
        let result = get_edit_context(
            &graph,
            &engine,
            &memory_manager,
            &[],
            "/src/lib.rs",
            "file:///src/lib.rs",
            1,
            4000,
        )
        .await
        .unwrap();

        assert_eq!(result.tests.len(), 10);
        assert!(result.tests.iter().all(|t| t.relationship == "calls_target"));
        let names: Vec<&str> = result.tests.iter().map(|t| t.name.as_str()).collect();
        let expected: Vec<String> = (0..10).map(|i| format!("test_hits_{i:02}")).collect();
        assert_eq!(names, expected.iter().map(String::as_str).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn reports_caller_truncation_when_metadata_exceeds_budget() {
        let mut g = CodeGraph::in_memory().unwrap();
        let target = add_fn_with_source(&mut g, "target_fn", "/src/lib.rs", 1, 5, "fn t() {}");

        for i in 0..50 {
            let caller = add_fn_with_source(
                &mut g,
                &format!("very_long_caller_function_name_{i:02}"),
                "/src/deeply/nested/module/callers.rs",
                i * 5 + 1,
                i * 5 + 4,
                "fn c() {}",
            );
            g.add_edge(caller, target, EdgeType::Calls, PropertyMap::new())
                .unwrap();
        }

        let (graph, engine, memory_manager) = setup_engine(g).await;
        let max_tokens = 400;
        let result = get_edit_context(
            &graph,
            &engine,
            &memory_manager,
            &[],
            "/src/lib.rs",
            "file:///src/lib.rs",
            1,
            max_tokens,
        )
        .await
        .unwrap();

        let json = serde_json::to_string(&result).unwrap();
        assert!(estimate_tokens(&json) <= max_tokens);
        assert!(result.metadata.total_tokens <= max_tokens);
        assert_eq!(result.metadata.total_callers, Some(50));
        assert_eq!(result.metadata.callers_truncated, Some(true));
        assert!(result.callers.len() < 50);
    }

    #[test]
    fn budget_git_changes_strictly_caps_section_and_total() {
        let commits: Vec<EditContextGitChange> = (0..5)
            .map(|i| EditContextGitChange {
                hash: format!("abcdef{i:02}"),
                subject: format!("commit {i}: {}", "x".repeat(120)),
                author: "Developer".to_string(),
                date: "2026-01-01 00:00:00 +0000".to_string(),
            })
            .collect();

        let mut used = 100usize;
        let kept = budget_git_changes(commits, 100, &mut used, 180);
        assert_eq!(kept.len(), 1);
        assert!(used <= 180);
    }

    #[test]
    fn truncate_symbol_code_handles_multibyte_utf8() {
        let mut sym = EditContextSymbol {
            name: "f".to_string(),
            symbol_type: "function".to_string(),
            code: "let s = \"🚀é\";\n".repeat(100),
            language: "rust".to_string(),
            location: EditContextLocation {
                uri: "file:///a.rs".to_string(),
                range: EditContextRange {
                    start: EditContextPosition {
                        line: 1,
                        character: 0,
                    },
                    end: EditContextPosition {
                        line: 100,
                        character: 0,
                    },
                },
            },
        };
        truncate_symbol_code(&mut sym, 80);
        assert!(sym.code.contains("[truncated]"));
        assert!(json_value_tokens(&sym) <= 80);
    }
}
