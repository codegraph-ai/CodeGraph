// Copyright 2025-2026 Andrey Vasilevsky <anvanster@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Unused code detection — single source of truth for both LSP and MCP handlers.
//!
//! This module contains the domain logic for finding unused code symbols.
//! It has no dependency on tower-lsp, MCP protocol types, or serde_json::Value.

// Kept for the pro `find_unused_code` tool (see `mcp/tools.rs:1738`);
// community builds only call helpers such as `is_test_node`.
#![allow(dead_code)]

use crate::ai_query::QueryEngine;
use crate::domain::node_props;
use codegraph::{CodeGraph, NodeId, NodeType};

// ==========================================
// Parameters & Results
// ==========================================

pub(crate) struct FindUnusedCodeParams {
    /// Optional file path (not URI). If None, scope determines range.
    pub path: Option<String>,
    /// "file", "module", or "workspace"
    pub scope: String,
    pub include_tests: bool,
    pub confidence: f64,
}

pub(crate) struct UnusedCodeCandidate {
    pub name: String,
    pub node_id: NodeId,
    pub node_type: NodeType,
    pub confidence: f64,
    pub is_public: bool,
    pub line_start: u32,
    pub line_end: u32,
}

pub(crate) struct FindUnusedCodeResult {
    pub candidates: Vec<UnusedCodeCandidate>,
    pub total_checked: usize,
    pub scope: String,
    pub min_confidence: f64,
    /// Whether workspace/module scanning stopped early at the node cap.
    pub truncated: bool,
    /// Number of scope-matched nodes scanned before test filtering.
    pub scanned_nodes: usize,
}

const MAX_WORKSPACE_NODES: usize = 2000;

// ==========================================
// Core Domain Function
// ==========================================

