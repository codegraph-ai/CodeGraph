// Copyright 2025-2026 Andrey Vasilevsky <anvanster@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Shared indexer — used by both MCP and LSP backends.
//!
//! Provides hash-based incremental indexing, configurable directory exclusions,
//! and cross-file import resolution. Persists file hashes via [`IndexState`] so
//! unchanged files are skipped across server restarts.

use crate::index_state::IndexState;
use crate::parser_registry::ParserRegistry;
use crate::watcher::GraphUpdater;
use codegraph::CodeGraph;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};

/// Whether one directory entry is excluded from the graph.
///
/// This is the single statement of the rule. The indexer applies it to every
/// entry as it walks, and [`WorkspaceFilter`] applies it to every component of
/// a path the file watcher reports. The watcher used to carry its own shorter
/// list instead, so `--exclude`, `.codegraphignore` and most of the default
/// exclusions kept generated files out of the initial index and then let every
/// later write to them straight back in (issue #23).
#[cfg(test)]
pub(crate) fn is_excluded_entry(
    config: &IndexConfig,
    exclude_set: &globset::GlobSet,
    path: &Path,
    is_dir: bool,
) -> bool {
    is_excluded_entry_in_root(config, exclude_set, None, path, is_dir)
}

/// Like [`is_excluded_entry`], but when `root` is provided, also matches
/// `exclude_set` against the workspace-relative forward-slash path so
/// root-anchored `.codegraphignore` patterns such as `models/**` or `data/**`
/// exclude `<root>/models/...` and `<root>/data/...` without excluding nested
/// source directories like `<root>/src/pkg/models/...`.
pub(crate) fn is_excluded_entry_in_root(
    config: &IndexConfig,
    exclude_set: &globset::GlobSet,
    root: Option<&Path>,
    path: &Path,
    is_dir: bool,
) -> bool {
    let Some(name) = path.file_name() else {
        return true;
    };
    let name = name.to_string_lossy();
    if name.starts_with('.') {
        return true;
    }
    if let Some(root) = root {
        if let Ok(rel) = path.strip_prefix(root) {
            let rel_str = rel.to_string_lossy();
            let rel_norm = if rel_str.contains('\\') {
                std::borrow::Cow::Owned(rel_str.replace('\\', "/"))
            } else {
                rel_str
            };
            if !rel_norm.is_empty() {
                if exclude_set.is_match(rel_norm.as_ref()) {
                    return true;
                }
                if is_dir && exclude_set.is_match(format!("{}/", rel_norm.as_ref())) {
                    return true;
                }
            }
        }
    }
    let path_str = path.to_string_lossy();
    let normalized = if path_str.contains('\\') {
        std::borrow::Cow::Owned(path_str.replace('\\', "/"))
    } else {
        path_str
    };
    if exclude_set.is_match(normalized.as_ref()) {
        return true;
    }
    if is_dir && exclude_set.is_match(format!("{}/", normalized.as_ref())) {
        return true;
    }
    is_dir
        && (config.exclude_dirs.iter().any(|d| d == name.as_ref())
            || exclude_set.is_match(name.as_ref()))
}

fn has_windows_drive_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/'
}

fn push_unique(out: &mut Vec<String>, pattern: String) {
    if !pattern.is_empty() && !out.contains(&pattern) {
        out.push(pattern);
    }
}

/// Normalize a single exclude pattern (e.g. from `.codegraphignore`) into one
/// or more `globset`-compatible variants without mutating the raw entry in
/// [`IndexConfig::exclude_patterns`].
pub(crate) fn normalize_exclude_pattern(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut normalized = trimmed.replace('\\', "/");
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest.to_string();
    }

    let is_dir_pattern = normalized.ends_with('/');
    let p = normalized.trim_end_matches('/');
    if p.is_empty() {
        return Vec::new();
    }

    let mut variants = Vec::new();
    if is_dir_pattern {
        if let Some(base) = p.strip_prefix('/') {
            // Leading `/` anchors the directory rule to the workspace root.
            if base.is_empty() {
                return Vec::new();
            }
            push_unique(&mut variants, base.to_string());
            push_unique(&mut variants, format!("{base}/**"));
        } else if p.starts_with("**/") || has_windows_drive_prefix(p) {
            push_unique(&mut variants, p.to_string());
            push_unique(&mut variants, format!("{p}/**"));
        } else if p.contains('/') {
            // Relative pattern containing `/` is anchored to the workspace root (gitignore semantics).
            push_unique(&mut variants, p.to_string());
            push_unique(&mut variants, format!("{p}/**"));
        } else {
            // Bare directory rule (e.g. `worktrees/`, `proof-*-*/`) matches at any depth.
            push_unique(&mut variants, p.to_string());
            push_unique(&mut variants, format!("**/{p}"));
            push_unique(&mut variants, format!("**/{p}/**"));
        }
    } else if let Some(base) = p.strip_prefix('/') {
        // Leading `/` anchors to the workspace root.
        if !base.is_empty() {
            push_unique(&mut variants, base.to_string());
        }
    } else if p.starts_with("**/") || has_windows_drive_prefix(p) {
        push_unique(&mut variants, p.to_string());
    } else if p.contains('/') {
        // Relative pattern containing `/` (e.g. `data/**`, `models/**`, `src/generated/**`)
        // is anchored to the workspace root per gitignore semantics.
        push_unique(&mut variants, p.to_string());
    } else {
        push_unique(&mut variants, p.to_string());
        push_unique(&mut variants, format!("**/{p}"));
        if !p.contains(['*', '?', '[', ']', '{', '}', '.']) {
            push_unique(&mut variants, format!("**/{p}/**"));
        }
    }

    variants
}

