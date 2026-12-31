// Copyright 2025-2026 Andrey Vasilevsky <anvanster@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Curated context assembly — transport-agnostic.
//!
//! Extracts get_curated_context from MCP server.
//! Pipeline: search → resolve → expand → enrich → curate.

use crate::ai_query::{QueryEngine, SearchOptions};
use crate::domain::{node_props, source_code};
use crate::memory::MemoryManager;
use codegraph::{CodeGraph, Direction, EdgeType, NodeId};
use serde::Serialize;
use std::collections::HashSet;
use tokio::sync::RwLock;

// ============================================================
// Response Types
// ============================================================

/// A primary symbol match in the curated context.
#[derive(Debug, Serialize)]
pub(crate) struct CuratedSymbol {
    pub name: String,
    pub kind: String,
    pub file: String,
    pub line: u32,
    pub score: f32,
    #[serde(rename = "matchReason")]
    pub match_reason: String,
    pub code: Option<String>,
}

/// A dependency of a primary symbol.
#[derive(Debug, Serialize)]
pub(crate) struct CuratedDependency {
    pub name: String,
    pub kind: String,
    pub file: String,
    pub relationship: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// A memory entry in the curated context.
#[derive(Debug, Serialize)]
pub(crate) struct CuratedMemory {
    pub title: String,
    pub content: String,
    pub kind: String,
    #[serde(rename = "relatedFile")]
    pub related_file: String,
}

/// Metadata about the curated context response.
#[derive(Debug, Serialize)]
pub(crate) struct CuratedContextMetadata {
    #[serde(rename = "totalTokens")]
    pub total_tokens: usize,
    #[serde(rename = "maxTokens")]
    pub max_tokens: usize,
    #[serde(rename = "queryTime")]
    pub query_time: u64,
    #[serde(rename = "symbolsFound")]
    pub symbols_found: usize,
    #[serde(rename = "symbolsIncluded")]
    pub symbols_included: usize,
    #[serde(rename = "dependenciesIncluded")]
    pub dependencies_included: usize,
    #[serde(rename = "memoriesIncluded")]
    pub memories_included: usize,
    pub truncated: bool,
    #[serde(rename = "omittedSymbols")]
    pub omitted_symbols: usize,
    #[serde(rename = "omittedDeps")]
    pub omitted_deps: usize,
    #[serde(rename = "omittedMemories")]
    pub omitted_memories: usize,
    #[serde(rename = "depCodeOmitted")]
    pub dep_code_omitted: usize,
}

/// Successful curated context result.
#[derive(Debug, Serialize)]
pub(crate) struct CuratedContextResult {
    pub query: String,
    pub symbols: Vec<CuratedSymbol>,
    pub dependencies: Vec<CuratedDependency>,
    pub memories: Vec<CuratedMemory>,
    pub metadata: CuratedContextMetadata,
}

/// Error result when no symbols are found.
#[derive(Debug, Serialize)]
pub(crate) struct CuratedContextError {
    pub error: String,
    pub query: String,
    pub suggestion: String,
}

// ============================================================
// Domain Function
// ============================================================

/// Discover and assemble cross-codebase context for a natural language query.
///
/// `anchor_path` is an optional resolved filesystem path used to prioritize
/// results from the anchor file.
pub(crate) async fn get_curated_context(
    graph: &RwLock<CodeGraph>,
    query_engine: &QueryEngine,
    memory_manager: &MemoryManager,
    query: &str,
    anchor_path: Option<&str>,
    max_tokens: usize,
    max_symbols: usize,
) -> Result<CuratedContextResult, CuratedContextError> {
    let start_time = std::time::Instant::now();
    let mut total_tokens = 0usize;

    // --- Step 1: Search for relevant symbols ---
    let options = SearchOptions {
        limit: max_symbols * 3,
        include_private: true,
        compact: false,
        ..Default::default()
    };
    let search_result = query_engine.symbol_search(query, &options).await;

    // Sort: anchor file matches first, then by score
    let mut matches = search_result.results;
    if let Some(anchor) = anchor_path {
        matches.sort_by(|a, b| {
            let a_anchor = a.symbol.location.file == anchor;
            let b_anchor = b.symbol.location.file == anchor;
            b_anchor.cmp(&a_anchor).then(b.score.total_cmp(&a.score))
        });
    }
    let top_matches: Vec<_> = matches.into_iter().take(max_symbols).collect();

    if top_matches.is_empty() {
        return Err(CuratedContextError {
            error: format!("No symbols found matching '{}'", query),
            query: query.to_string(),
            suggestion: "Try a different query or ensure the workspace is indexed.".to_string(),
        });
    }

    // --- Step 2: Resolve full source for top matches ---
    let symbol_budget = max_tokens.saturating_mul(40) / 100;
    let mut symbols = Vec::new();
    let mut primary_node_ids = Vec::new();
    let mut primary_files = Vec::new();
    let mut seen_primary_files = HashSet::new();
    let mut symbols_tokens = 0usize;
    let mut omitted_symbols = 0usize;

    for m in &top_matches {
        let code = {
            let g = graph.read().await;
            source_code::get_symbol_source(&g, m.node_id)
        };
        let code_tokens = code.as_deref().map(estimate_text_tokens).unwrap_or(0);
        let item_tokens = code_tokens.saturating_add(SYMBOL_METADATA_TOKENS);
        if !fits_budget(
            symbols_tokens,
            symbol_budget,
            total_tokens,
            max_tokens,
            item_tokens,
        ) {
            omitted_symbols += 1;
            continue;
        }
        symbols_tokens += item_tokens;
        total_tokens += item_tokens;
        primary_node_ids.push(m.node_id);
        record_primary_file(
            &mut primary_files,
            &mut seen_primary_files,
            &m.symbol.location.file,
        );

        symbols.push(CuratedSymbol {
            name: m.symbol.name.clone(),
            kind: m.symbol.kind.clone(),
            file: m.symbol.location.file.clone(),
            line: m.symbol.location.line,
            score: m.score,
            match_reason: m.match_reason.clone(),
            code,
        });
    }

    // --- Step 3: Expand — walk dependencies from primary symbols ---
    let dep_budget = max_tokens.saturating_mul(25) / 100;
    let mut dependencies = Vec::new();
    let mut dep_tokens = 0usize;
    let mut omitted_deps = 0usize;
    let mut dep_code_omitted = 0usize;
    let mut seen_dep_ids: HashSet<NodeId> = HashSet::new();
    for &nid in &primary_node_ids {
        seen_dep_ids.insert(nid);
    }

    for &nid in &primary_node_ids {
        let edges = {
            let g = graph.read().await;
            get_edges(&g, nid, Direction::Outgoing)
        };
        let import_edges: Vec<_> = edges
            .iter()
            .filter(|(_, _, t)| *t == EdgeType::Imports || *t == EdgeType::Calls)
            .take(5)
            .cloned()
            .collect();

        for (_, target, edge_type) in import_edges {
            if !seen_dep_ids.insert(target) {
                continue;
            }
            let (dep_name, dep_file, dep_kind, relationship) = {
                let g = graph.read().await;
                match g.get_node(target) {
                    Ok(dep_node) => (
                        node_props::name(dep_node).to_string(),
                        node_props::path(dep_node).to_string(),
                        format!("{:?}", dep_node.node_type).to_lowercase(),
                        format!("{:?}", edge_type).to_lowercase(),
                    ),
                    Err(_) => continue,
                }
            };

            if !fits_budget(
                dep_tokens,
                dep_budget,
                total_tokens,
                max_tokens,
                DEP_METADATA_TOKENS,
            ) {
                omitted_deps += 1;
                continue;
            }

            let code = {
                let g = graph.read().await;
                source_code::get_symbol_source(&g, target)
            };
            let code_tokens = code.as_deref().map(estimate_text_tokens).unwrap_or(0);
            let with_code_tokens = code_tokens.saturating_add(DEP_METADATA_TOKENS);
            let include_code = code_tokens <= dep_budget / 3
                && fits_budget(
                    dep_tokens,
                    dep_budget,
                    total_tokens,
                    max_tokens,
                    with_code_tokens,
                );
            if include_code {
                dep_tokens += with_code_tokens;
                total_tokens += with_code_tokens;
                dependencies.push(CuratedDependency {
                    name: dep_name,
                    kind: dep_kind,
                    file: dep_file,
                    relationship,
                    code,
                });
            } else {
                if code.as_deref().is_some_and(|c| !c.is_empty()) {
                    dep_code_omitted += 1;
                }
                dep_tokens += DEP_METADATA_TOKENS;
                total_tokens += DEP_METADATA_TOKENS;
                dependencies.push(CuratedDependency {
                    name: dep_name,
                    kind: dep_kind,
                    file: dep_file,
                    relationship,
                    code: None,
                });
            }
        }
    }

    // --- Step 4: Enrich — memories related to primary files ---
    let memory_budget = max_tokens.saturating_mul(15) / 100;
    let mut memories = Vec::new();
    let mut mem_tokens = 0usize;
    let mut omitted_memories = 0usize;
    let mut seen_mem_titles = HashSet::new();

    for file in primary_files.iter().take(3) {
        if !fits_budget(
            mem_tokens,
            memory_budget,
            total_tokens,
            max_tokens,
            MEMORY_METADATA_TOKENS,
        ) {
            break;
        }
        let config = crate::memory::SearchConfig {
            limit: 3,
            current_only: true,
            ..Default::default()
        };
        if let Ok(results) = memory_manager.search(file, &config, &[]).await {
            for r in &results {
                if !seen_mem_titles.insert(r.memory.title.clone()) {
                    continue;
                }
                let content_tokens = estimate_text_tokens(&r.memory.content);
                let item_tokens = content_tokens.saturating_add(MEMORY_METADATA_TOKENS);
                if !fits_budget(
                    mem_tokens,
                    memory_budget,
                    total_tokens,
                    max_tokens,
                    item_tokens,
                ) {
                    omitted_memories += 1;
                    continue;
                }
                mem_tokens += item_tokens;
                total_tokens += item_tokens;
                memories.push(CuratedMemory {
                    title: r.memory.title.clone(),
                    content: r.memory.content.clone(),
                    kind: r.memory.kind.discriminant_name().to_string(),
                    related_file: file.clone(),
                });
            }
        }
    }

    // --- Step 5: Curate — assemble response ---
    let query_time = start_time.elapsed().as_millis() as u64;
    let actual_total_tokens = symbols_tokens + dep_tokens + mem_tokens;
    let symbols_found = search_result.total_matches;
    let symbols_included = symbols.len();
    let dependencies_included = dependencies.len();
    let memories_included = memories.len();
    let truncated = omitted_symbols > 0
        || omitted_deps > 0
        || omitted_memories > 0
        || dep_code_omitted > 0;

    Ok(CuratedContextResult {
        query: query.to_string(),
        symbols,
        dependencies,
        memories,
        metadata: CuratedContextMetadata {
            total_tokens: actual_total_tokens,
            max_tokens,
            query_time,
            symbols_found,
            symbols_included,
            dependencies_included,
            memories_included,
            truncated,
            omitted_symbols,
            omitted_deps,
            omitted_memories,
            dep_code_omitted,
        },
    })
}

// ============================================================
// Private Helpers
// ============================================================

const SYMBOL_METADATA_TOKENS: usize = 4;
const DEP_METADATA_TOKENS: usize = 4;
const MEMORY_METADATA_TOKENS: usize = 4;

fn estimate_text_tokens(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.len().div_ceil(4)
    }
}