/// Find unused code symbols in the graph.
///
/// Uses the richer detection strategy: checks callers via QueryEngine (respects
/// test filtering), structural usage (child methods, sibling functions), and
/// confidence scoring with framework-specific heuristics.
pub(crate) async fn find_unused_code(
    graph: &CodeGraph,
    query_engine: &QueryEngine,
    params: FindUnusedCodeParams,
) -> FindUnusedCodeResult {
    // Collect candidate nodes based on scope / path
    let (mut nodes_to_check, truncated, scanned_nodes): (Vec<NodeId>, bool, usize) =
        if let Some(ref path) = params.path {
            let norm_target = normalize_path(path);
            let mut matched: Vec<NodeId> = graph
                .iter_nodes()
                .filter_map(|(id, node)| {
                    if normalize_path(node_props::path(node)) == norm_target {
                        Some(id)
                    } else {
                        None
                    }
                })
                .collect();
            matched.sort_unstable();
            let count = matched.len();
            (matched, false, count)
        } else if params.scope == "workspace" || params.scope == "module" {
            let mut all = Vec::new();
            for node_type in &[
                NodeType::Function,
                NodeType::Class,
                NodeType::Variable,
                NodeType::Type,
                NodeType::Interface,
            ] {
                if let Ok(ids) = graph.query().node_type(*node_type).execute() {
                    all.extend(ids);
                }
            }
            // Exclude build output directories to avoid counting compiled duplicates
            all.retain(|&node_id| {
                graph
                    .get_node(node_id)
                    .map(|node| !is_build_output_path(node_props::path(node)))
                    .unwrap_or(true)
            });
            all.sort_unstable();
            let is_truncated = all.len() > MAX_WORKSPACE_NODES;
            all.truncate(MAX_WORKSPACE_NODES);
            let scanned = all.len();
            (all, is_truncated, scanned)
        } else {
            (vec![], false, 0)
        };

    // When include_tests is false, filter out test nodes from the candidate set
    if !params.include_tests {
        nodes_to_check.retain(|&node_id| {
            graph
                .get_node(node_id)
                .map(|node| !is_test_node(node))
                .unwrap_or(true)
        });
    }

    let total_checked = nodes_to_check.len();
    let mut candidates = Vec::new();

    for node_id in nodes_to_check {
        if let Ok(node) = graph.get_node(node_id) {
            // Skip structural node types (files, modules)
            if node.node_type == NodeType::CodeFile || node.node_type == NodeType::Module {
                continue;
            }

            let name = node_props::name(node);

            // Skip anonymous/synthetic names
            if name == "arrow_function"
                || name.is_empty()
                || name == "anonymous"
                || name == "constructor"
            {
                continue;
            }

            // Skip well-known entry points and lifecycle hooks
            if is_framework_entry_point(name) {
                continue;
            }

            // Skip well-known trait impl methods (called by Rust/language framework dispatch)
            if is_trait_impl_method(name) {
                continue;
            }

            // Check for callers (via Calls edges)
            let callers = query_engine.get_callers(node_id, 1).await;
            let total_callers = callers.len();

            // When include_tests is false, filter out callers that are test functions
            let effective_callers = if !params.include_tests {
                callers
                    .iter()
                    .filter(|c| {
                        graph
                            .get_node(c.node_id)
                            .map(|n| !is_test_node(n))
                            .unwrap_or(true)
                    })
                    .count()
            } else {
                total_callers
            };

            // Test helper detection: if a function has callers but ALL are
            // test functions, it's test infrastructure — not dead production code
            if !params.include_tests && effective_callers == 0 && total_callers > 0 {
                continue;
            }

            // Struct/class/interface-used-via-methods: if a type has child methods
            // (via Contains edges) that have callers, OR if sibling functions
            // in the same file are called, the type itself is in use
            if matches!(
                node.node_type,
                NodeType::Class | NodeType::Type | NodeType::Interface
            ) && (has_called_child_methods(graph, node_id, params.include_tests)
                || has_active_same_file_functions(graph, node_id, params.include_tests))
            {
                continue;
            }

            // Check for usage edges (excluding structural Contains/Defines/Imports edges)
            let has_usage_edge = graph
                .get_neighbors(node_id, codegraph::Direction::Incoming)
                .map(|neighbors| {
                    neighbors.iter().any(|&neighbor_id| {
                        if !params.include_tests {
                            if let Ok(n) = graph.get_node(neighbor_id) {
                                if is_test_node(n) {
                                    return false;
                                }
                            }
                        }
                        graph
                            .get_edges_between(neighbor_id, node_id)
                            .unwrap_or_default()
                            .iter()
                            .any(|&edge_id| {
                                graph
                                    .get_edge(edge_id)
                                    .map(|e| {
                                        matches!(
                                            e.edge_type,
                                            codegraph::EdgeType::References
                                                | codegraph::EdgeType::Uses
                                                | codegraph::EdgeType::Invokes
                                                | codegraph::EdgeType::Instantiates
                                                | codegraph::EdgeType::Extends
                                                | codegraph::EdgeType::Implements
                                                | codegraph::EdgeType::RuntimeCalls
                                        )
                                    })
                                    .unwrap_or(false)
                            })
                    })
                })
                .unwrap_or(false);

            if effective_callers == 0 && !has_usage_edge {
                let is_exported = node_props::is_public(node);
                let item_confidence = compute_unused_confidence(name, is_exported, node);

                if item_confidence >= params.confidence {
                    candidates.push(UnusedCodeCandidate {
                        name: name.to_string(),
                        node_id,
                        node_type: node.node_type,
                        confidence: item_confidence,
                        is_public: is_exported,
                        line_start: node_props::line_start(node),
                        line_end: node_props::line_end(node),
                    });
                }
            }
        }
    }

    FindUnusedCodeResult {
        candidates,
        total_checked,
        scope: params.scope,
        min_confidence: params.confidence,
        truncated,
        scanned_nodes,
    }
}

// ==========================================
// Shared Helpers (pub(crate) for related_tests)
// ==========================================

