// Copyright 2025-2026 Andrey Vasilevsky <anvanster@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Impact analysis — transport-agnostic.
//!
//! Extracts analyze_impact from MCP server.

use crate::ai_query::QueryEngine;
use crate::domain::node_props;
use codegraph::{CodeGraph, Direction, EdgeType, NamespacedBackend, NodeId, StorageBackend};
use serde::Serialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tokio::sync::RwLock;

// ============================================================
// Response Types
// ============================================================

/// A symbol directly impacted by a change (depth = 1, all edge types).
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ImpactedSymbol {
    pub node_id: String,
    pub name: String,
    pub depth: u32,
    /// Semantic impact type: "caller", "reference", "subclass", "implementation".
    pub impact_type: String,
    /// File path on disk (empty string if unknown).
    pub path: String,
    pub line_start: u32,
    pub line_end: u32,
    pub col_start: u32,
    pub col_end: u32,
    /// "breaking" | "warning" | "info"
    pub severity: String,
    /// Whether the impacted symbol is a test function or lives in a test file.
    pub is_test: bool,
    /// Raw edge type string for debugging (e.g. "Calls", "References").
    pub edge_type_str: String,
}

/// An indirect impact item (reached via 2-level BFS from direct impacts).
#[derive(Debug, Clone, Serialize)]
pub(crate) struct IndirectImpactItem {
    pub node_id: String,
    pub path: String,
    /// Chain of paths from the changed symbol to this item (for display).
    pub via_path: Vec<String>,
    pub severity: String,
}

/// A consumer of the changed symbol found in another indexed project.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct CrossProjectImpact {
    pub project: String,
    /// Name of the consuming function/symbol in the other project.
    pub symbol_name: String,
    pub path: String,
    pub line_start: u32,
    /// How the symbol is consumed: "caller", "includer", "type_reference".
    pub impact_type: String,
    /// Signature of the consuming function (if available).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// "breaking" | "warning" | "info"
    pub severity: String,
}

/// Result of `analyze_impact`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ImpactResult {
    pub symbol_id: String,
    pub symbol_name: String,
    pub change_type: String,
    /// Direct impacts (all incoming edge types, depth = 1).
    pub impacted: Vec<ImpactedSymbol>,
    /// Indirect impacts (2-level BFS from direct impact nodes).
    pub indirect_impacted: Vec<IndirectImpactItem>,
    /// Consumers in other indexed projects.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cross_project_impacts: Vec<CrossProjectImpact>,
    pub total_impacted: usize,
    pub direct_impacted: usize,
    pub risk_level: String,
    pub files_affected: usize,
    pub breaking_changes: usize,
    pub warnings: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used_fallback: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_message: Option<String>,
}

// ============================================================
// Domain Function
// ============================================================

