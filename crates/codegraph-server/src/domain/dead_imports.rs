// Copyright 2025-2026 Andrey Vasilevsky <anvanster@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Dead import detection — transport-agnostic.
//!
//! A "dead import" is an import where file A imports module B but no function
//! in file A has a `Calls` edge (or structural usage) to any entity in module B.
//! External imports (modules not present in the graph) are reported separately
//! as "unresolved" — they cannot be verified and should not be flagged as dead.

use crate::domain::node_props;
use codegraph::{CodeGraph, Direction, EdgeType, NodeId, NodeType};
use serde::Serialize;

// ============================================================
// Result Types
// ============================================================

/// A confirmed dead import — the module is in the graph but never called.
#[derive(Debug, Serialize)]
pub(crate) struct DeadImport {
    /// Absolute path of the importing file.
    pub file: String,
    /// Name of the imported module.
    pub imported_module: String,
    /// Line number of the import statement (0 if unknown).
    pub line: usize,
}

/// An unresolved import — the module is not in the graph (external dependency).
#[derive(Debug, Serialize)]
pub(crate) struct UnresolvedImport {
    /// Absolute path of the importing file.
    pub file: String,
    /// Name of the imported module.
    pub imported_module: String,
}

/// Result of `find_dead_imports`.
#[derive(Debug, Serialize)]
pub(crate) struct DeadImportsResult {
    pub dead_imports: Vec<DeadImport>,
    pub unresolved_imports: Vec<UnresolvedImport>,
    pub total_imports: usize,
    pub dead_count: usize,
}

// ============================================================
// Domain Function
// ============================================================

/// Find dead imports across the graph (or a single file).
///
/// - `file_path`: when `Some`, restrict to that file; when `None`, scan all files.
///
/// Strategy per import edge (file A --Imports--> module B):
/// 1. If module B is marked `is_external` (bool or `"true"` string), or has no
///    `Contains` children and no path in the graph → unresolved (external).
/// 2. Collect functions in file A (via `Contains` edges from A's `CodeFile` node,
///    recursing into `Class`/`Type`/`Interface` containers with a cycle guard).
/// 3. For each function F in A, check whether any outgoing call-like edge
///    (`Calls`, `Invokes`, `Instantiates`, `RuntimeCalls`) reaches a node whose
///    path matches module B's path or exact module name segment/stem.
/// 4. Also check usage edges from contained nodes (including nested class/type/
///    interface members) to module B or its contained entities.
/// 5. If no such usage exists → dead import.
pub(crate) fn find_dead_imports(graph: &CodeGraph, file_path: Option<&str>) -> DeadImportsResult {
    let mut dead_imports = Vec::new();
    let mut unresolved_imports = Vec::new();
    let mut total_imports = 0usize;
    let target_file = file_path.map(normalize_path);

    // Collect CodeFile nodes to examine
    let file_node_ids: Vec<NodeId> = graph
        .iter_nodes()
        .filter_map(|(id, node)| {
            if node.node_type != NodeType::CodeFile {
                return None;
            }
            // Optionally restrict to a specific file path
            if let Some(ref fp) = target_file {
                if normalize_path(node_props::path(node)) != *fp {
                    return None;
                }
            }
            Some(id)
        })
        .collect();

    for file_id in file_node_ids {
        let file_node = match graph.get_node(file_id) {
            Ok(n) => n,
            Err(_) => continue,
        };
        let file_str = node_props::path(file_node).to_string();

        // Find all outgoing Imports edges from this file
        let import_targets = collect_import_targets(graph, file_id);

        // Collect functions inside this file (via Contains edges, including nested methods)
        let file_functions = collect_contained_functions(graph, file_id);

        for (module_id, module_name, import_line) in import_targets {
            total_imports += 1;

            // Determine whether this module is external (`is_external` as bool or "true" string,
            // matching domain/module_summary.rs, or an empty stub with no path).
            let is_external = graph
                .get_node(module_id)
                .ok()
                .map(|n| {
                    n.properties
                        .get_string("is_external")
                        .map(|v| v == "true")
                        .unwrap_or(false)
                        || n.properties.get_bool("is_external").unwrap_or(false)
                })
                .unwrap_or(false);
            let module_children = collect_contained_nodes(graph, module_id);

            if is_external || (module_children.is_empty() && !module_has_path(graph, module_id)) {
                unresolved_imports.push(UnresolvedImport {
                    file: file_str.clone(),
                    imported_module: module_name,
                });
                continue;
            }

            // Build the set of node IDs that "belong" to the imported module
            let module_path = graph
                .get_node(module_id)
                .ok()
                .map(|n| node_props::path(n).to_string())
                .unwrap_or_default();

            // Check whether any function in this file calls any entity in module B
            let is_used = file_functions.iter().any(|&func_id| {
                calls_any_in_module(graph, func_id, module_id, &module_path, &module_name)
            });

            // Also check non-function Contains children of the file (e.g. top-level uses)
            let is_used = is_used
                || file_references_module(graph, file_id, module_id, &module_path, &module_name);

            if !is_used {
                dead_imports.push(DeadImport {
                    file: file_str.clone(),
                    imported_module: module_name,
                    line: import_line,
                });
            }
        }
    }

    let dead_count = dead_imports.len();
    DeadImportsResult {
        dead_imports,
        unresolved_imports,
        total_imports,
        dead_count,
    }
}