/// Check if a node is a test function or lives in a test file.
/// Delegates to `node_props::is_test_like` and additionally recognizes anchored
/// `test/` and `__tests__/` directory segments generated by
/// `generate_test_path_patterns`.
pub(crate) fn is_test_node(node: &codegraph::Node) -> bool {
    if node_props::is_test_like(node) {
        return true;
    }
    let norm_path = normalize_path(node_props::path(node));
    if let Some((dir, _file)) = norm_path.rsplit_once('/') {
        return dir
            .split('/')
            .any(|seg| matches!(seg, "test" | "__tests__"));
    }
    false
}

/// Generate candidate test file paths for a source file.
/// Given `/src/foo.ts`, generates patterns like `/src/foo.test.ts`, `/src/foo.spec.ts`,
/// `/src/tests/foo.ts`, `/src/__tests__/foo.ts`, `/src/foo_test.rs`, etc.
/// Path separators are normalized to `/`.
pub(crate) fn generate_test_path_patterns(source_path: &str) -> Vec<String> {
    let normalized = normalize_path(source_path);
    let (dir, filename) = match normalized.rsplit_once('/') {
        Some((d, f)) => (d, f),
        None => ("", normalized.as_str()),
    };
    let (stem, ext) = match filename.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s, e),
        _ => return vec![],
    };

    let join = |rel: &str| {
        if dir.is_empty() {
            if normalized.starts_with('/') {
                format!("/{rel}")
            } else {
                rel.to_string()
            }
        } else {
            format!("{dir}/{rel}")
        }
    };

    vec![
        // Adjacent test files: foo.test.ts, foo.spec.ts
        join(&format!("{stem}.test.{ext}")),
        join(&format!("{stem}.spec.{ext}")),
        // Rust/Go convention: foo_test.rs
        join(&format!("{stem}_test.{ext}")),
        // Subdirectory conventions: tests/foo.ts, __tests__/foo.ts, test/foo.ts
        join(&format!("tests/{stem}.{ext}")),
        join(&format!("__tests__/{stem}.{ext}")),
        join(&format!("test/{stem}.{ext}")),
        // Test file with _test suffix in subdirectory
        join(&format!("tests/{stem}_test.{ext}")),
    ]
}

// ==========================================
// Private Helpers
// ==========================================

/// Normalize path separators for cross-platform matching.
fn normalize_path(path: &str) -> String {
    path.replace('\\', "/")
}

/// Check if a path is inside a build output directory.
fn is_build_output_path(path: &str) -> bool {
    const EXCLUDED_DIRS: &[&str] = &["out", "dist", "target", "node_modules", "build"];
    path.split(['/', '\\'])
        .any(|component| EXCLUDED_DIRS.contains(&component))
}

/// Check if a struct/class/interface has child methods (via Contains edges) that are called.
fn has_called_child_methods(graph: &CodeGraph, node_id: NodeId, include_tests: bool) -> bool {
    let children = match graph.get_neighbors(node_id, codegraph::Direction::Outgoing) {
        Ok(c) => c,
        Err(_) => return false,
    };
    for &child_id in &children {
        let is_contained_fn = graph
            .get_edges_between(node_id, child_id)
            .unwrap_or_default()
            .iter()
            .any(|&eid| {
                graph
                    .get_edge(eid)
                    .map(|e| e.edge_type == codegraph::EdgeType::Contains)
                    .unwrap_or(false)
            });
        if !is_contained_fn {
            continue;
        }
        if let Ok(child) = graph.get_node(child_id) {
            if child.node_type != NodeType::Function {
                continue;
            }
            if !include_tests && is_test_node(child) {
                continue;
            }
        }
        if let Ok(neighbors) = graph.get_neighbors(child_id, codegraph::Direction::Incoming) {
            for &neighbor_id in &neighbors {
                if !include_tests
                    && graph
                        .get_node(neighbor_id)
                        .map(is_test_node)
                        .unwrap_or(false)
                {
                    continue;
                }
                let has_call = graph
                    .get_edges_between(neighbor_id, child_id)
                    .unwrap_or_default()
                    .iter()
                    .any(|&eid| {
                        graph
                            .get_edge(eid)
                            .map(|e| e.edge_type == codegraph::EdgeType::Calls)
                            .unwrap_or(false)
                    });
                if has_call {
                    return true;
                }
            }
        }
    }
    false
}