/// Decides whether the file watcher may admit a path, by the same rule the
/// indexer used to build the graph.
///
/// The indexer only reaches a file after every directory above it has passed,
/// because it recurses. A watcher event arrives as one bare path with no such
/// history, so the rule is applied to each ancestor in turn - otherwise a file
/// under an excluded directory would be judged only by its own name.
///
/// Built per workspace root because `.codegraphignore` is read per root, as
/// the indexer does. It is read once, when the watcher starts: editing
/// `.codegraphignore` takes effect on the next start, like `--exclude`.
pub struct WorkspaceFilter {
    /// `(root as given, root canonicalised, config, exclude globs)`.
    roots: Vec<(PathBuf, PathBuf, IndexConfig, globset::GlobSet)>,
}

impl WorkspaceFilter {
    pub fn new(roots: &[PathBuf], base: &IndexConfig) -> Self {
        let roots = roots
            .iter()
            .map(|root| {
                let mut config = base.clone();
                config.extend_from_codegraphignore(root);
                let exclude_set = config.build_exclude_set();
                let canonical = root.canonicalize().unwrap_or_else(|_| root.clone());
                (root.clone(), canonical, config, exclude_set)
            })
            .collect();
        Self { roots }
    }

    /// Whether `path`, a file, belongs in the graph.
    ///
    /// Deleted files cannot be stat'd, so the size limit is only applied to a
    /// file that still exists; every other check depends on the path alone.
    /// That keeps a delete for a file the index never held from being admitted
    /// on a technicality, and a delete for one it did hold from being refused.
    pub fn admits(&self, path: &Path) -> bool {
        let Some((root, relative, config, exclude_set)) = self.locate(path) else {
            return false;
        };

        let components: Vec<_> = relative.components().collect();
        // Directories above the file, matching the walk's depth accounting.
        if components.len().saturating_sub(1) > config.max_depth as usize {
            return false;
        }

        let mut current = root.clone();
        for (index, component) in components.iter().enumerate() {
            current.push(component);
            let is_dir = index + 1 < components.len();
            if is_excluded_entry_in_root(config, exclude_set, Some(&root), &current, is_dir) {
                return false;
            }
        }

        match std::fs::metadata(path) {
            Ok(metadata) => metadata.len() <= config.max_file_size_bytes,
            Err(_) => true,
        }
    }

    /// `path` spelled the way the indexer stored it.
    ///
    /// The indexer records each file under the workspace root as it was given,
    /// while FSEvents reports the resolved location. On a workspace reached
    /// through a symlink the two never match, so every lookup by event path
    /// missed: an edit re-parsed the file without removing its old symbols, a
    /// delete removed nothing, and the graph only ever grew. Translating at
    /// intake gives every later step one spelling.
    pub fn indexed_form(&self, path: &Path) -> PathBuf {
        match self.locate(path) {
            Some((root, relative, _, _)) => root.join(relative),
            None => path.to_path_buf(),
        }
    }

    /// The workspace root `path` falls under, in the form it was given, and
    /// `path` relative to it.
    ///
    /// Roots and event paths do not reliably share a spelling. A workspace
    /// opened as `/var/folders/...` or through any symlinked directory is
    /// reported by FSEvents at its resolved location, `/private/var/folders/...`,
    /// so a plain prefix test rejected every event and the watcher admitted
    /// nothing at all. The event path is compared, as reported, against both
    /// spellings of the root; that needs no filesystem access, so it still
    /// works when the file's directory was deleted along with it.
    ///
    /// A path reported in unresolved form is additionally resolved through its
    /// parent directory. The most specific root wins when workspace folders
    /// nest.
    fn locate(&self, path: &Path) -> Option<(PathBuf, PathBuf, &IndexConfig, &globset::GlobSet)> {
        let resolved = path
            .parent()
            .and_then(|parent| parent.canonicalize().ok())
            .zip(path.file_name())
            .map(|(parent, name)| parent.join(name));

        let mut best: Option<(usize, PathBuf, PathBuf, &IndexConfig, &globset::GlobSet)> = None;
        for (given, canonical, config, exclude_set) in &self.roots {
            for (candidate, root) in [
                (Some(path), given),
                (Some(path), canonical),
                (resolved.as_deref(), canonical),
            ] {
                let Some(candidate) = candidate else { continue };
                let Ok(relative) = candidate.strip_prefix(root) else {
                    continue;
                };
                let depth = root.components().count();
                if best.as_ref().is_none_or(|(d, ..)| depth > *d) {
                    best = Some((
                        depth,
                        given.clone(),
                        relative.to_path_buf(),
                        config,
                        exclude_set,
                    ));
                }
            }
        }
        best.map(|(_, root, relative, config, exclude_set)| (root, relative, config, exclude_set))
    }
}

/// Configuration for a single indexing run.
#[derive(Debug, Clone)]
pub struct IndexConfig {
    /// Directory names to always skip (e.g. `node_modules`, `target`).
    pub exclude_dirs: Vec<String>,
    /// Glob patterns for additional exclusions (user-configured).
    pub exclude_patterns: Vec<String>,
    /// Maximum file size in bytes. Files larger than this are skipped.
    pub max_file_size_bytes: u64,
    /// Maximum recursion depth for directory traversal.
    pub max_depth: u32,
    /// Maximum number of files to index in a single run.
    pub max_files: usize,
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            exclude_dirs: Self::default_exclude_dirs(),
            exclude_patterns: Self::default_exclude_patterns(),
            max_file_size_bytes: 1024 * 1024, // 1 MiB
            max_depth: 20,
            max_files: Self::DEFAULT_MAX_FILES,
        }
    }
}

impl IndexConfig {
    /// Files indexed per scan when neither the client nor `--max-files` says otherwise.
    pub const DEFAULT_MAX_FILES: usize = 5_000;