// ============================================================
// Private Helpers
// ============================================================

/// Collect `(module_node_id, module_name, line)` for every outgoing `Imports`
/// (or `ImportsFrom`) edge from `file_id`.
fn collect_import_targets(graph: &CodeGraph, file_id: NodeId) -> Vec<(NodeId, String, usize)> {
    let neighbors = match graph.get_neighbors(file_id, Direction::Outgoing) {
        Ok(n) => n,
        Err(_) => return vec![],
    };

    neighbors
        .into_iter()
        .filter_map(|neighbor_id| {
            let edge_ids = graph.get_edges_between(file_id, neighbor_id).ok()?;
            let is_import = edge_ids.iter().any(|&eid| {
                graph
                    .get_edge(eid)
                    .map(|e| {
                        e.edge_type == EdgeType::Imports || e.edge_type == EdgeType::ImportsFrom
                    })
                    .unwrap_or(false)
            });
            if !is_import {
                return None;
            }
            let module_node = graph.get_node(neighbor_id).ok()?;
            let module_name = node_props::name(module_node).to_string();
            let line = node_props::line_start(module_node) as usize;
            Some((neighbor_id, module_name, line))
        })
        .collect()
}

/// Normalize path separators for cross-platform matching.
fn normalize_path(path: &str) -> String {
    path.replace('\\', "/")
}

/// Return true when `candidate_path` matches `module_path` (after separator
/// normalization) or contains `module_name` as an exact path segment sequence
/// (or exact file stem on the final segment).
fn path_matches_module(candidate_path: &str, module_path: &str, module_name: &str) -> bool {
    let norm_candidate = normalize_path(candidate_path);
    if !module_path.is_empty() && norm_candidate == normalize_path(module_path) {
        return true;
    }
    if module_name.is_empty() || norm_candidate.is_empty() {
        return false;
    }

    let norm_module = module_name.replace('\\', "/").replace("::", "/");
    let mod_segs: Vec<&str> = norm_module
        .split('/')
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .collect();
    if mod_segs.is_empty() {
        return false;
    }

    let cand_segs: Vec<&str> = norm_candidate
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if cand_segs.len() < mod_segs.len() {
        return false;
    }

    let last_mod_idx = mod_segs.len() - 1;
    let last_cand_idx = cand_segs.len() - 1;

    (0..=(cand_segs.len() - mod_segs.len())).any(|start| {
        mod_segs.iter().enumerate().all(|(offset, &mod_seg)| {
            let cand_idx = start + offset;
            let cand_seg = cand_segs[cand_idx];
            if cand_seg == mod_seg {
                return true;
            }
            if offset == last_mod_idx && cand_idx == last_cand_idx {
                return std::path::Path::new(cand_seg)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    == Some(mod_seg);
            }
            false
        })
    })
}

/// Collect `Function` nodes contained by `parent_id`, recursing into
/// `Class`, `Type`, and `Interface` containers with a cycle guard.
fn collect_contained_functions(graph: &CodeGraph, parent_id: NodeId) -> Vec<NodeId> {
    let mut functions = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut stack = vec![parent_id];
    visited.insert(parent_id);

    while let Some(current_id) = stack.pop() {
        for child_id in collect_contained_nodes(graph, current_id) {
            if !visited.insert(child_id) {
                continue;
            }
            if let Ok(node) = graph.get_node(child_id) {
                match node.node_type {
                    NodeType::Function => functions.push(child_id),
                    NodeType::Class | NodeType::Type | NodeType::Interface => {
                        stack.push(child_id);
                    }
                    _ => {}
                }
            }
        }
    }

    functions
}