/// Check if a struct/class/interface shares its file with functions that have callers.
fn has_active_same_file_functions(
    graph: &CodeGraph,
    node_id: NodeId,
    include_tests: bool,
) -> bool {
    let path = match graph.get_node(node_id) {
        Ok(n) => {
            let p = node_props::path(n);
            if p.is_empty() {
                return false;
            }
            normalize_path(p)
        }
        Err(_) => return false,
    };
    let file_functions: Vec<NodeId> = graph
        .iter_nodes()
        .filter_map(|(id, node)| {
            if node.node_type == NodeType::Function
                && normalize_path(node_props::path(node)) == path
            {
                if !include_tests && is_test_node(node) {
                    return None;
                }
                Some(id)
            } else {
                None
            }
        })
        .collect();
    for func_id in file_functions {
        if func_id == node_id {
            continue;
        }
        if let Ok(neighbors) = graph.get_neighbors(func_id, codegraph::Direction::Incoming) {
            for &neighbor_id in &neighbors {
                if !include_tests
                    && graph
                        .get_node(neighbor_id)
                        .map(is_test_node)
                        .unwrap_or(false)
                {
                    continue;
                }
                let has_call = graph
                    .get_edges_between(neighbor_id, func_id)
                    .unwrap_or_default()
                    .iter()
                    .any(|&eid| {
                        graph
                            .get_edge(eid)
                            .map(|e| e.edge_type == codegraph::EdgeType::Calls)
                            .unwrap_or(false)
                    });
                if has_call {
                    return true;
                }
            }
        }
    }
    false
}

/// Check if a name is a well-known framework entry point or lifecycle hook.
fn is_framework_entry_point(name: &str) -> bool {
    matches!(
        name,
        // Rust/general
        "main" | "setup" | "Args"
        // JS test frameworks
        | "it"
        | "describe"
        | "beforeEach"
        | "afterEach"
        | "beforeAll"
        | "afterAll"
        // VS Code extension API
        | "activate"
        | "deactivate"
        // VS Code TreeDataProvider / WebviewProvider
        | "getTreeItem"
        | "getChildren"
        | "getParent"
        | "resolveTreeItem"
        | "resolveWebviewView"
        // VS Code FollowupProvider / ChatParticipant
        | "provideFollowups"
        | "provideCodeContext"
        | "buildEnhancedPrompt"
        // VS Code CodeActionProvider / CodeLensProvider
        | "provideCodeActions"
        | "provideCodeLenses"
        | "resolveCodeLens"
        // VS Code CompletionItemProvider
        | "provideCompletionItems"
        | "resolveCompletionItem"
        // VS Code LanguageModelTool
        | "invoke"
        | "prepareInvocation"
        // VS Code Disposable / lifecycle
        | "dispose"
        | "refresh"
        | "getIcon"
        // LSP protocol methods (called by LSP framework dispatch)
        | "initialized"
        | "shutdown"
        | "did_open"
        | "did_change"
        | "did_save"
        | "did_close"
        | "goto_definition"
        | "references"
        | "hover"
        | "document_symbol"
        | "prepare_call_hierarchy"
        | "incoming_calls"
        | "outgoing_calls"
        | "execute_command"
        | "completion"
        | "code_action"
        | "code_lens"
        | "formatting"
        | "rename"
        | "did_change_configuration"
    )
}