fn fits_budget(
    section_tokens: usize,
    section_budget: usize,
    total_tokens: usize,
    max_tokens: usize,
    item_tokens: usize,
) -> bool {
    section_tokens.saturating_add(item_tokens) <= section_budget
        && total_tokens.saturating_add(item_tokens) <= max_tokens
}

fn record_primary_file(files: &mut Vec<String>, seen: &mut HashSet<String>, file: &str) {
    if seen.insert(file.to_string()) {
        files.push(file.to_string());
    }
}

/// Collect edges from a node in the given direction.
fn get_edges(
    graph: &CodeGraph,
    node_id: NodeId,
    direction: Direction,
) -> Vec<(NodeId, NodeId, EdgeType)> {
    let neighbors = match graph.get_neighbors(node_id, direction) {
        Ok(n) => n,
        Err(_) => return Vec::new(),
    };

    let mut edges = Vec::new();
    for neighbor_id in neighbors {
        let (source, target) = match direction {
            Direction::Outgoing => (node_id, neighbor_id),
            Direction::Incoming => (neighbor_id, node_id),
            Direction::Both => {
                if let Ok(edge_ids) = graph.get_edges_between(node_id, neighbor_id) {
                    for edge_id in edge_ids {
                        if let Ok(edge) = graph.get_edge(edge_id) {
                            edges.push((edge.source_id, edge.target_id, edge.edge_type));
                        }
                    }
                }
                if let Ok(edge_ids) = graph.get_edges_between(neighbor_id, node_id) {
                    for edge_id in edge_ids {
                        if let Ok(edge) = graph.get_edge(edge_id) {
                            edges.push((edge.source_id, edge.target_id, edge.edge_type));
                        }
                    }
                }
                continue;
            }
        };
        if let Ok(edge_ids) = graph.get_edges_between(source, target) {
            for edge_id in edge_ids {
                if let Ok(edge) = graph.get_edge(edge_id) {
                    edges.push((edge.source_id, edge.target_id, edge.edge_type));
                }
            }
        }
    }
    edges
}

