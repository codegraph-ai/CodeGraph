// Copyright 2025-2026 Andrey Vasilevsky <anvanster@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Source code access — unified get_symbol_source.

use codegraph::{CodeGraph, NodeId};

use crate::domain::node_props;

/// Read source code for a graph node from disk.
///
/// Reads the file path and line range from node properties, then extracts
/// the corresponding lines from the file. Checks for an inline `source`
/// property first before attempting disk I/O.
pub(crate) fn get_symbol_source(graph: &CodeGraph, node_id: NodeId) -> Option<String> {
    let node = graph.get_node(node_id).ok()?;

    // Check for inline source first
    if let Some(source) = node.properties.get_string("source") {
        return Some(source.to_string());
    }

    let path = node.properties.get_string("path")?;
    let start_line = node_props::line_start_opt(node)? as usize;
    let end_line = node_props::line_end_opt(node)? as usize;

    let content = std::fs::read_to_string(path).ok()?;
    let lines: Vec<&str> = content.lines().collect();
    if start_line > 0 && start_line <= end_line && end_line <= lines.len() {
        Some(lines[start_line - 1..end_line].join("\n"))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codegraph::{NodeType, PropertyMap};

    #[test]
    fn get_symbol_source_guards_inverted_and_out_of_bounds_ranges() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file_path = dir.path().join("sample.rs");
        std::fs::write(&file_path, "line1\nline2\nline3\n").expect("write sample");
        let path_str = file_path.to_string_lossy().to_string();

        let mut graph = CodeGraph::in_memory().expect("in-memory graph");
        let valid = graph
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "valid")
                    .with("path", path_str.clone())
                    .with("line_start", 2i64)
                    .with("line_end", 3i64),
            )
            .expect("add valid");
        let inverted = graph
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "inverted")
                    .with("path", path_str.clone())
                    .with("line_start", 3i64)
                    .with("line_end", 1i64),
            )
            .expect("add inverted");
        let zero_start = graph
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "zero_start")
                    .with("path", path_str.clone())
                    .with("line_start", 0i64)
                    .with("line_end", 2i64),
            )
            .expect("add zero_start");
        let past_end = graph
            .add_node(
                NodeType::Function,
                PropertyMap::new()
                    .with("name", "past_end")
                    .with("path", path_str)
                    .with("line_start", 1i64)
                    .with("line_end", 4i64),
            )
            .expect("add past_end");

        assert_eq!(
            get_symbol_source(&graph, valid).as_deref(),
            Some("line2\nline3")
        );
        assert_eq!(get_symbol_source(&graph, inverted), None);
        assert_eq!(get_symbol_source(&graph, zero_start), None);
        assert_eq!(get_symbol_source(&graph, past_end), None);
    }
}