/// Check if a name is a well-known trait impl method (Rust/JS framework dispatch).
fn is_trait_impl_method(name: &str) -> bool {
    matches!(
        name,
        // Rust std trait impls
        "default"
            | "fmt"
            | "from"
            | "into"
            | "clone"
            | "clone_from"
            | "eq"
            | "ne"
            | "partial_cmp"
            | "cmp"
            | "hash"
            | "drop"
            | "deref"
            | "deref_mut"
            | "as_ref"
            | "as_mut"
            | "try_from"
            | "try_into"
            | "from_str"
            | "to_string"
            | "next"
            | "size_hint"
            // Serde
            | "serialize"
            | "deserialize"
            | "visit_str"
            | "visit_map"
            | "visit_seq"
            | "expecting"
            // Iterator/IntoIterator
            | "into_iter"
            | "from_iter"
            // Display/Debug/Error
            | "source"
            | "description"
            // Embedding/ML trait methods
            | "embed"
            | "embed_batch"
            | "dimension"
            | "encode"
            // Index/collection/metric trait methods
            | "insert"
            | "remove"
            | "get"
            | "contains"
            | "len"
            | "is_empty"
            | "iter"
            | "clear"
            | "distance"
            // Conversion/builder
            | "build"
            | "parse"
            | "new"
            // JS built-ins called by runtime
            | "toString"
            | "valueOf"
            | "toJSON"
            | "Symbol.iterator"
            | "[Symbol.iterator]"
    )
}

/// Compute confidence score for an unused code candidate.
/// Lower confidence = more likely a false positive.
fn compute_unused_confidence(name: &str, is_exported: bool, _node: &codegraph::Node) -> f64 {
    // Dynamic dispatch patterns — very likely called at runtime
    if name.contains("handler")
        || name.contains("Handler")
        || name.contains("callback")
        || name.contains("Callback")
        || name.contains("listener")
        || name.contains("Listener")
        || name.contains("middleware")
        || name.contains("Middleware")
    {
        return 0.2;
    }

    // MCP tool builder functions (called via collected vec, not direct call edges)
    if name.ends_with("_tool") {
        return 0.1;
    }

    // Serde default functions (referenced by #[serde(default = "...")] attribute)
    if name.starts_with("default_") {
        return 0.1;
    }

    // Migration functions (called by migration framework/runner)
    if name.starts_with("migrate_") || name.starts_with("migration_") {
        return 0.2;
    }

    // Event handler patterns (on_click, on_change, handleSubmit, etc.)
    if name.starts_with("on_")
        || (name.starts_with("on") && name.chars().nth(2).is_some_and(|c| c.is_uppercase()))
    {
        return 0.2;
    }
    if name.starts_with("handle") && name.chars().nth(6).is_some_and(|c| c.is_uppercase()) {
        return 0.2;
    }

    // Exported symbols — might be used by consumers outside the indexed workspace
    if is_exported {
        return 0.5;
    }

    // Private/unexported symbols with no callers — very likely unused
    0.9
}

#[cfg(test)]
mod tests {
    use super::*;
    use codegraph::{EdgeType, PropertyMap};
    use std::sync::Arc;
    use tokio::sync::RwLock;

    fn make_node(name: &str, path: &str) -> codegraph::Node {
        codegraph::Node {
            id: 1,
            node_type: NodeType::Function,
            properties: PropertyMap::new()
                .with("name", name)
                .with("path", path),
        }
    }

    async fn build_engine(graph: CodeGraph) -> (Arc<RwLock<CodeGraph>>, QueryEngine) {
        let graph = Arc::new(RwLock::new(graph));
        let engine = QueryEngine::new(Arc::clone(&graph));
        engine.build_indexes().await;
        (graph, engine)
    }