    /// The hardcoded list of directories that are always excluded.
    ///
    /// Three categories:
    /// 1. **Build / dependency / cache dirs** — never source code, dragging them
    ///    through tree-sitter wastes cycles. Indexer-runaway protection
    ///    (see workspace_indexer_embedding_runaway memory note: codegraph-pro
    ///    MCP startup spinning fastembed/ONNX for 30+ min on large workspaces).
    /// 2. **IDE / tooling state** — ephemeral, churns frequently, no semantic
    ///    value for code intelligence.
    /// 3. **Sensitive credential dirs** — `~/.aws`, `~/.ssh` etc. A user who
    ///    accidentally indexes their home dir (or a project rooted inside it)
    ///    should not have those embedded into graph.db. Defense in depth on
    ///    top of the per-extension secret skip in `default_exclude_patterns`.
    pub fn default_exclude_dirs() -> Vec<String> {
        [
            // Generic build / artifact dirs
            "node_modules",
            "target",
            "dist",
            "build",
            "out",
            "coverage",
            "htmlcov",
            "results",
            "logs",
            "tmp",
            // VCS / SCM metadata
            ".git",
            // Python tooling
            "__pycache__",
            "vendor",
            ".venv",
            "venv",
            ".tox",
            ".pytest_cache",
            ".mypy_cache",
            ".ruff_cache",
            ".eggs",
            // Node / JS tooling
            ".next",
            ".nuxt",
            ".svelte-kit",
            ".parcel-cache",
            ".npm",
            ".yarn",
            ".pnpm-store",
            ".cache",
            // Rust / Ruby / Java / Gradle
            ".cargo",
            ".bundle",
            ".gradle",
            ".kotlin",
            // Apple / iOS
            "DerivedData",
            "Pods",
            "xcuserdata",
            // CMake out-of-source build dirs
            "cmake-build-debug",
            "cmake-build-release",
            // Test / benchmark / example / binary-output dirs
            "benches",
            "examples",
            "fixtures",
            "cases",
            "bin",
            // IDE state
            ".idea",
            ".vscode-test",
            ".fleet",
            // Infrastructure-as-code state
            ".terraform",
            ".terragrunt-cache",
            ".serverless",
            // Sensitive credential / config dirs — never code, often secret
            ".aws",
            ".ssh",
            ".gnupg",
            ".kube",
            ".docker",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
    }

    /// Built-in glob patterns for files we should never index — binary
    /// archives, prebuilt artifacts, OS metadata. These shapes are
    /// near-universally non-source and dragging them through tree-sitter
    /// + embedding wastes cycles. Bounty 2026-05-03: a `bounty/` workspace
    /// containing thousands of `.tar.gz` / `.deb` proof bundles caused a
    /// 4.3 GB / 644% CPU runaway during initial embedding because the
    /// indexer didn't filter binary file extensions.
    pub fn default_exclude_patterns() -> Vec<String> {
        [
            // Archives / packaged artifacts
            "**/*.tar.gz",
            "**/*.tar.bz2",
            "**/*.tar.xz",
            "**/*.tgz",
            "**/*.tbz2",
            "**/*.zip",
            "**/*.7z",
            "**/*.rar",
            "**/*.deb",
            "**/*.rpm",
            "**/*.pkg",
            "**/*.dmg",
            "**/*.iso",
            "**/*.img",
            // Compiled / native binaries
            "**/*.exe",
            "**/*.dll",
            "**/*.so",
            "**/*.dylib",
            "**/*.bin",
            "**/*.o",
            "**/*.a",
            "**/*.lib",
            "**/*.obj",
            "**/*.pdb",
            // Compiled bytecode (already in __pycache__/ etc. but glob covers stragglers)
            "**/*.pyc",
            "**/*.pyo",
            "**/*.class",
            "**/*.jar",
            "**/*.war",
            // Disk images / proof bundles
            "**/*.qcow2",
            "**/*.vmdk",
            "**/*.vdi",
            "**/*.vhd",
            // Office / PDF / media (not code)
            "**/*.pdf",
            "**/*.docx",
            "**/*.xlsx",
            "**/*.pptx",
            "**/*.png",
            "**/*.jpg",
            "**/*.jpeg",
            "**/*.gif",
            "**/*.bmp",
            "**/*.svg",
            "**/*.mp3",
            "**/*.mp4",
            "**/*.mov",
            "**/*.avi",
            "**/*.webm",
            // OS metadata
            "**/.DS_Store",
            "**/Thumbs.db",
            // Misc bulky non-source
            "**/*.sqlite",
            "**/*.db",
            "**/*.lock",
            // Package artifacts
            "**/*.vsix",
            "**/*.tgz",
            "**/*.whl",
            "**/*.gem",
            "**/*.nupkg",
            // Vendored tree-sitter parser sources (generated C, not user code).
            // Two globs needed: one matches the dir itself so it's skipped
            // during directory walk, the other matches files inside it.
            "**/tree-sitter-*-src",
            "**/tree-sitter-*-src/**",
            // Cryptographic material — never code; never want this content
            // either parsed OR embedded into graph.db. Coverage:
            //   - Private keys: PEM / DER / PKCS#12 / PKCS#8 / OpenSSH
            //   - Certificates: PEM / DER / certificate bundles
            //   - PGP / GPG keyrings + ASCII-armored signatures
            //   - Password databases (KeePass)
            //   - Web-auth artifacts (htpasswd, netrc)
            //   - SSH key filenames per OpenSSH convention
            //   - Terraform state (contains secrets after apply)
            "**/*.pem",
            "**/*.key",
            "**/*.priv",
            "**/*.privkey",
            "**/*.p12",
            "**/*.pfx",
            "**/*.crt",
            "**/*.cer",
            "**/*.der",
            "**/*.gpg",
            "**/*.asc",
            "**/*.kdb",
            "**/*.kdbx",
            "**/.htpasswd",
            "**/.netrc",
            "**/id_rsa",
            "**/id_rsa.pub",
            "**/id_ed25519",
            "**/id_ed25519.pub",
            "**/id_dsa",
            "**/id_ecdsa",
            "**/known_hosts",
            "**/authorized_keys",
            "**/*.tfstate",
            "**/*.tfstate.backup",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
    }

    /// Bounty 2026-05-03 — extend the exclude_patterns from a workspace's
    /// `.codegraphignore` file if present. Format is simple gitignore-like:
    /// one pattern per line, `#` for comments, blank lines ignored. Not a
    /// full gitignore parser (no `!` negation, no path-anchored `/`-prefix
    /// semantics) — keeps complexity bounded while solving the bounty
    /// workspace runaway.
    ///
    /// If `.codegraphignore` doesn't exist, this is a no-op (returns
    /// without modifying `self`). Errors reading the file are logged
    /// and ignored.
    pub fn extend_from_codegraphignore(&mut self, workspace_root: &Path) {
        let path = workspace_root.join(".codegraphignore");
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!("Failed to read {}: {}", path.display(), e);
                }
                return;
            }
        };
        let mut added = 0usize;
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            self.exclude_patterns.push(trimmed.to_string());
            added += 1;
        }
        if added > 0 {
            tracing::info!("Loaded {} patterns from {}", added, path.display());
        }
    }

    /// Build a `GlobSet` from `exclude_patterns`, normalizing gitignore-like
    /// directory and relative patterns into `globset`-compatible variants
    /// without mutating the raw entries in `self.exclude_patterns`.
    pub(crate) fn build_exclude_set(&self) -> globset::GlobSet {
        let mut builder = globset::GlobSetBuilder::new();
        let mut seen = std::collections::HashSet::new();
        for pattern in &self.exclude_patterns {
            for normalized in normalize_exclude_pattern(pattern) {
                if !seen.insert(normalized.clone()) {
                    continue;
                }
                match globset::Glob::new(&normalized) {
                    Ok(g) => {
                        builder.add(g);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Invalid exclude pattern '{}' (normalized '{}'): {}",
                            pattern,
                            normalized,
                            e
                        );
                    }
                }
            }
        }
        builder.build().unwrap_or_else(|e| {
            tracing::warn!("Failed to build exclude GlobSet: {}", e);
            globset::GlobSet::empty()
        })
    }
}

