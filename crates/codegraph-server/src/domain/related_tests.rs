// Copyright 2025-2026 Andrey Vasilevsky <anvanster@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Related test discovery — single source of truth for both LSP and MCP handlers.
//!
//! This module contains the domain logic for finding tests related to a symbol.
//! It has no dependency on tower-lsp, MCP protocol types, or serde_json::Value.

use crate::ai_query::QueryEngine;
use crate::domain::{node_props, unused_code};
use codegraph::{CodeGraph, NodeId, NodeType};

// ==========================================
// Parameters & Results
// ==========================================

pub(crate) struct FindRelatedTestsParams {
    /// File path (not URI) of the source file.
    pub path: String,
    /// Pre-resolved target node. If None, only same-file and adjacent-file searches run.
    pub target_node_id: Option<NodeId>,
    pub limit: usize,
}

pub(crate) struct RelatedTestEntry {
    pub name: String,
    pub node_id: NodeId,
    pub relationship: String,
    /// Raw file path (not URI).
    pub path: String,
}

pub(crate) struct FindRelatedTestsResult {
    pub tests: Vec<RelatedTestEntry>,
}

// ==========================================
// Core Domain Function
// ==========================================

/// Find tests related to a symbol or file.
///
/// Strategy:
/// 1. If a target symbol is found, find test functions that call it
///    (via reverse QueryEngine caller traversal, depth 3).
/// 2. Search for test functions in the same file.
/// 3. Search for test functions in adjacent test files (foo.test.ts, tests/foo.rs, etc).
pub(crate) async fn find_related_tests(
    graph: &CodeGraph,
    query_engine: &QueryEngine,
    params: FindRelatedTestsParams,
) -> FindRelatedTestsResult {
    let mut tests = Vec::new();
    let mut seen = std::collections::HashSet::<NodeId>::new();

    // Stage 1: if we have a target, find test functions that call it (reverse traversal)
    if let Some(target_id) = params.target_node_id {
        seen.insert(target_id);
        if params.limit > 0 {
            let callers = query_engine.get_callers(target_id, 3).await;
            let mut calling_tests: Vec<RelatedTestEntry> = callers
                .into_iter()
                .filter_map(|caller| {
                    let node = graph.get_node(caller.node_id).ok()?;
                    if !unused_code::is_test_node(node) || !seen.insert(caller.node_id) {
                        return None;
                    }
                    let path = node_props::path(node).to_string();
                    Some(RelatedTestEntry {
                        name: caller.symbol.name,
                        node_id: caller.node_id,
                        relationship: "calls_target".to_string(),
                        path,
                    })
                })
                .collect();

            calling_tests.sort_by(|a, b| {
                a.path
                    .cmp(&b.path)
                    .then_with(|| a.name.cmp(&b.name))
                    .then_with(|| a.node_id.cmp(&b.node_id))
            });
            calling_tests.truncate(params.limit);
            tests.extend(calling_tests);
        }
    }

    // Stage 2: find test functions in the same file
    if tests.len() < params.limit {
        if let Ok(file_nodes) = graph
            .query()
            .property("path", params.path.as_str())
            .execute()
        {
            for node_id in file_nodes {
                if !seen.insert(node_id) || tests.len() >= params.limit {
                    continue;
                }
                if let Ok(node) = graph.get_node(node_id) {
                    if node.node_type != NodeType::Function {
                        continue;
                    }
                    if unused_code::is_test_node(node) {
                        tests.push(RelatedTestEntry {
                            name: node_props::name(node).to_string(),
                            node_id,
                            relationship: "same_file".to_string(),
                            path: node_props::path(node).to_string(),
                        });
                    }
                }
            }
        }
    }

    // Stage 3: find test functions in adjacent test files
    if tests.len() < params.limit {
        let test_path_patterns = unused_code::generate_test_path_patterns(&params.path);
        for test_path in &test_path_patterns {
            if tests.len() >= params.limit {
                break;
            }
            if let Ok(test_nodes) = graph.query().property("path", test_path.as_str()).execute() {
                for node_id in test_nodes {
                    if !seen.insert(node_id) || tests.len() >= params.limit {
                        continue;
                    }
                    if let Ok(node) = graph.get_node(node_id) {
                        if node.node_type != NodeType::Function {
                            continue;
                        }
                        if unused_code::is_test_node(node) {
                            tests.push(RelatedTestEntry {
                                name: node_props::name(node).to_string(),
                                node_id,
                                relationship: "adjacent_file".to_string(),
                                path: test_path.clone(),
                            });
                        }
                    }
                }
            }
        }
    }

    FindRelatedTestsResult { tests }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codegraph::{EdgeType, PropertyMap};
    use std::sync::Arc;
    use tokio::sync::RwLock;

    fn add_fn(graph: &mut CodeGraph, name: &str, path: &str, line: i64) -> NodeId {
        let props = PropertyMap::new()
            .with("name", name)
            .with("path", path)
            .with("line_start", line)
            .with("line_end", line + 5);
        graph.add_node(NodeType::Function, props).unwrap()
    }

    async fn build_engine(graph: CodeGraph) -> (Arc<RwLock<CodeGraph>>, QueryEngine) {
        let graph = Arc::new(RwLock::new(graph));
        let engine = QueryEngine::new(Arc::clone(&graph));
        engine.build_indexes().await;
        (graph, engine)
    }

    #[tokio::test]
    async fn stage1_finds_all_calling_tests_beyond_many_unrelated_tests() {
        let mut g = CodeGraph::in_memory().unwrap();
        let target = add_fn(&mut g, "target_fn", "/src/lib.rs", 1);

        // Add >20 unrelated test functions that do not call target.
        for i in 0..30 {
            add_fn(&mut g, &format!("test_unrelated_{i:02}"), "/tests/unrelated.rs", i * 10 + 1);
        }

        // Add a helper chain to verify transitive depth 2 and depth 3 discovery.
        let helper_d1 = add_fn(&mut g, "helper_d1", "/src/helper.rs", 1);
        let helper_d2 = add_fn(&mut g, "helper_d2", "/src/helper.rs", 20);
        g.add_edge(helper_d1, target, EdgeType::Calls, PropertyMap::new())
            .unwrap();
        g.add_edge(helper_d2, helper_d1, EdgeType::Calls, PropertyMap::new())
            .unwrap();

        // Add 16 calling tests (14 direct, 1 depth-2, 1 depth-3).
        for i in 0..14 {
            let t = add_fn(&mut g, &format!("test_caller_{i:02}"), "/tests/callers.rs", i * 10 + 1);
            g.add_edge(t, target, EdgeType::Calls, PropertyMap::new())
                .unwrap();
        }
        let t14 = add_fn(&mut g, "test_caller_14", "/tests/callers.rs", 141);
        g.add_edge(t14, helper_d1, EdgeType::Calls, PropertyMap::new())
            .unwrap();
        let t15 = add_fn(&mut g, "test_caller_15", "/tests/callers.rs", 151);
        g.add_edge(t15, helper_d2, EdgeType::Calls, PropertyMap::new())
            .unwrap();

        let (graph, engine) = build_engine(g).await;
        let guard = graph.read().await;
        let result = find_related_tests(
            &guard,
            &engine,
            FindRelatedTestsParams {
                path: "/src/lib.rs".to_string(),
                target_node_id: Some(target),
                limit: 20,
            },
        )
        .await;

        assert_eq!(result.tests.len(), 16);
        assert!(result
            .tests
            .iter()
            .all(|t| t.relationship == "calls_target"));
        let names: Vec<&str> = result.tests.iter().map(|t| t.name.as_str()).collect();
        let expected: Vec<String> = (0..16).map(|i| format!("test_caller_{i:02}")).collect();
        assert_eq!(names, expected.iter().map(String::as_str).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn stage1_sorts_deterministically_and_respects_limit() {
        let mut g = CodeGraph::in_memory().unwrap();
        let target = add_fn(&mut g, "target_fn", "/src/lib.rs", 1);

        let entries = [
            ("/tests/b.rs", "test_z"),
            ("/tests/a.rs", "test_c"),
            ("/tests/a.rs", "test_a"),
            ("/tests/b.rs", "test_a"),
            ("/tests/a.rs", "test_b"),
        ];
        for (idx, (path, name)) in entries.iter().enumerate() {
            let t = add_fn(&mut g, name, path, (idx as i64) * 10 + 1);
            g.add_edge(t, target, EdgeType::Calls, PropertyMap::new())
                .unwrap();
        }

        let (graph, engine) = build_engine(g).await;
        let guard = graph.read().await;
        let result = find_related_tests(
            &guard,
            &engine,
            FindRelatedTestsParams {
                path: "/src/lib.rs".to_string(),
                target_node_id: Some(target),
                limit: 3,
            },
        )
        .await;

        let got: Vec<(&str, &str)> = result
            .tests
            .iter()
            .map(|t| (t.path.as_str(), t.name.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("/tests/a.rs", "test_a"),
                ("/tests/a.rs", "test_b"),
                ("/tests/a.rs", "test_c"),
            ]
        );
    }

    #[tokio::test]
    async fn stage1_deduplicates_multi_path_test_and_handles_zero_limit() {
        let mut g = CodeGraph::in_memory().unwrap();
        let target = add_fn(&mut g, "target_fn", "/src/lib.rs", 1);
        let helper = add_fn(&mut g, "helper", "/src/helper.rs", 1);
        let test_fn = add_fn(&mut g, "test_multi_path", "/tests/multi.rs", 1);

        g.add_edge(helper, target, EdgeType::Calls, PropertyMap::new())
            .unwrap();
        g.add_edge(test_fn, target, EdgeType::Calls, PropertyMap::new())
            .unwrap();
        g.add_edge(test_fn, helper, EdgeType::Calls, PropertyMap::new())
            .unwrap();

        let (graph, engine) = build_engine(g).await;
        let guard = graph.read().await;

        let result = find_related_tests(
            &guard,
            &engine,
            FindRelatedTestsParams {
                path: "/src/lib.rs".to_string(),
                target_node_id: Some(target),
                limit: 10,
            },
        )
        .await;
        assert_eq!(result.tests.len(), 1);
        assert_eq!(result.tests[0].name, "test_multi_path");

        let zero = find_related_tests(
            &guard,
            &engine,
            FindRelatedTestsParams {
                path: "/src/lib.rs".to_string(),
                target_node_id: Some(target),
                limit: 0,
            },
        )
        .await;
        assert!(zero.tests.is_empty());
    }
}