    #[test]
    fn is_test_node_precision_and_path_patterns() {
        assert!(!is_test_node(&make_node("helper", "/src/testing/helper.rs")));
        assert!(!is_test_node(&make_node("TestConfig", "/src/lib.rs")));
        assert!(!is_test_node(&make_node("test helper", "/src/lib.rs")));
        assert!(!is_test_node(&make_node("regular_fn", "/src/lib.rs")));

        // Delegated to `node_props::is_test_like`, which intentionally matches `/test_`
        // (see `node_props.rs:158-160, 200, 207` for `test_*.py` / `test_helpers.rs`).
        assert!(is_test_node(&make_node("helper", "/src/test_utils.rs")));

        assert!(is_test_node(&make_node("test_something", "/src/lib.rs")));
        assert!(is_test_node(&make_node("something", "/project/tests/my_test.rs")));
        assert!(is_test_node(&make_node("helper", "/src/test/helper.rs")));
        assert!(is_test_node(&make_node("helper", r"C:\repo\src\__tests__\helper.ts")));

        let patterns = generate_test_path_patterns(r"C:\repo\src\foo.ts");
        assert!(patterns.contains(&"C:/repo/src/foo.test.ts".to_string()));
        assert!(patterns.contains(&"C:/repo/src/tests/foo.ts".to_string()));
        assert!(patterns.contains(&"C:/repo/src/__tests__/foo.ts".to_string()));
        assert!(patterns.contains(&"C:/repo/src/test/foo.ts".to_string()));
        assert!(patterns.iter().all(|p| !p.contains('\\')));
    }