/// Result of an indexing run.
#[derive(Debug, Clone, Default)]
pub struct IndexResult {
    /// Total files encountered (parsed + skipped).
    pub total_files: usize,
    /// Files that were actually parsed (new or changed).
    pub files_parsed: usize,
    /// Files skipped because their content hash was unchanged.
    pub files_skipped: usize,
    /// Per-language file counts (key: parser's `language()` string).
    /// Used for `index.languageBreakdown` telemetry so we know which
    /// parsers are actually exercised on real workspaces. Counts include
    /// both parsed and hash-skipped files (all files the parser claimed).
    pub by_language: std::collections::HashMap<String, usize>,
    /// Per-language parser error counts. A parser error here means the
    /// tree-sitter parse step itself failed — distinct from "no files
    /// of this language found." Drives parser-quality prioritization.
    pub parser_errors_by_language: std::collections::HashMap<String, usize>,
}

/// Shared indexer for walking directories, hashing files, and parsing them
/// into a [`CodeGraph`].
pub struct Indexer {
    parsers: Arc<ParserRegistry>,
    index_state: Arc<Mutex<IndexState>>,
}

impl Indexer {
    /// Create a new indexer backed by the given parser registry and index state.
    pub fn new(parsers: Arc<ParserRegistry>, index_state: Arc<Mutex<IndexState>>) -> Self {
        Self {
            parsers,
            index_state,
        }
    }

    /// Compute a fast content hash (FNV-1a 64-bit).
    pub fn hash_content(content: &[u8]) -> u64 {
        let mut hash: u64 = 0xcbf29ce484222325;
        for &byte in content {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash
    }

    /// Index all workspace folders, resolve cross-file imports, and persist
    /// index state.
    ///
    /// This is the main entry-point for full (re-)indexing.
    pub async fn index_workspace(
        &self,
        graph: &Arc<RwLock<CodeGraph>>,
        folders: &[PathBuf],
        config: &IndexConfig,
    ) -> IndexResult {
        // Crash-phase breadcrumb: parsing runs native tree-sitter grammars over
        // arbitrary source — the leading suspect for the remaining win32
        // 0xC0000005 startup crashes. Shared by the MCP and LSP backends, so
        // this one guard tags every parse pass. Resets to `serving` on return.
        let _phase = crate::crash_phase::enter("index_parse");
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut result = IndexResult::default();

        for folder in folders {
            // Bounty 2026-05-03 — extend exclude_patterns from this
            // folder's `.codegraphignore` if present. Per-folder so each
            // workspace can have its own rules; doesn't pollute other
            // folders' configs.
            let mut folder_config = config.clone();
            folder_config.extend_from_codegraphignore(folder);
            let (total, parsed, skipped, by_lang, parser_errors) = self
                .index_directory_in_root(graph, folder, folder, &folder_config, 0, counter.clone())
                .await;
            result.total_files += total;
            result.files_parsed += parsed;
            result.files_skipped += skipped;
            for (lang, count) in by_lang {
                *result.by_language.entry(lang).or_insert(0) += count;
            }
            for (lang, count) in parser_errors {
                *result.parser_errors_by_language.entry(lang).or_insert(0) += count;
            }
        }

        // Resolve cross-file imports
        {
            let mut g = graph.write().await;
            GraphUpdater::resolve_cross_file_imports(&mut g);
        }

        // Detect runtime dependencies
        {
            let mut g = graph.write().await;
            let routes = crate::runtime_deps::detect_route_handlers(&mut g);
            let clients = crate::runtime_deps::detect_http_client_calls(&mut g);
            if routes > 0 || clients > 0 {
                let edges = crate::runtime_deps::create_runtime_call_edges(&mut g);
                tracing::info!(
                    "Runtime deps: {} routes, {} clients, {} edges",
                    routes,
                    clients,
                    edges
                );
            }
        }

        // Persist index state
        {
            let state = self.index_state.lock().await;
            state.save();
        }

        result
    }

    /// Recursively walk a directory and index supported files.
    ///
    /// Returns `(total_encountered, files_parsed, files_skipped)`.
    pub fn index_directory<'a>(
        &'a self,
        graph: &'a Arc<RwLock<CodeGraph>>,
        dir: &'a Path,
        config: &'a IndexConfig,
        depth: u32,
        counter: Arc<std::sync::atomic::AtomicUsize>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = (
                        usize,
                        usize,
                        usize,
                        std::collections::HashMap<String, usize>,
                        std::collections::HashMap<String, usize>,
                    ),
                > + Send
                + 'a,
        >,
    > {
        self.index_directory_in_root(graph, dir, dir, config, depth, counter)
    }

    fn index_directory_in_root<'a>(
        &'a self,
        graph: &'a Arc<RwLock<CodeGraph>>,
        root: &'a Path,
        dir: &'a Path,
        config: &'a IndexConfig,
        depth: u32,
        counter: Arc<std::sync::atomic::AtomicUsize>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = (
                        usize,
                        usize,
                        usize,
                        std::collections::HashMap<String, usize>,
                        std::collections::HashMap<String, usize>,
                    ),
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            use std::sync::atomic::Ordering;

            let empty_by_lang: std::collections::HashMap<String, usize> = Default::default();
            let empty_errors: std::collections::HashMap<String, usize> = Default::default();

            if depth > config.max_depth {
                tracing::warn!(
                    "Skipping {:?}: exceeded max indexing depth of {}",
                    dir,
                    config.max_depth
                );
                return (0, 0, 0, empty_by_lang, empty_errors);
            }

            if counter.load(Ordering::Relaxed) >= config.max_files {
                return (0, 0, 0, empty_by_lang, empty_errors);
            }

            let exclude_set = config.build_exclude_set();
            let supported_extensions = self.parsers.supported_extensions();

            tracing::debug!("Scanning directory: {:?}", dir);

            let mut total = 0usize;
            let mut parsed = 0usize;
            let mut skipped = 0usize;
            let mut by_language: std::collections::HashMap<String, usize> = Default::default();
            let mut parser_errors: std::collections::HashMap<String, usize> = Default::default();

            let entries = match std::fs::read_dir(dir) {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!("Cannot read directory {:?}: {}", dir, e);
                    return (0, 0, 0, empty_by_lang, empty_errors);
                }
            };