/// Collect all `Contains` descendants of `parent_id`, recursing into
/// `Class`, `Type`, and `Interface` containers with a cycle guard.
fn collect_contained_recursive(graph: &CodeGraph, parent_id: NodeId) -> Vec<NodeId> {
    let mut result = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut stack = vec![parent_id];
    visited.insert(parent_id);

    while let Some(current_id) = stack.pop() {
        for child_id in collect_contained_nodes(graph, current_id) {
            if !visited.insert(child_id) {
                continue;
            }
            result.push(child_id);
            if let Ok(node) = graph.get_node(child_id) {
                if matches!(
                    node.node_type,
                    NodeType::Class | NodeType::Type | NodeType::Interface
                ) {
                    stack.push(child_id);
                }
            }
        }
    }

    result
}

/// Collect all directly-contained node IDs (any type) of a node.
fn collect_contained_nodes(graph: &CodeGraph, parent_id: NodeId) -> Vec<NodeId> {
    let neighbors = match graph.get_neighbors(parent_id, Direction::Outgoing) {
        Ok(n) => n,
        Err(_) => return vec![],
    };

    neighbors
        .into_iter()
        .filter(|&child_id| {
            graph
                .get_edges_between(parent_id, child_id)
                .unwrap_or_default()
                .iter()
                .any(|&eid| {
                    graph
                        .get_edge(eid)
                        .map(|e| e.edge_type == EdgeType::Contains)
                        .unwrap_or(false)
                })
        })
        .collect()
}

/// Return true when the module node has a non-empty path (i.e. it is a real source file
/// that was indexed, not a stub for an external dependency).
fn module_has_path(graph: &CodeGraph, module_id: NodeId) -> bool {
    graph
        .get_node(module_id)
        .map(|n| !node_props::path(n).is_empty())
        .unwrap_or(false)
}

/// Return true if `func_id` has an outgoing call-like edge (`Calls`, `Invokes`,
/// `Instantiates`, or `RuntimeCalls`) to any entity matching the imported module.
fn calls_any_in_module(
    graph: &CodeGraph,
    func_id: NodeId,
    module_id: NodeId,
    module_path: &str,
    module_name: &str,
) -> bool {
    let callee_neighbors = match graph.get_neighbors(func_id, Direction::Outgoing) {
        Ok(n) => n,
        Err(_) => return false,
    };

    callee_neighbors.iter().any(|&callee_id| {
        let is_call = graph
            .get_edges_between(func_id, callee_id)
            .unwrap_or_default()
            .iter()
            .any(|&eid| {
                graph
                    .get_edge(eid)
                    .map(|e| {
                        matches!(
                            e.edge_type,
                            EdgeType::Calls
                                | EdgeType::Invokes
                                | EdgeType::Instantiates
                                | EdgeType::RuntimeCalls
                        )
                    })
                    .unwrap_or(false)
            });
        if !is_call {
            return false;
        }
        // Direct match: callee is the module itself
        if callee_id == module_id {
            return true;
        }
        // Path/segment match: callee lives in or matches the module
        if let Ok(callee_node) = graph.get_node(callee_id) {
            return path_matches_module(node_props::path(callee_node), module_path, module_name);
        }
        false
    })
}