#[cfg(test)]
mod tests {
    use super::*;
    use codegraph::{NodeType, PropertyMap};
    use std::sync::Arc;

    fn add_fn_with_source(
        graph: &mut CodeGraph,
        name: &str,
        path: &str,
        line: i64,
        source: &str,
    ) -> NodeId {
        graph
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", name)
                    .with("path", path)
                    .with("line_start", line)
                    .with("line_end", line)
                    .with("source", source),
            )
            .expect("add function node")
    }

    fn accounted_tokens(result: &CuratedContextResult) -> usize {
        let sym: usize = result
            .symbols
            .iter()
            .map(|s| {
                s.code.as_deref().map(estimate_text_tokens).unwrap_or(0) + SYMBOL_METADATA_TOKENS
            })
            .sum();
        let dep: usize = result
            .dependencies
            .iter()
            .map(|d| d.code.as_deref().map(estimate_text_tokens).unwrap_or(0) + DEP_METADATA_TOKENS)
            .sum();
        let mem: usize = result
            .memories
            .iter()
            .map(|m| estimate_text_tokens(&m.content) + MEMORY_METADATA_TOKENS)
            .sum();
        sym + dep + mem
    }

    #[test]
    fn estimate_text_tokens_is_nonzero_for_non_empty() {
        assert_eq!(estimate_text_tokens(""), 0);
        assert_eq!(estimate_text_tokens("a"), 1);
        assert_eq!(estimate_text_tokens("abcd"), 1);
        assert_eq!(estimate_text_tokens("abcde"), 2);
    }

    #[test]
    fn fits_budget_enforces_sub_budget_and_max_tokens() {
        assert!(fits_budget(10, 15, 10, 100, 5));
        assert!(!fits_budget(11, 15, 11, 100, 5));
        assert!(!fits_budget(10, 15, 96, 100, 5));
        assert!(!fits_budget(0, 0, 0, 0, 1));
    }

    #[test]
    fn primary_files_preserve_insertion_order_deterministically() {
        let mut files = Vec::new();
        let mut seen = HashSet::new();
        for path in ["z.rs", "a.rs", "z.rs", "m.rs", "a.rs"] {
            record_primary_file(&mut files, &mut seen, path);
        }
        assert_eq!(files, vec!["z.rs", "a.rs", "m.rs"]);
    }

    #[tokio::test]
    async fn dep_expansion_fills_past_first_edge_without_unconditional_break() {
        let graph = Arc::new(RwLock::new(CodeGraph::in_memory().expect("in-memory graph")));
        {
            let mut g = graph.write().await;
            let primary = add_fn_with_source(&mut g, "alpha_root", "/src/root.rs", 1, &"a".repeat(80));
            let dep_a = add_fn_with_source(&mut g, "helper_one", "/src/deps.rs", 1, &"x".repeat(16));
            let dep_b = add_fn_with_source(&mut g, "helper_two", "/src/deps.rs", 5, &"y".repeat(16));
            let dep_c = add_fn_with_source(&mut g, "helper_three", "/src/deps.rs", 9, &"z".repeat(16));
            let dep_big = add_fn_with_source(&mut g, "helper_huge", "/src/deps.rs", 13, &"w".repeat(120));

            for dep in [dep_a, dep_b, dep_c, dep_big] {
                g.add_edge(primary, dep, EdgeType::Calls, PropertyMap::new())
                    .expect("add calls edge");
            }
        }
        let engine = QueryEngine::new(Arc::clone(&graph));
        engine.build_indexes().await;
        let memory = MemoryManager::new(None);

        let result = get_curated_context(&graph, &engine, &memory, "alpha", None, 200, 1)
            .await
            .expect("curated context");

        assert_eq!(result.metadata.symbols_included, 1);
        assert_eq!(result.metadata.dependencies_included, 4);
        assert_eq!(result.metadata.dep_code_omitted, 1);
        assert_eq!(result.metadata.omitted_deps, 0);
        assert!(result.metadata.truncated);
        assert_eq!(result.metadata.total_tokens, accounted_tokens(&result));
        assert!(result.metadata.total_tokens <= 200);
    }

    #[tokio::test]
    async fn strict_max_tokens_and_truncation_metadata_never_overshoot() {
        let graph = Arc::new(RwLock::new(CodeGraph::in_memory().expect("in-memory graph")));
        {
            let mut g = graph.write().await;
            let p1 = add_fn_with_source(&mut g, "alpha_one", "/src/mod_a.rs", 1, &"a".repeat(80));
            let p2 = add_fn_with_source(&mut g, "alpha_two", "/src/mod_b.rs", 1, &"b".repeat(80));
            let p3 = add_fn_with_source(&mut g, "alpha_three", "/src/mod_c.rs", 1, &"c".repeat(80));
            let p4 = add_fn_with_source(&mut g, "alpha_four", "/src/mod_d.rs", 1, &"d".repeat(80));

            let dep_a = add_fn_with_source(&mut g, "helper_a", "/src/deps.rs", 1, &"x".repeat(16));
            let dep_b = add_fn_with_source(&mut g, "helper_b", "/src/deps.rs", 5, &"y".repeat(16));
            let dep_c = add_fn_with_source(&mut g, "helper_c", "/src/deps.rs", 9, &"z".repeat(16));
            let dep_d = add_fn_with_source(&mut g, "helper_d", "/src/deps.rs", 13, &"v".repeat(16));
            let dep_big = add_fn_with_source(&mut g, "helper_big", "/src/deps.rs", 17, &"w".repeat(120));

            for p in [p1, p2, p3, p4] {
                for dep in [dep_a, dep_b, dep_c, dep_d, dep_big] {
                    g.add_edge(p, dep, EdgeType::Calls, PropertyMap::new())
                        .expect("add calls edge");
                }
            }
        }
        let engine = QueryEngine::new(Arc::clone(&graph));
        engine.build_indexes().await;
        let memory = MemoryManager::new(None);

        // max_tokens = 120 => symbol_budget = 48 (fits 2 x 24), dep_budget = 30.
        let result = get_curated_context(&graph, &engine, &memory, "alpha", None, 120, 4)
            .await
            .expect("curated context");

        assert_eq!(result.metadata.symbols_included, 2);
        assert_eq!(result.metadata.omitted_symbols, 2);
        assert!(result.metadata.dep_code_omitted >= 1);
        assert!(result.metadata.omitted_deps >= 1);
        assert!(result.metadata.truncated);
        assert_eq!(result.metadata.total_tokens, accounted_tokens(&result));
        assert!(result.metadata.total_tokens <= 120);

        let json = serde_json::to_value(&result.metadata).expect("serialize metadata");
        assert_eq!(json.get("truncated").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(json.get("omittedSymbols").and_then(|v| v.as_u64()), Some(2));
        assert!(json.get("omittedDeps").and_then(|v| v.as_u64()).is_some());
        assert!(json.get("omittedMemories").and_then(|v| v.as_u64()).is_some());
        assert!(json.get("depCodeOmitted").and_then(|v| v.as_u64()).is_some());

        // max_tokens = 0 => nothing fits and nothing overshoots.
        let zero = get_curated_context(&graph, &engine, &memory, "alpha", None, 0, 4)
            .await
            .expect("zero budget context");
        assert_eq!(zero.metadata.total_tokens, 0);
        assert_eq!(zero.metadata.symbols_included, 0);
        assert_eq!(zero.metadata.dependencies_included, 0);
        assert_eq!(zero.metadata.memories_included, 0);
        assert_eq!(zero.metadata.omitted_symbols, 4);
        assert!(zero.metadata.truncated);
    }
}