            for entry in entries.flatten() {
                if counter.load(Ordering::Relaxed) >= config.max_files {
                    tracing::warn!(
                        "Reached max indexed file limit of {}; stopping. Raise it with \
                         --max-files or the codegraph.maxFiles setting",
                        config.max_files
                    );
                    break;
                }

                let path = entry.path();

                let is_dir = path.is_dir();
                if is_excluded_entry_in_root(config, &exclude_set, Some(root), &path, is_dir) {
                    continue;
                }

                if is_dir {
                    let (t, p, s, child_by_lang, child_errors) = self
                        .index_directory_in_root(graph, root, &path, config, depth + 1, counter.clone())
                        .await;
                    total += t;
                    parsed += p;
                    skipped += s;
                    for (lang, count) in child_by_lang {
                        *by_language.entry(lang).or_insert(0) += count;
                    }
                    for (lang, count) in child_errors {
                        *parser_errors.entry(lang).or_insert(0) += count;
                    }
                } else if path.is_file() {
                    // Skip files that exceed the configurable size limit
                    if let Ok(metadata) = std::fs::metadata(&path) {
                        if metadata.len() > config.max_file_size_bytes {
                            tracing::info!(
                                "Skipping {:?}: file size {} exceeds limit of {}",
                                path,
                                metadata.len(),
                                config.max_file_size_bytes
                            );
                            continue;
                        }
                    }

                    // Check if file has a supported extension
                    if let Some(ext) = path.extension() {
                        let ext_str = ext.to_string_lossy();
                        let ext_with_dot = format!(".{}", ext_str);
                        let is_supported = supported_extensions
                            .iter()
                            .any(|e| *e == ext_str.as_ref() || *e == ext_with_dot);

                        if is_supported {
                            // Resolve the parser before parsing so we can
                            // attribute the file (and any error) to a
                            // specific language for telemetry.
                            let language = self
                                .parsers
                                .parser_for_path(&path)
                                .map(|p| p.language().to_string())
                                .unwrap_or_else(|| "unknown".to_string());
                            match self.index_file(graph, &path).await {
                                Ok(was_parsed) => {
                                    total += 1;
                                    counter.fetch_add(1, Ordering::Relaxed);
                                    *by_language.entry(language).or_insert(0) += 1;
                                    if was_parsed {
                                        parsed += 1;
                                    } else {
                                        skipped += 1;
                                        tracing::trace!("Skipped unchanged: {:?}", path);
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!("Failed to index {:?}: {}", path, e);
                                    *parser_errors.entry(language).or_insert(0) += 1;
                                }
                            }
                        }
                    }
                }
            }

            (total, parsed, skipped, by_language, parser_errors)
        })
    }

    /// Index a single file. Returns `Ok(true)` if the file was parsed,
    /// `Ok(false)` if it was skipped because the content hash is unchanged.
    pub async fn index_file(
        &self,
        graph: &Arc<RwLock<CodeGraph>>,
        path: &Path,
    ) -> Result<bool, String> {
        // Read content and compute hash
        let content = std::fs::read(path).map_err(|e| format!("Read error: {e}"))?;
        let hash = Self::hash_content(&content);

        // Check if file content has changed since last index
        {
            let state = self.index_state.lock().await;
            if let Some(cached_hash) = state.get_hash(path) {
                if cached_hash == hash {
                    return Ok(false); // Unchanged
                }
            }
        }

        // File is new or changed — remove old nodes and parse
        {
            let mut g = graph.write().await;
            let path_str = path.to_string_lossy().to_string();
            if let Ok(old_nodes) = g.query().property("path", path_str).execute() {
                for old_id in old_nodes {
                    let _ = g.delete_node(old_id);
                }
            }

            match self.parsers.parse_file(path, &mut g) {
                Ok(_file_info) => {
                    drop(g);
                    // Update hash in index state
                    let mut state = self.index_state.lock().await;
                    state.set_hash(path.to_path_buf(), hash);
                    Ok(true)
                }
                Err(e) => Err(format!("{:?}", e)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_exclude_patterns_includes_binary_archives() {
        let patterns = IndexConfig::default_exclude_patterns();
        // Bounty 2026-05-03 specifically called out these archive shapes.
        assert!(patterns.iter().any(|p| p.contains("tar.gz")));
        assert!(patterns.iter().any(|p| p.contains("zip")));
        assert!(patterns.iter().any(|p| p.contains("deb")));
        assert!(patterns.iter().any(|p| p.contains("DS_Store")));
    }

    #[test]
    fn default_config_has_default_exclude_patterns() {
        let config = IndexConfig::default();
        assert!(
            !config.exclude_patterns.is_empty(),
            "default IndexConfig must populate exclude_patterns"
        );
    }

    fn filter_config(exclude_dirs: &[&str], max_depth: u32) -> IndexConfig {
        IndexConfig {
            exclude_dirs: exclude_dirs.iter().map(|d| d.to_string()).collect(),
            exclude_patterns: vec![],
            max_file_size_bytes: 1024 * 1024,
            max_depth,
            max_files: 1000,
        }
    }

    #[test]
    fn workspace_filter_excludes_what_the_indexer_excludes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::create_dir_all(root.join("src/cache")).unwrap();
        let filter =
            WorkspaceFilter::new(std::slice::from_ref(&root), &filter_config(&["cache"], 20));

        assert!(filter.admits(&root.join("src/lib.rs")));
        // An excluded directory excludes everything beneath it, however deep -
        // a watcher event names only the file, so every ancestor is checked.
        assert!(!filter.admits(&root.join("src/cache/gen.rs")));
        assert!(!filter.admits(&root.join("cache/deep/er/gen.rs")));
        // Hidden entries, at any level, as the indexer's walk skips them.
        assert!(!filter.admits(&root.join(".hidden.rs")));
        assert!(!filter.admits(&root.join("src/.git/x.rs")));
        // Outside every workspace root.
        assert!(!filter.admits(Path::new("/somewhere/else/lib.rs")));
    }

    #[test]
    fn workspace_filter_reads_codegraphignore_per_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::write(root.join(".codegraphignore"), "**/generated/**\n").unwrap();
        let filter = WorkspaceFilter::new(std::slice::from_ref(&root), &filter_config(&[], 20));

        assert!(!filter.admits(&root.join("src/generated/out.rs")));
        assert!(filter.admits(&root.join("src/handwritten.rs")));
    }

    #[test]
    fn workspace_filter_enforces_max_depth() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let filter = WorkspaceFilter::new(std::slice::from_ref(&root), &filter_config(&[], 1));

        assert!(filter.admits(&root.join("a/file.rs")));
        assert!(!filter.admits(&root.join("a/b/file.rs")));
    }

    /// A workspace reached through a symlink is reported by the OS at its
    /// resolved location. An explicit symlink is used rather than relying on
    /// macOS's `/var` -> `/private/var`, which Linux CI would not exercise.
    #[cfg(unix)]
    #[test]
    fn workspace_filter_matches_events_at_the_resolved_path() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(real.join("src/cache")).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let filter =
            WorkspaceFilter::new(std::slice::from_ref(&link), &filter_config(&["cache"], 20));
        let resolved = real.canonicalize().unwrap();

        // Admitted and excluded by the same rule whichever spelling arrives.
        assert!(filter.admits(&resolved.join("src/lib.rs")));
        assert!(!filter.admits(&resolved.join("src/cache/gen.rs")));

        // Translated back to the spelling the indexer stored, so lookups by
        // path find the file's existing nodes instead of duplicating them.
        assert_eq!(
            filter.indexed_form(&resolved.join("src/lib.rs")),
            link.join("src/lib.rs")
        );
        assert_eq!(
            filter.indexed_form(&link.join("src/lib.rs")),
            link.join("src/lib.rs")
        );
    }

    /// Deleting a directory removes the parent an event path would be resolved
    /// through, so a resolved-form path must be located without touching disk.
    #[cfg(unix)]
    #[test]
    fn workspace_filter_locates_files_in_a_deleted_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(real.join("src/old")).unwrap();
        std::fs::write(real.join("src/old/a.rs"), "fn a() {}\n").unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let filter = WorkspaceFilter::new(std::slice::from_ref(&link), &filter_config(&[], 20));
        let deleted = real.canonicalize().unwrap().join("src/old/a.rs");
        std::fs::remove_dir_all(real.join("src/old")).unwrap();

        assert!(filter.admits(&deleted));
        assert_eq!(filter.indexed_form(&deleted), link.join("src/old/a.rs"));
    }

    #[test]
    fn workspace_filter_prefers_the_most_specific_root() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().to_path_buf();
        let inner = outer.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        // Only the inner root excludes `vendor`.
        std::fs::write(inner.join(".codegraphignore"), "**/vendor/**\n").unwrap();
        let filter = WorkspaceFilter::new(&[outer.clone(), inner.clone()], &filter_config(&[], 20));

        assert!(!filter.admits(&inner.join("vendor/x.rs")));
    }

    #[test]
    fn extend_from_codegraphignore_appends_patterns() {
        let tmp = tempfile::tempdir().expect("tmp");
        std::fs::write(
            tmp.path().join(".codegraphignore"),
            "# comment line\n\nproof-*-*/\n*.poc.cpp\n  spaced-pattern.zip  \n",
        )
        .unwrap();
        let mut config = IndexConfig {
            exclude_dirs: vec![],
            exclude_patterns: vec!["already-here".to_string()],
            max_file_size_bytes: 1024,
            max_depth: 5,
            max_files: 100,
        };
        config.extend_from_codegraphignore(tmp.path());
        // Pre-existing patterns are kept.
        assert!(config.exclude_patterns.iter().any(|p| p == "already-here"));
        // New patterns appended (3 valid lines, comment + blank skipped).
        assert!(config.exclude_patterns.iter().any(|p| p == "proof-*-*/"));
        assert!(config.exclude_patterns.iter().any(|p| p == "*.poc.cpp"));
        // Whitespace trimmed.
        assert!(config
            .exclude_patterns
            .iter()
            .any(|p| p == "spaced-pattern.zip"));
    }

    #[test]
    fn extend_from_codegraphignore_no_op_when_file_missing() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mut config = IndexConfig::default();
        let before_len = config.exclude_patterns.len();
        config.extend_from_codegraphignore(tmp.path());
        assert_eq!(
            config.exclude_patterns.len(),
            before_len,
            "missing .codegraphignore must not change exclude_patterns"
        );
    }

    #[test]
    fn build_exclude_set_matches_default_archive_patterns() {
        let config = IndexConfig::default();
        let set = config.build_exclude_set();
        // Files matching defaults should be filtered.
        assert!(set.is_match("/repo/proof-bundle.tar.gz"));
        assert!(set.is_match("/repo/MSRC-VULN-12345.zip"));
        assert!(set.is_match("/path/to/.DS_Store"));
        assert!(set.is_match("/path/to/binary.so"));
        // Source files should NOT be filtered.
        assert!(!set.is_match("/repo/src/main.rs"));
        assert!(!set.is_match("/repo/src/handler.go"));
        assert!(!set.is_match("/repo/lib/foo.cpp"));
    }

    #[test]
    fn default_exclude_dirs_includes_python_node_and_credential_dirs() {
        let dirs = IndexConfig::default_exclude_dirs();
        // Python tooling caches
        assert!(dirs.iter().any(|d| d == ".venv"));
        assert!(dirs.iter().any(|d| d == ".pytest_cache"));
        assert!(dirs.iter().any(|d| d == ".mypy_cache"));
        // Node tooling
        assert!(dirs.iter().any(|d| d == ".next"));
        assert!(dirs.iter().any(|d| d == ".yarn"));
        // iOS / Apple
        assert!(dirs.iter().any(|d| d == "Pods"));
        // IaC
        assert!(dirs.iter().any(|d| d == ".terraform"));
        // Sensitive credential dirs
        assert!(dirs.iter().any(|d| d == ".aws"));
        assert!(dirs.iter().any(|d| d == ".ssh"));
        assert!(dirs.iter().any(|d| d == ".gnupg"));
        assert!(dirs.iter().any(|d| d == ".kube"));
    }

    #[test]
    fn build_exclude_set_filters_secret_file_extensions() {
        let config = IndexConfig::default();
        let set = config.build_exclude_set();
        // Private keys + cert bundles — must never be indexed or embedded.
        assert!(set.is_match("/repo/keys/server.pem"));
        assert!(set.is_match("/repo/secret.key"));
        assert!(set.is_match("/repo/identity.p12"));
        assert!(set.is_match("/repo/codesign.pfx"));
        // Certificates
        assert!(set.is_match("/repo/cert.crt"));
        assert!(set.is_match("/repo/cert.cer"));
        assert!(set.is_match("/repo/cert.der"));
        // PGP / GPG
        assert!(set.is_match("/repo/release.gpg"));
        assert!(set.is_match("/repo/release.asc"));
        // Password DBs
        assert!(set.is_match("/repo/passwords.kdbx"));
        // SSH conventional filenames (no extension)
        assert!(set.is_match("/home/user/.ssh/id_rsa"));
        assert!(set.is_match("/home/user/.ssh/id_ed25519"));
        assert!(set.is_match("/home/user/.ssh/authorized_keys"));
        assert!(set.is_match("/home/user/.ssh/known_hosts"));
        // Web auth
        assert!(set.is_match("/repo/.htpasswd"));
        assert!(set.is_match("/repo/.netrc"));
        // Terraform state (secrets after apply)
        assert!(set.is_match("/repo/terraform.tfstate"));
        assert!(set.is_match("/repo/terraform.tfstate.backup"));
        // Source files MUST still pass — bg: a file called `crypto.rs`
        // looks key-adjacent but is normal source.
        assert!(!set.is_match("/repo/src/crypto.rs"));
        assert!(!set.is_match("/repo/src/keys.go"));
        assert!(!set.is_match("/repo/src/auth.py"));
    }

    #[test]
    fn normalize_exclude_pattern_handles_dir_relative_and_windows_shapes() {
        assert_eq!(
            normalize_exclude_pattern("worktrees/"),
            vec!["worktrees", "**/worktrees", "**/worktrees/**"]
        );
        assert_eq!(
            normalize_exclude_pattern("worktrees"),
            vec!["worktrees", "**/worktrees", "**/worktrees/**"]
        );
        assert_eq!(
            normalize_exclude_pattern("data/**"),
            vec!["data/**"]
        );
        assert_eq!(
            normalize_exclude_pattern(".venv-*/**"),
            vec![".venv-*/**"]
        );
        assert_eq!(
            normalize_exclude_pattern("proof-*-*/"),
            vec!["proof-*-*", "**/proof-*-*", "**/proof-*-*/**"]
        );
        assert_eq!(
            normalize_exclude_pattern("*.poc.cpp"),
            vec!["*.poc.cpp", "**/*.poc.cpp"]
        );
        assert_eq!(
            normalize_exclude_pattern("src/generated/**"),
            vec!["src/generated/**"]
        );
        assert_eq!(
            normalize_exclude_pattern("./worktrees/"),
            vec!["worktrees", "**/worktrees", "**/worktrees/**"]
        );
        assert_eq!(
            normalize_exclude_pattern("/foo/"),
            vec!["foo", "foo/**"]
        );
        assert_eq!(
            normalize_exclude_pattern("data\\sub\\"),
            vec!["data/sub", "data/sub/**"]
        );
        assert_eq!(
            normalize_exclude_pattern("*.rs"),
            vec!["*.rs", "**/*.rs"]
        );
        assert_eq!(
            normalize_exclude_pattern("build/out"),
            vec!["build/out"]
        );
        assert_eq!(
            normalize_exclude_pattern("**/*.tar.gz"),
            vec!["**/*.tar.gz"]
        );
        assert_eq!(
            normalize_exclude_pattern("C:\\repo\\generated\\"),
            vec!["C:/repo/generated", "C:/repo/generated/**"]
        );
    }

    #[test]
    fn is_excluded_entry_matches_windows_paths_for_worktrees_and_data() {
        let mut config = filter_config(&[], 20);
        config.exclude_patterns = vec![
            "worktrees/".to_string(),
            "data/**".to_string(),
            ".venv-*/**".to_string(),
            "proof-*-*/".to_string(),
            "*.poc.cpp".to_string(),
            "src/generated/**".to_string(),
        ];
        let set = config.build_exclude_set();

        let root = Path::new(r"C:\go\dieza-unet");
        assert!(is_excluded_entry_in_root(
            &config,
            &set,
            Some(root),
            Path::new(r"C:\go\dieza-unet\worktrees"),
            true
        ));
        assert!(is_excluded_entry_in_root(
            &config,
            &set,
            Some(root),
            Path::new(r"C:\go\dieza-unet\worktrees\foo\bar.py"),
            false
        ));
        assert!(is_excluded_entry_in_root(
            &config,
            &set,
            Some(root),
            Path::new(r"C:\go\dieza-unet\data"),
            true
        ));
        assert!(is_excluded_entry_in_root(
            &config,
            &set,
            Some(root),
            Path::new(r"C:\go\dieza-unet\data\x.py"),
            false
        ));
        // Root-anchored `data/**` must NOT exclude nested package source directories.
        assert!(!is_excluded_entry_in_root(
            &config,
            &set,
            Some(root),
            Path::new(r"C:\go\dieza-unet\src\pkg\data"),
            true
        ));
        assert!(!is_excluded_entry_in_root(
            &config,
            &set,
            Some(root),
            Path::new(r"C:\go\dieza-unet\src\pkg\data\svg_renderer.py"),
            false
        ));
        assert!(is_excluded_entry_in_root(
            &config,
            &set,
            Some(root),
            Path::new(r"C:\go\dieza-unet\proof-1-2"),
            true
        ));
        assert!(is_excluded_entry_in_root(
            &config,
            &set,
            Some(root),
            Path::new(r"C:\go\dieza-unet\proof-1-2\repro.c"),
            false
        ));
        assert!(is_excluded_entry_in_root(
            &config,
            &set,
            Some(root),
            Path::new(r"C:\go\dieza-unet\src\case.poc.cpp"),
            false
        ));
        assert!(is_excluded_entry_in_root(
            &config,
            &set,
            Some(root),
            Path::new(r"C:\go\dieza-unet\src\generated\pb.rs"),
            false
        ));
        assert!(!is_excluded_entry_in_root(
            &config,
            &set,
            Some(root),
            Path::new(r"C:\go\dieza-unet\src\model.py"),
            false
        ));
        assert!(!is_excluded_entry_in_root(
            &config,
            &set,
            Some(root),
            Path::new(r"C:\go\dieza-unet\src\worktrees_helper.py"),
            false
        ));
        assert!(!is_excluded_entry_in_root(
            &config,
            &set,
            Some(root),
            Path::new(r"C:\go\dieza-unet\generated\keep.rs"),
            false
        ));

        // Bare `worktrees` (no trailing slash) behaves identically.
        let mut bare = filter_config(&[], 20);
        bare.exclude_patterns = vec!["worktrees".to_string()];
        let bare_set = bare.build_exclude_set();
        assert!(is_excluded_entry(
            &bare,
            &bare_set,
            Path::new(r"C:\go\dieza-unet\worktrees"),
            true
        ));
        assert!(is_excluded_entry(
            &bare,
            &bare_set,
            Path::new(r"C:\go\dieza-unet\worktrees\foo\bar.py"),
            false
        ));
        assert!(!is_excluded_entry(
            &bare,
            &bare_set,
            Path::new(r"C:\go\dieza-unet\src\model.py"),
            false
        ));
    }

    #[test]
    fn workspace_filter_excludes_worktrees_and_data_from_codegraphignore() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::write(
            root.join(".codegraphignore"),
            "worktrees/\ndata/**\nmodels/**\nproof-*-*/\n*.poc.cpp\nsrc/generated/**\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("worktrees/foo")).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::create_dir_all(root.join("models")).unwrap();
        std::fs::create_dir_all(root.join("src/pkg/models")).unwrap();
        std::fs::create_dir_all(root.join("src/pkg/data")).unwrap();
        std::fs::create_dir_all(root.join("src/generated")).unwrap();
        std::fs::create_dir_all(root.join("proof-1-2")).unwrap();

        let filter = WorkspaceFilter::new(std::slice::from_ref(&root), &filter_config(&[], 20));
        assert!(!filter.admits(&root.join("worktrees/foo/bar.py")));
        assert!(!filter.admits(&root.join("data/x.py")));
        assert!(!filter.admits(&root.join("models/weights.py")));
        assert!(filter.admits(&root.join("src/pkg/models/unet_v7.py")));
        assert!(filter.admits(&root.join("src/pkg/data/svg_renderer.py")));
        assert!(!filter.admits(&root.join("proof-1-2/poc.c")));
        assert!(!filter.admits(&root.join("src/test.poc.cpp")));
        assert!(!filter.admits(&root.join("src/generated/out.rs")));
        assert!(filter.admits(&root.join("src/model.py")));
        assert!(filter.admits(&root.join("src/worktrees_helper.py")));
    }
}