/// Analyze the blast radius of a change to a symbol.
///
/// `change_type` is one of: "modify" | "delete" | "rename"
///
/// Computes direct impact from all incoming edge types (not just calls), then BFS
/// 2 levels from each direct impact for indirect impact. Uses `query_engine.get_callers()`
/// for risk-level calculation (broader caller count at depth 3).
pub(crate) async fn analyze_impact(
    graph: &RwLock<CodeGraph>,
    query_engine: &QueryEngine,
    start_node: NodeId,
    change_type: &str,
    used_fallback: bool,
    requested_line: Option<u32>,
    current_project_slug: Option<&str>,
) -> ImpactResult {
    let symbol_name = {
        let g = graph.read().await;
        g.get_node(start_node)
            .ok()
            .map(|n| node_props::name(n).to_string())
            .unwrap_or_default()
    };

    // Use query_engine for risk assessment (callers to depth 3, calls edges only)
    let all_callers = query_engine.get_callers(start_node, 3).await;

    // Compute direct impacts via graph reads (all incoming edge types)
    let mut direct_impacts: Vec<(NodeId, ImpactedSymbol)> = Vec::new();
    let mut affected_files: HashSet<String> = HashSet::new();

    {
        let g = graph.read().await;
        if let Ok(neighbors) = g.get_neighbors(start_node, Direction::Incoming) {
            for source_id in neighbors {
                if let Ok(edge_ids) = g.get_edges_between(source_id, start_node) {
                    for edge_id in edge_ids {
                        if let Ok(edge) = g.get_edge(edge_id) {
                            let impact_type = match edge.edge_type {
                                EdgeType::Calls => "caller",
                                EdgeType::References => "reference",
                                EdgeType::Extends => "subclass",
                                EdgeType::Implements => "implementation",
                                _ => "reference",
                            };
                            let severity = match change_type {
                                "delete" | "rename" => "breaking",
                                "modify" => "warning",
                                _ => "info",
                            };
                            if let Ok(ref_node) = g.get_node(source_id) {
                                let name = node_props::name(ref_node).to_string();
                                let path = node_props::path(ref_node).to_string();
                                let line_start = node_props::line_start(ref_node);
                                let line_end = node_props::line_end(ref_node);
                                let col_start =
                                    node_props::col_start_from_props(&ref_node.properties);
                                let col_end = node_props::col_end_from_props(&ref_node.properties);
                                let is_test = crate::domain::unused_code::is_test_node(ref_node);
                                let edge_type_str = format!("{:?}", edge.edge_type);
                                affected_files.insert(path.clone());
                                direct_impacts.push((
                                    source_id,
                                    ImpactedSymbol {
                                        node_id: source_id.to_string(),
                                        name,
                                        depth: 1,
                                        impact_type: impact_type.to_string(),
                                        path,
                                        line_start,
                                        line_end,
                                        col_start,
                                        col_end,
                                        severity: severity.to_string(),
                                        is_test,
                                        edge_type_str,
                                    },
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    // Compute indirect impacts via BFS from each direct impact node
    let mut indirect_impacted: Vec<IndirectImpactItem> = Vec::new();
    let mut indirect_visited: HashSet<NodeId> = HashSet::new();
    indirect_visited.insert(start_node);
    for &(id, _) in &direct_impacts {
        indirect_visited.insert(id);
    }

    {
        let g = graph.read().await;
        for &(direct_id, ref impact) in &direct_impacts {
            if let Ok(indirect_ids) = g.bfs(direct_id, Direction::Incoming, Some(2)) {
                for indirect_id in indirect_ids {
                    if indirect_visited.contains(&indirect_id) {
                        continue;
                    }
                    indirect_visited.insert(indirect_id);
                    if let Ok(ref_node) = g.get_node(indirect_id) {
                        let ref_path = node_props::path(ref_node).to_string();
                        if !affected_files.contains(&ref_path) {
                            indirect_impacted.push(IndirectImpactItem {
                                node_id: indirect_id.to_string(),
                                path: ref_path.clone(),
                                via_path: vec![impact.path.clone(), ref_path],
                                severity: "warning".to_string(),
                            });
                        }
                    }
                }
            }
        }
    }

    let impacted: Vec<ImpactedSymbol> = direct_impacts.into_iter().map(|(_, sym)| sym).collect();

    let direct_impacted = impacted.len();
    let breaking_changes = impacted.iter().filter(|i| i.severity == "breaking").count();
    let warnings =
        impacted.iter().filter(|i| i.severity == "warning").count() + indirect_impacted.len();

    // Use all_callers (depth 3) for risk_level to account for transitive call exposure
    // Cross-project consumers elevate risk (external breakage is harder to coordinate)
    let caller_count = all_callers.len();
    let risk_level = match (change_type, caller_count) {
        ("delete", n) if n > 10 => "critical",
        ("delete", n) if n > 0 => "high",
        ("rename", n) if n > 10 => "high",
        ("rename", n) if n > 0 => "medium",
        ("modify", n) if n > 20 => "medium",
        ("modify", _) => "low",
        _ => "low",
    };

    let (used_fallback_field, fallback_message) = if used_fallback {
        (
            Some(true),
            Some(format!(
                "No symbol at line {}. Using nearest symbol '{}' instead.",
                requested_line.unwrap_or(0),
                symbol_name
            )),
        )
    } else {
        (None, None)
    };

    // Cross-project impact: search other indexed projects for consumers
    let source_file = {
        let g = graph.read().await;
        g.get_node(start_node)
            .ok()
            .and_then(|n| n.properties.get_string("path").map(|s| s.to_string()))
    };
    let cross_project_impacts = find_cross_project_consumers(
        &symbol_name,
        source_file.as_deref(),
        change_type,
        current_project_slug,
    );

    // Elevate risk when cross-project consumers exist — external breakage is
    // harder to coordinate than in-project changes
    let risk_level = if !cross_project_impacts.is_empty() {
        match risk_level {
            "low" => "medium",
            "medium" => "high",
            _ => risk_level,
        }
    } else {
        risk_level
    };

    let total_impacted = direct_impacted + indirect_impacted.len() + cross_project_impacts.len();

    ImpactResult {
        symbol_id: start_node.to_string(),
        symbol_name,
        change_type: change_type.to_string(),
        impacted,
        indirect_impacted,
        cross_project_impacts,
        total_impacted,
        direct_impacted,
        risk_level: risk_level.to_string(),
        files_affected: affected_files.len(),
        breaking_changes,
        warnings,
        used_fallback: used_fallback_field,
        fallback_message,
    }
}

fn has_windows_drive(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'/')
}

fn is_drive_only(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn normalize_path_str(path: &str) -> String {
    let mut s = path.trim().replace('\\', "/");
    // Strip Windows extended-length verbatim prefixes so `\\?\C:\foo` and `C:\foo` match.
    if let Some(rest) = s.strip_prefix("//?/UNC/") {
        s = format!("//{rest}");
    } else if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_string();
    }
    let is_unc = s.starts_with("//");
    let rest = if is_unc {
        s.trim_start_matches('/')
    } else {
        s.as_str()
    };
    let mut collapsed = String::with_capacity(s.len());
    if is_unc {
        collapsed.push_str("//");
    }
    let mut prev_slash = false;
    for ch in rest.chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push('/');
                prev_slash = true;
            }
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }
    while collapsed.ends_with('/') {
        if collapsed == "/" {
            break;
        }
        let bytes = collapsed.as_bytes();
        if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            break;
        }
        collapsed.pop();
    }
    if has_windows_drive(&collapsed) {
        collapsed.make_ascii_lowercase();
    }
    collapsed
}

fn collapse_dot_segments(norm: &str) -> String {
    let (prefix, rest) = if let Some(after_unc) = norm.strip_prefix("//") {
        let mut parts = after_unc.splitn(3, '/');
        match (parts.next(), parts.next()) {
            (Some(server), Some(share)) if !server.is_empty() && !share.is_empty() => {
                (format!("//{server}/{share}"), parts.next().unwrap_or(""))
            }
            _ => ("//".to_string(), after_unc),
        }
    } else if has_windows_drive(norm) {
        (norm[..2].to_string(), &norm[2..])
    } else {
        (String::new(), norm)
    };

    let rooted = !prefix.is_empty() || norm.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for seg in rest.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                if rooted {
                    stack.pop();
                } else if stack.last().is_some_and(|s| *s != "..") {
                    stack.pop();
                } else {
                    stack.push("..");
                }
            }
            other => stack.push(other),
        }
    }

    if prefix.is_empty() {
        if rooted {
            format!("/{}", stack.join("/"))
        } else {
            stack.join("/")
        }
    } else if stack.is_empty() {
        format!("{prefix}/")
    } else {
        format!("{prefix}/{}", stack.join("/"))
    }
}

fn canonical_path_key(path: &Path) -> String {
    let norm = normalize_path_str(&path.to_string_lossy());
    normalize_path_str(&collapse_dot_segments(&norm))
}

fn strip_path_prefix<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.is_empty() {
        return None;
    }
    if prefix.ends_with('/') {
        path.strip_prefix(prefix)
    } else {
        path.strip_prefix(prefix)?.strip_prefix('/')
    }
}

fn has_worktree_segment(rel: &str) -> bool {
    rel.split('/').any(|seg| seg == "worktrees" || seg == ".pane")
}

/// If `norm_path` sits inside `<repo>/worktrees/...`, `<repo>/.claude/worktrees/...`,
/// or `<repo>/.pane/...`, return `<repo>`. Returns `None` for top-level folders such
/// as `/worktrees/proj` or `c:/worktrees/proj` so unrelated projects under a shared
/// container directory are not collapsed together.
fn worktree_repo_root(norm_path: &str) -> Option<&str> {
    let mut offset = 0usize;
    for segment in norm_path.split('/') {
        let seg_start = offset;
        offset += segment.len() + 1;
        if segment == "worktrees" || segment == ".pane" {
            let prefix = norm_path[..seg_start].trim_end_matches('/');
            let base = prefix.strip_suffix("/.claude").unwrap_or(prefix);
            if !base.is_empty() && !is_drive_only(base) {
                return Some(base);
            }
            return None;
        }
    }
    None
}

fn relative_or_normalized_path(node_path: &str, workspace_norm: Option<&str>) -> String {
    let norm_path = normalize_path_str(node_path);
    if let Some(ws) = workspace_norm {
        if let Some(rel) = strip_path_prefix(&norm_path, ws) {
            return rel.to_string();
        }
    }
    norm_path
}

pub(crate) fn extract_workspace_from_registry_value(value: &[u8]) -> Option<String> {
    serde_json::from_slice::<serde_json::Value>(value)
        .ok()
        .and_then(|v| {
            v.get("workspace")
                .and_then(|w| w.as_str())
                .map(str::to_string)
        })
}

pub(crate) fn extract_git_common_dir_from_registry_value(value: &[u8]) -> Option<String> {
    serde_json::from_slice::<serde_json::Value>(value)
        .ok()
        .and_then(|v| {
            v.get("git_common_dir")
                .and_then(|g| g.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
}

/// True when `workspace` is a linked git worktree (`.git` is a file pointing
/// to `gitdir:`), regardless of the folder name or nesting location.
pub(crate) fn is_linked_git_worktree(workspace: &Path) -> bool {
    workspace.join(".git").is_file()
}

/// Resolve the git common directory for `workspace` by reading `.git`
/// (`gitdir:` + `commondir`) directly without spawning a `git` subprocess.
/// Handles both normal repositories (`.git/` directory) and linked worktrees
/// (`.git` file pointing to `<main>/.git/worktrees/<name>`).
pub(crate) fn resolve_git_common_dir(workspace: &Path) -> Option<PathBuf> {
    let dot_git = workspace.join(".git");
    let resolved = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        let content = std::fs::read_to_string(&dot_git).ok()?;
        let raw_gitdir = content
            .lines()
            .find_map(|line| line.trim().strip_prefix("gitdir:"))?
            .trim();
        if raw_gitdir.is_empty() {
            return None;
        }
        let gitdir_path = Path::new(raw_gitdir);
        let gitdir = if gitdir_path.is_absolute() {
            gitdir_path.to_path_buf()
        } else {
            workspace.join(gitdir_path)
        };
        let commondir_file = gitdir.join("commondir");
        if commondir_file.is_file() {
            let raw_common = std::fs::read_to_string(&commondir_file).ok()?;
            let trimmed = raw_common.trim();
            if trimmed.is_empty() {
                gitdir
            } else {
                let common_path = Path::new(trimmed);
                if common_path.is_absolute() {
                    common_path.to_path_buf()
                } else {
                    gitdir.join(common_path)
                }
            }
        } else {
            gitdir
        }
    } else {
        return None;
    };

    Some(resolved.canonicalize().unwrap_or(resolved))
}

fn find_git_common_dir_for_file(file_path: &Path) -> Option<PathBuf> {
    let mut current = file_path.parent()?;
    loop {
        if let Some(common_dir) = resolve_git_common_dir(current) {
            return Some(common_dir);
        }
        current = current.parent()?;
    }
}

fn should_skip_candidate_project(
    current_workspace_norm: Option<&str>,
    current_git_common_dir: Option<&str>,
    source_file_norm: Option<&str>,
    candidate_workspace_norm: Option<&str>,
    candidate_git_common_dir: Option<&str>,
) -> bool {
    if let (Some(curr_git), Some(cand_git)) = (current_git_common_dir, candidate_git_common_dir) {
        if curr_git == cand_git {
            return true;
        }
    }

    let Some(cand_ws) = candidate_workspace_norm else {
        return false;
    };

    if let Some(curr_ws) = current_workspace_norm {
        if curr_ws == cand_ws {
            return true;
        }
        if let Some(rel) = strip_path_prefix(cand_ws, curr_ws) {
            if has_worktree_segment(rel) {
                return true;
            }
        }
        if let Some(rel) = strip_path_prefix(curr_ws, cand_ws) {
            if has_worktree_segment(rel) {
                return true;
            }
        }
    } else if let Some(src) = source_file_norm {
        if let Some(base) = worktree_repo_root(cand_ws) {
            if let Some(src_rel) = strip_path_prefix(src, base) {
                if !has_worktree_segment(src_rel) {
                    return true;
                }
            }
        }
    }

    false
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CrossProjectDedupKey {
    project_key: String,
    symbol_name: String,
    path: String,
    line_start: u32,
    impact_type: String,
}

fn deduplicate_cross_project_impacts(
    entries: Vec<(String, String, CrossProjectImpact)>,
) -> Vec<CrossProjectImpact> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (project_key, dedup_path, impact) in entries {
        let key = CrossProjectDedupKey {
            project_key,
            symbol_name: impact.symbol_name.clone(),
            path: dedup_path,
            line_start: impact.line_start,
            impact_type: impact.impact_type.clone(),
        };
        if seen.insert(key) {
            out.push(impact);
        }
    }
    out
}

/// Search other indexed projects for functions that call, reference, or include
/// the given symbol.
///
/// Three search strategies per project:
/// 1. **Unresolved calls** — functions with `unresolved_calls` containing symbol name
/// 2. **Resolved calls** — `Calls` edges where target node name matches
/// 3. **Include/import tracking** — files that import the source file (for header changes)
fn find_cross_project_consumers(
    symbol_name: &str,
    source_file: Option<&str>,
    change_type: &str,
    current_project_slug: Option<&str>,
) -> Vec<CrossProjectImpact> {
    if symbol_name.is_empty() {
        return Vec::new();
    }

    // Short-circuit: when the current workspace is ephemeral (test
    // harness tempdir), cross-project answers from leftover slugs in
    // the shared graph.db are noise — the harness only cares about
    // results from the isolated tempdir under test.
    if current_project_slug
        .map(crate::memory::is_ephemeral_slug)
        .unwrap_or(false)
    {
        return Vec::new();
    }

    tracing::debug!(
        "[cross-project] Searching for '{}' (source: {:?}, change: {}, current: {:?})",
        symbol_name,
        source_file,
        change_type,
        current_project_slug
    );

    let db_path = match crate::memory::shared_graph_db_path() {
        Ok(p) if p.exists() => p,
        _ => {
            tracing::info!("[cross-project] No shared graph.db found");
            return Vec::new();
        }
    };

    // Open RocksDB once for the registry scan and every per-project load, so
    // a busy DB costs this query at most one lock wait. The handle drops, and
    // the lock is released, when this function returns.
    let rocks = match crate::memory::open_shared_graph_db(&db_path) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("[cross-project] Failed to open graph.db: {}", e);
            return Vec::new();
        }
    };
    let entries = match StorageBackend::scan_prefix(&rocks, b"_registry:") {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!("[cross-project] Failed to scan registry: {}", e);
            return Vec::new();
        }
    };

    tracing::debug!(
        "[cross-project] Found {} registered projects",
        entries.len()
    );

    let severity = match change_type {
        "delete" | "rename" => "breaking",
        "modify" => "warning",
        _ => "info",
    };

    // Extract the base file name from source path for include matching
    // e.g., "/path/to/ice_common.h" → "ice_common.h"
    let source_basename = source_file.and_then(|p| {
        Path::new(p)
            .file_name()
            .map(|f| f.to_string_lossy().to_string())
    });

    let current_slug = current_project_slug.unwrap_or("");
    let current_registry_value = if !current_slug.is_empty() {
        entries.iter().find_map(|(key, value)| {
            let key_str = String::from_utf8_lossy(key);
            if key_str.strip_prefix("_registry:") == Some(current_slug) {
                Some(value.as_slice())
            } else {
                None
            }
        })
    } else {
        None
    };
    let current_workspace_raw =
        current_registry_value.and_then(extract_workspace_from_registry_value);
    let current_workspace_norm = current_workspace_raw
        .as_deref()
        .map(normalize_path_str)
        .filter(|s| !s.is_empty());
    let current_git_common_dir = current_registry_value
        .and_then(extract_git_common_dir_from_registry_value)
        .map(PathBuf::from)
        .or_else(|| {
            current_workspace_raw
                .as_deref()
                .and_then(|ws| resolve_git_common_dir(Path::new(ws)))
        })
        .or_else(|| {
            if current_workspace_norm.is_none() {
                source_file.and_then(|sf| find_git_common_dir_for_file(Path::new(sf)))
            } else {
                None
            }
        })
        .as_deref()
        .map(canonical_path_key);
    let source_file_norm = source_file
        .map(normalize_path_str)
        .filter(|s| !s.is_empty());

    let mut raw_results = Vec::new();

    for (key, value) in entries {
        let slug = String::from_utf8_lossy(&key)
            .strip_prefix("_registry:")
            .unwrap_or("")
            .to_string();

        if slug == current_slug || slug.is_empty() || crate::memory::is_ephemeral_slug(&slug) {
            continue;
        }

        let candidate_workspace_raw = extract_workspace_from_registry_value(&value);
        let candidate_workspace_norm = candidate_workspace_raw
            .as_deref()
            .map(normalize_path_str)
            .filter(|s| !s.is_empty());
        let candidate_git_common_dir = extract_git_common_dir_from_registry_value(&value)
            .map(PathBuf::from)
            .or_else(|| {
                candidate_workspace_raw
                    .as_deref()
                    .and_then(|ws| resolve_git_common_dir(Path::new(ws)))
            })
            .as_deref()
            .map(canonical_path_key);

        if should_skip_candidate_project(
            current_workspace_norm.as_deref(),
            current_git_common_dir.as_deref(),
            source_file_norm.as_deref(),
            candidate_workspace_norm.as_deref(),
            candidate_git_common_dir.as_deref(),
        ) {
            tracing::debug!(
                "[cross-project] Skipping self/worktree project '{}' ({:?})",
                slug,
                candidate_workspace_raw
            );
            continue;
        }

        let project_name = candidate_workspace_raw
            .as_deref()
            .and_then(|p| {
                Path::new(p)
                    .file_name()
                    .map(|f| f.to_string_lossy().to_string())
            })
            .unwrap_or_else(|| slug.clone());
        let project_key = candidate_git_common_dir
            .or_else(|| candidate_workspace_norm.clone())
            .unwrap_or_else(|| project_name.clone());

        let namespaced = NamespacedBackend::new(Box::new(rocks.clone()), &slug);
        let mut other_graph = match CodeGraph::with_backend(Box::new(namespaced)) {
            Ok(g) => g,
            Err(_) => continue,
        };
        let _ = other_graph.detach_storage();

        let mut seen = HashSet::new();

        // Strategy 1: Unresolved calls containing the symbol name
        for (node_id, node) in other_graph.iter_nodes() {
            if let Some(calls) = node.properties.get_string_list_compat("unresolved_calls") {
                if calls.iter().any(|c| c == symbol_name) && seen.insert(node_id) {
                    let path = node_props::path(node).to_string();
                    let dedup_path =
                        relative_or_normalized_path(&path, candidate_workspace_norm.as_deref());
                    raw_results.push((
                        project_key.clone(),
                        dedup_path,
                        CrossProjectImpact {
                            project: project_name.clone(),
                            symbol_name: node_props::name(node).to_string(),
                            path,
                            line_start: node_props::line_start(node),
                            impact_type: "caller".to_string(),
                            signature: node
                                .properties
                                .get_string("signature")
                                .map(|s| s.to_string()),
                            severity: severity.to_string(),
                        },
                    ));
                }
            }

            // Strategy 2: Unresolved type references containing the symbol name
            if let Some(refs) = node
                .properties
                .get_string_list_compat("unresolved_type_refs")
            {
                if refs.iter().any(|r| r == symbol_name) && seen.insert(node_id) {
                    let path = node_props::path(node).to_string();
                    let dedup_path =
                        relative_or_normalized_path(&path, candidate_workspace_norm.as_deref());
                    raw_results.push((
                        project_key.clone(),
                        dedup_path,
                        CrossProjectImpact {
                            project: project_name.clone(),
                            symbol_name: node_props::name(node).to_string(),
                            path,
                            line_start: node_props::line_start(node),
                            impact_type: "type_reference".to_string(),
                            signature: node
                                .properties
                                .get_string("signature")
                                .map(|s| s.to_string()),
                            severity: severity.to_string(),
                        },
                    ));
                }
            }
        }

        // Strategy 3: Include/import tracking — find files that #include the source file
        // Follows Imports edges from CodeFile nodes to import nodes whose name matches
        // the source file basename (e.g., ice_common.h)
        if let Some(ref basename) = source_basename {
            for (file_id, file_node) in other_graph.iter_nodes() {
                if file_node.node_type != codegraph::NodeType::CodeFile {
                    continue;
                }
                // Check outgoing Imports edges from this file
                if let Ok(neighbors) = other_graph.get_neighbors(file_id, Direction::Outgoing) {
                    for target_id in neighbors {
                        if let Ok(edges) = other_graph.get_edges_between(file_id, target_id) {
                            for edge_id in edges {
                                if let Ok(edge) = other_graph.get_edge(edge_id) {
                                    if edge.edge_type == EdgeType::Imports {
                                        if let Ok(import_node) = other_graph.get_node(target_id) {
                                            let import_name = node_props::name(import_node);
                                            if import_name.contains(basename.as_str())
                                                && seen.insert(file_id)
                                            {
                                                let path = node_props::path(file_node).to_string();
                                                let dedup_path = relative_or_normalized_path(
                                                    &path,
                                                    candidate_workspace_norm.as_deref(),
                                                );
                                                raw_results.push((
                                                    project_key.clone(),
                                                    dedup_path,
                                                    CrossProjectImpact {
                                                        project: project_name.clone(),
                                                        symbol_name: node_props::name(file_node)
                                                            .to_string(),
                                                        path,
                                                        line_start: 0,
                                                        impact_type: "includer".to_string(),
                                                        signature: None,
                                                        severity: severity.to_string(),
                                                    },
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let results = deduplicate_cross_project_impacts(raw_results);

    if !results.is_empty() {
        tracing::info!(
            "Found {} cross-project consumers of '{}' across {} strategies",
            results.len(),
            symbol_name,
            if source_basename.is_some() { 3 } else { 2 },
        );
    }

    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_path_str_handles_windows_posix_and_verbatim_prefixes() {
        assert_eq!(
            normalize_path_str(r"C:\go\dieza-unet\"),
            "c:/go/dieza-unet"
        );
        assert_eq!(
            normalize_path_str("c:/go//dieza-unet"),
            "c:/go/dieza-unet"
        );
        assert_eq!(
            normalize_path_str(r"\\?\C:\go\dieza-unet"),
            "c:/go/dieza-unet"
        );
        assert_eq!(
            normalize_path_str(r"\\server\share\repo\"),
            "//server/share/repo"
        );
        assert_eq!(normalize_path_str("/home/User/Repo/"), "/home/User/Repo");
        assert_eq!(normalize_path_str("/"), "/");
        assert_eq!(normalize_path_str(r"C:\"), "c:/");
        assert_eq!(
            collapse_dot_segments("c:/repo/.git/worktrees/feat/../.."),
            "c:/repo/.git"
        );
    }

    #[test]
    fn resolve_git_common_dir_handles_main_repo_and_linked_worktrees() {
        let tmp = tempfile::tempdir().unwrap();
        let main_repo = tmp.path().join("repo");
        let main_git = main_repo.join(".git");
        let wt_gitdir = main_git.join("worktrees").join("feat");
        std::fs::create_dir_all(&wt_gitdir).unwrap();
        std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();

        // Nested worktree with absolute gitdir.
        let nested_wt = main_repo.join("worktrees").join("feat");
        std::fs::create_dir_all(&nested_wt).unwrap();
        std::fs::write(
            nested_wt.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();

        // External worktree (e.g. Pane) with relative gitdir.
        let ext_wt = tmp.path().join("pane-wt");
        std::fs::create_dir_all(&ext_wt).unwrap();
        std::fs::write(
            ext_wt.join(".git"),
            "gitdir: ../repo/.git/worktrees/feat\n",
        )
        .unwrap();

        // Submodule-like `.git` file without `commondir` stays distinct.
        let sub_gitdir = main_git.join("modules").join("sub");
        std::fs::create_dir_all(&sub_gitdir).unwrap();
        let sub_repo = main_repo.join("sub");
        std::fs::create_dir_all(&sub_repo).unwrap();
        std::fs::write(
            sub_repo.join(".git"),
            format!("gitdir: {}\n", sub_gitdir.display()),
        )
        .unwrap();

        // Non-git and empty gitdir cases return None.
        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let empty_git = tmp.path().join("empty_git");
        std::fs::create_dir_all(&empty_git).unwrap();
        std::fs::write(empty_git.join(".git"), "gitdir:   \n").unwrap();

        let main_key = canonical_path_key(&resolve_git_common_dir(&main_repo).unwrap());
        let nested_key = canonical_path_key(&resolve_git_common_dir(&nested_wt).unwrap());
        let ext_key = canonical_path_key(&resolve_git_common_dir(&ext_wt).unwrap());
        let sub_key = canonical_path_key(&resolve_git_common_dir(&sub_repo).unwrap());

        assert_eq!(main_key, nested_key);
        assert_eq!(main_key, ext_key);
        assert_ne!(main_key, sub_key);
        assert!(resolve_git_common_dir(&plain).is_none());
        assert!(resolve_git_common_dir(&empty_git).is_none());
    }

    #[test]
    fn should_skip_candidate_project_filters_self_worktrees_and_commondir() {
        // Identical workspace path (different slash/case spelling).
        assert!(should_skip_candidate_project(
            Some("c:/go/dieza-unet"),
            None,
            None,
            Some("c:/go/dieza-unet"),
            None,
        ));
        // Nested worktree layouts under current repo.
        for nested in [
            "c:/go/dieza-unet/worktrees/feat",
            "c:/go/dieza-unet/.claude/worktrees/wt-1",
            "c:/go/dieza-unet/.pane/wt-2",
        ] {
            assert!(
                should_skip_candidate_project(
                    Some("c:/go/dieza-unet"),
                    None,
                    None,
                    Some(nested),
                    None,
                ),
                "expected {nested} to be skipped"
            );
            // Reverse direction: running inside a worktree skips parent repo.
            assert!(
                should_skip_candidate_project(
                    Some(nested),
                    None,
                    None,
                    Some("c:/go/dieza-unet"),
                    None,
                ),
                "expected parent repo to be skipped from {nested}"
            );
        }
        // External Pane worktree caught by matching git_common_dir.
        assert!(should_skip_candidate_project(
            Some("c:/go/dieza-unet"),
            Some("c:/go/dieza-unet/.git"),
            None,
            Some("c:/pane/dieza-unet-ext"),
            Some("c:/go/dieza-unet/.git"),
        ));
        // Missing current_workspace still catches worktree of source_file's repo.
        assert!(should_skip_candidate_project(
            None,
            None,
            Some("c:/go/dieza-unet/src/model.py"),
            Some("c:/go/dieza-unet/worktrees/feat"),
            None,
        ));
        // Separate repos with shared prefix or shared parent named `worktrees` are kept.
        assert!(!should_skip_candidate_project(
            Some("c:/go/dieza-unet"),
            Some("c:/go/dieza-unet/.git"),
            None,
            Some("c:/go/dieza-unet-cli"),
            Some("c:/go/dieza-unet-cli/.git"),
        ));
        assert!(!should_skip_candidate_project(
            Some("c:/worktrees/proj-a"),
            None,
            None,
            Some("c:/worktrees/proj-b"),
            None,
        ));
        assert!(!should_skip_candidate_project(
            None,
            None,
            Some("c:/dev/worktrees/proj-a/src/main.rs"),
            Some("c:/dev/worktrees/proj-b"),
            None,
        ));
    }

    #[test]
    fn deduplicate_cross_project_impacts_dedups_by_canonical_key() {
        let make = |project: &str, symbol: &str, path: &str, line: u32, kind: &str| {
            CrossProjectImpact {
                project: project.to_string(),
                symbol_name: symbol.to_string(),
                path: path.to_string(),
                line_start: line,
                impact_type: kind.to_string(),
                signature: None,
                severity: "warning".to_string(),
            }
        };

        let entries = vec![
            (
                "c:/repos/app/.git".to_string(),
                relative_or_normalized_path(r"C:\repos\app\src\a.rs", Some("c:/repos/app")),
                make("app", "run", r"C:\repos\app\src\a.rs", 10, "caller"),
            ),
            // Duplicate via worktree pointing to the same git_common_dir + relative path.
            (
                "c:/repos/app/.git".to_string(),
                relative_or_normalized_path(
                    r"C:\pane\app-wt\src\a.rs",
                    Some("c:/pane/app-wt"),
                ),
                make("app-wt", "run", r"C:\pane\app-wt\src\a.rs", 10, "caller"),
            ),
            // Same symbol/path/line, different impact_type -> kept.
            (
                "c:/repos/app/.git".to_string(),
                "src/a.rs".to_string(),
                make("app", "run", r"C:\repos\app\src\a.rs", 10, "type_reference"),
            ),
            // Same symbol/path/type, different line -> kept.
            (
                "c:/repos/app/.git".to_string(),
                "src/a.rs".to_string(),
                make("app", "run", r"C:\repos\app\src\a.rs", 25, "caller"),
            ),
            // Different project_key -> kept.
            (
                "c:/repos/other/.git".to_string(),
                "src/a.rs".to_string(),
                make("other", "run", r"C:\repos\other\src\a.rs", 10, "caller"),
            ),
        ];

        let deduped = deduplicate_cross_project_impacts(entries);
        assert_eq!(deduped.len(), 4);
        assert_eq!(deduped[0].project, "app");
        assert_eq!(deduped[1].impact_type, "type_reference");
        assert_eq!(deduped[2].line_start, 25);
        assert_eq!(deduped[3].project, "other");
    }
}