/// Check usage edges from contained entities of `file_id` (recursing into
/// `Class`, `Type`, and `Interface` containers with a cycle guard) to `module_id`
/// or any of its contained entities (catches calls, runtime calls, type-only usages,
/// inheritance, etc.). `Imports` and `Defines` are intentionally excluded because
/// import/definition edges do not prove usage.
fn file_references_module(
    graph: &CodeGraph,
    file_id: NodeId,
    module_id: NodeId,
    module_path: &str,
    module_name: &str,
) -> bool {
    // Collect module descendants for direct ID matching
    let module_children: std::collections::HashSet<NodeId> =
        collect_contained_recursive(graph, module_id)
            .into_iter()
            .collect();

    // Traverse Contains descendants only (never file_id itself or module_id/its children)
    let file_children = collect_contained_recursive(graph, file_id);

    const USAGE_EDGES: &[EdgeType] = &[
        EdgeType::Calls,
        EdgeType::RuntimeCalls,
        EdgeType::References,
        EdgeType::Uses,
        EdgeType::Instantiates,
        EdgeType::Invokes,
        EdgeType::Extends,
        EdgeType::Implements,
    ];

    file_children.iter().any(|&child_id| {
        if child_id == module_id || module_children.contains(&child_id) {
            return false;
        }
        let outgoing = match graph.get_neighbors(child_id, Direction::Outgoing) {
            Ok(n) => n,
            Err(_) => return false,
        };
        outgoing.iter().any(|&target_id| {
            let has_usage = graph
                .get_edges_between(child_id, target_id)
                .unwrap_or_default()
                .iter()
                .any(|&eid| {
                    graph
                        .get_edge(eid)
                        .map(|e| USAGE_EDGES.contains(&e.edge_type))
                        .unwrap_or(false)
                });
            if !has_usage {
                return false;
            }
            // Direct ID match
            if target_id == module_id || module_children.contains(&target_id) {
                return true;
            }
            // Path/segment match
            if let Ok(target_node) = graph.get_node(target_id) {
                return path_matches_module(
                    node_props::path(target_node),
                    module_path,
                    module_name,
                );
            }
            false
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use codegraph::PropertyMap;

    #[test]
    fn is_external_bool_and_string_are_unresolved() {
        let mut g = CodeGraph::in_memory().unwrap();
        let file = g
            .add_node(
                NodeType::CodeFile,
                PropertyMap::new().with("path", "/repo/src/main.rs"),
            )
            .unwrap();
        let ext_bool = g
            .add_node(
                NodeType::Module,
                PropertyMap::new()
                    .with("name", "ext_bool")
                    .with("path", "/virtual/ext_bool")
                    .with("is_external", true),
            )
            .unwrap();
        let ext_str = g
            .add_node(
                NodeType::Module,
                PropertyMap::new()
                    .with("name", "ext_str")
                    .with("path", "/virtual/ext_str")
                    .with("is_external", "true"),
            )
            .unwrap();
        let internal = g
            .add_node(
                NodeType::Module,
                PropertyMap::new()
                    .with("name", "internal_mod")
                    .with("path", "/repo/src/internal_mod.rs")
                    .with("is_external", false),
            )
            .unwrap();
        let internal_fn = g
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "unused_fn")
                    .with("path", "/repo/src/internal_mod.rs"),
            )
            .unwrap();
        g.add_edge(internal, internal_fn, EdgeType::Contains, PropertyMap::new())
            .unwrap();
        g.add_edge(file, ext_bool, EdgeType::Imports, PropertyMap::new())
            .unwrap();
        g.add_edge(file, ext_str, EdgeType::Imports, PropertyMap::new())
            .unwrap();
        g.add_edge(file, internal, EdgeType::Imports, PropertyMap::new())
            .unwrap();

        let res = find_dead_imports(&g, Some("/repo/src/main.rs"));
        assert_eq!(res.total_imports, 3);
        assert_eq!(res.unresolved_imports.len(), 2);
        assert_eq!(res.dead_count, 1);
        assert_eq!(res.dead_imports[0].imported_module, "internal_mod");
    }

    #[test]
    fn short_module_names_do_not_collide_with_substrings() {
        assert!(!path_matches_module("/database/x.rs", "", "db"));
        assert!(!path_matches_module("/src/db_pool.rs", "", "db"));
        assert!(!path_matches_module("/src/mydb.rs", "", "db"));
        assert!(!path_matches_module("/src/utils.rs", "", "util"));
        assert!(!path_matches_module("/src/iostream.rs", "", "io"));
        assert!(!path_matches_module("/src/logger.rs", "", "log"));

        assert!(path_matches_module("/src/db/conn.rs", "", "db"));
        assert!(path_matches_module("/src/db.rs", "", "db"));
        assert!(path_matches_module("/src/util.rs", "", "util"));
        assert!(path_matches_module("/src/io.go", "", "io"));
        assert!(path_matches_module("/src/log.rs", "", "log"));
        assert!(path_matches_module(r"C:\repo\src\db\conn.rs", "", "db"));
    }

    #[test]
    fn nested_class_method_usage_and_cycles() {
        let mut g = CodeGraph::in_memory().unwrap();
        let file = g
            .add_node(
                NodeType::CodeFile,
                PropertyMap::new().with("path", "/repo/src/app.rs"),
            )
            .unwrap();
        let cls_a = g
            .add_node(
                NodeType::Class,
                PropertyMap::new()
                    .with("name", "ServiceA")
                    .with("path", "/repo/src/app.rs"),
            )
            .unwrap();
        let iface_b = g
            .add_node(
                NodeType::Interface,
                PropertyMap::new()
                    .with("name", "Runner")
                    .with("path", "/repo/src/app.rs"),
            )
            .unwrap();
        let method = g
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "run")
                    .with("path", "/repo/src/app.rs"),
            )
            .unwrap();
        let mod_rt = g
            .add_node(
                NodeType::Module,
                PropertyMap::new()
                    .with("name", "rt")
                    .with("path", "/repo/src/rt.rs"),
            )
            .unwrap();
        let rt_fn = g
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "dispatch")
                    .with("path", "/repo/src/rt.rs"),
            )
            .unwrap();
        g.add_edge(file, cls_a, EdgeType::Contains, PropertyMap::new())
            .unwrap();
        g.add_edge(cls_a, iface_b, EdgeType::Contains, PropertyMap::new())
            .unwrap();
        // Cycle in Contains edges must terminate cleanly
        g.add_edge(iface_b, cls_a, EdgeType::Contains, PropertyMap::new())
            .unwrap();
        g.add_edge(iface_b, method, EdgeType::Contains, PropertyMap::new())
            .unwrap();
        g.add_edge(mod_rt, rt_fn, EdgeType::Contains, PropertyMap::new())
            .unwrap();
        g.add_edge(file, mod_rt, EdgeType::Imports, PropertyMap::new())
            .unwrap();
        g.add_edge(method, rt_fn, EdgeType::RuntimeCalls, PropertyMap::new())
            .unwrap();

        let res = find_dead_imports(&g, None);
        assert_eq!(res.total_imports, 1);
        assert_eq!(res.dead_count, 0);
    }

    #[test]
    fn windows_and_posix_file_path_normalization() {
        let mut g = CodeGraph::in_memory().unwrap();
        let file = g
            .add_node(
                NodeType::CodeFile,
                PropertyMap::new().with("path", r"C:\repo\src\main.rs"),
            )
            .unwrap();
        let mod_db = g
            .add_node(
                NodeType::Module,
                PropertyMap::new()
                    .with("name", "db")
                    .with("path", r"C:\repo\src\db.rs"),
            )
            .unwrap();
        let db_fn = g
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "query")
                    .with("path", "C:/repo/src/db.rs"),
            )
            .unwrap();
        let main_fn = g
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "entry")
                    .with("path", r"C:\repo\src\main.rs"),
            )
            .unwrap();
        g.add_edge(file, main_fn, EdgeType::Contains, PropertyMap::new())
            .unwrap();
        g.add_edge(mod_db, db_fn, EdgeType::Contains, PropertyMap::new())
            .unwrap();
        g.add_edge(file, mod_db, EdgeType::Imports, PropertyMap::new())
            .unwrap();
        g.add_edge(main_fn, db_fn, EdgeType::Invokes, PropertyMap::new())
            .unwrap();

        let res = find_dead_imports(&g, Some("C:/repo/src/main.rs"));
        assert_eq!(res.total_imports, 1);
        assert_eq!(res.dead_count, 0);
    }

    #[test]
    fn defines_edge_on_module_does_not_mask_dead_import() {
        let mut g = CodeGraph::in_memory().unwrap();
        let file = g
            .add_node(
                NodeType::CodeFile,
                PropertyMap::new().with("path", "/repo/src/a.rs"),
            )
            .unwrap();
        let mod_b = g
            .add_node(
                NodeType::Module,
                PropertyMap::new()
                    .with("name", "b")
                    .with("path", "/repo/src/b.rs"),
            )
            .unwrap();
        let sym_b = g
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "helper")
                    .with("path", "/repo/src/b.rs"),
            )
            .unwrap();
        g.add_edge(mod_b, sym_b, EdgeType::Contains, PropertyMap::new())
            .unwrap();
        g.add_edge(mod_b, sym_b, EdgeType::Defines, PropertyMap::new())
            .unwrap();
        g.add_edge(file, mod_b, EdgeType::Imports, PropertyMap::new())
            .unwrap();

        let res = find_dead_imports(&g, Some("/repo/src/a.rs"));
        assert_eq!(res.total_imports, 1);
        assert_eq!(res.dead_count, 1);
        assert_eq!(res.dead_imports[0].imported_module, "b");
    }
}