    #[tokio::test]
    async fn include_tests_honored_for_methods_and_same_file_functions() {
        let mut g = CodeGraph::in_memory().unwrap();
        let cls = g
            .add_node(
                NodeType::Class,
                PropertyMap::new()
                    .with("name", "MyClass")
                    .with("path", "/src/cls.rs")
                    .with("is_public", false),
            )
            .unwrap();
        let cls_method = g
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "run_cls")
                    .with("path", "/src/cls.rs")
                    .with("is_public", false),
            )
            .unwrap();
        let test_cls = g
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "test_cls")
                    .with("path", "/tests/cls.rs"),
            )
            .unwrap();
        g.add_edge(cls, cls_method, EdgeType::Contains, PropertyMap::new())
            .unwrap();
        g.add_edge(test_cls, cls_method, EdgeType::Calls, PropertyMap::new())
            .unwrap();

        let iface = g
            .add_node(
                NodeType::Interface,
                PropertyMap::new()
                    .with("name", "MyIface")
                    .with("path", "/src/iface.rs")
                    .with("is_public", false),
            )
            .unwrap();
        let iface_method = g
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "run_iface")
                    .with("path", "/src/iface.rs")
                    .with("is_public", false),
            )
            .unwrap();
        let test_iface = g
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "test_iface")
                    .with("path", "/tests/iface.rs"),
            )
            .unwrap();
        g.add_edge(iface, iface_method, EdgeType::Contains, PropertyMap::new())
            .unwrap();
        g.add_edge(test_iface, iface_method, EdgeType::Calls, PropertyMap::new())
            .unwrap();

        let _typ = g
            .add_node(
                NodeType::Type,
                PropertyMap::new()
                    .with("name", "MyType")
                    .with("path", "/src/typ.rs")
                    .with("is_public", false),
            )
            .unwrap();
        let sibling_fn = g
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "sibling_fn")
                    .with("path", "/src/typ.rs")
                    .with("is_public", false),
            )
            .unwrap();
        let test_typ = g
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "test_typ")
                    .with("path", "/tests/typ.rs"),
            )
            .unwrap();
        g.add_edge(test_typ, sibling_fn, EdgeType::Calls, PropertyMap::new())
            .unwrap();

        let (graph, engine) = build_engine(g).await;
        let guard = graph.read().await;

        let without_tests = find_unused_code(
            &guard,
            &engine,
            FindUnusedCodeParams {
                path: None,
                scope: "workspace".to_string(),
                include_tests: false,
                confidence: 0.5,
            },
        )
        .await;
        let names_without: Vec<&str> = without_tests
            .candidates
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert!(names_without.contains(&"MyClass"));
        assert!(names_without.contains(&"MyIface"));
        assert!(names_without.contains(&"MyType"));

        let with_tests = find_unused_code(
            &guard,
            &engine,
            FindUnusedCodeParams {
                path: None,
                scope: "workspace".to_string(),
                include_tests: true,
                confidence: 0.5,
            },
        )
        .await;
        let names_with: Vec<&str> = with_tests
            .candidates
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert!(!names_with.contains(&"MyClass"));
        assert!(!names_with.contains(&"MyIface"));
        assert!(!names_with.contains(&"MyType"));
    }

    #[tokio::test]
    async fn imports_edge_does_not_keep_symbol_alive_but_runtime_calls_does() {
        let mut g = CodeGraph::in_memory().unwrap();
        let file = g
            .add_node(
                NodeType::CodeFile,
                PropertyMap::new().with("path", "/src/main.rs"),
            )
            .unwrap();
        let imported_only = g
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "imported_only")
                    .with("path", "/src/lib.rs")
                    .with("is_public", false),
            )
            .unwrap();
        let runtime_target = g
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "runtime_target")
                    .with("path", "/src/lib.rs")
                    .with("is_public", false),
            )
            .unwrap();
        let prod_caller = g
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "prod_caller")
                    .with("path", "/src/main.rs")
                    .with("is_public", false),
            )
            .unwrap();
        g.add_edge(file, imported_only, EdgeType::Imports, PropertyMap::new())
            .unwrap();
        g.add_edge(
            prod_caller,
            runtime_target,
            EdgeType::RuntimeCalls,
            PropertyMap::new(),
        )
        .unwrap();

        let (graph, engine) = build_engine(g).await;
        let guard = graph.read().await;

        let res = find_unused_code(
            &guard,
            &engine,
            FindUnusedCodeParams {
                path: Some("/src/lib.rs".to_string()),
                scope: "file".to_string(),
                include_tests: false,
                confidence: 0.5,
            },
        )
        .await;
        let names: Vec<&str> = res.candidates.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["imported_only"]);
        assert!(!res.truncated);
        assert_eq!(res.scanned_nodes, 2);
    }

    #[tokio::test]
    async fn path_normalization_and_workspace_truncation_metadata() {
        let mut g = CodeGraph::in_memory().unwrap();
        g.add_node(
            NodeType::Function,
            PropertyMap::new()
                .with("name", "win_fn")
                .with("path", r"C:\repo\src\win.rs")
                .with("is_public", false),
        )
        .unwrap();
        for i in 0..2005 {
            g.add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", format!("bulk_fn_{i:04}"))
                    .with("path", "/src/bulk.rs")
                    .with("is_public", false),
            )
            .unwrap();
        }

        let (graph, engine) = build_engine(g).await;
        let guard = graph.read().await;

        let file_res = find_unused_code(
            &guard,
            &engine,
            FindUnusedCodeParams {
                path: Some("C:/repo/src/win.rs".to_string()),
                scope: "file".to_string(),
                include_tests: false,
                confidence: 0.5,
            },
        )
        .await;
        assert_eq!(file_res.candidates.len(), 1);
        assert_eq!(file_res.candidates[0].name, "win_fn");
        assert!(!file_res.truncated);
        assert_eq!(file_res.scanned_nodes, 1);

        let ws_res = find_unused_code(
            &guard,
            &engine,
            FindUnusedCodeParams {
                path: None,
                scope: "workspace".to_string(),
                include_tests: false,
                confidence: 0.5,
            },
        )
        .await;
        assert!(ws_res.truncated);
        assert_eq!(ws_res.scanned_nodes, MAX_WORKSPACE_NODES);
        assert_eq!(ws_res.total_checked, MAX_WORKSPACE_NODES);
    }
}
