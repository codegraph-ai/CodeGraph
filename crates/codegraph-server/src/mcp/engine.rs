// Copyright 2025-2026 Andrey Vasilevsky <anvanster@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Model B resident engine.
//!
//! One resident process holds the heavy state — N project graphs plus a SINGLE
//! shared ONNX model — and serves the MCP tool surface to many thin clients over
//! a local IPC endpoint (Unix domain socket on Unix, Named Pipe on Windows).
//! Each agent session is a `--connect` relay (~20 MB, no graph, no model), so
//! per-session RAM stops scaling with session count and RocksDB lock contention
//! across concurrent sessions is eliminated.
//!
//! Multi-root: a connection's first line is an attach frame
//! (`{"cg_attach":{"workspace":"<abs>","explicit_workspace":false,"profile":...,"allow_tools":[...]}}`)
//! naming its workspace and optional per-client tool filter. When the attach
//! workspace was only an implicit CWD and the client's MCP `initialize` request
//! provides valid `params.roots`, the engine routes the session to that root.
//!
//! Lifecycle: a `--connect` shim auto-spawns the engine if no endpoint is live,
//! and the engine self-exits after an idle period with no connections.

use std::path::PathBuf;

use codegraph_memory::EmbeddingBackend;

use super::server::McpServer;

/// Configuration for a running engine.
pub struct EngineConfig {
    pub socket_path: PathBuf,
    pub embedding_model: EmbeddingBackend,
    pub exclude_dirs: Vec<String>,
    pub max_files: usize,
    pub full_body_embedding: bool,
    pub split_identifiers: bool,
    /// Build graphs only and never load the embedding model. An auto-spawned
    /// engine used to drop this along with every other resource setting but the
    /// model name, so a client that asked for graph-only still caused a model
    /// load in the engine it started (issue #23).
    pub graph_only: bool,
    /// Workspaces to pre-load at startup (optional; others load on attach).
    pub seeds: Vec<PathBuf>,
}

/// Per-client options sent by `--connect` in the attach frame.
#[derive(Debug, Default, Clone)]
pub struct ConnectOptions {
    /// True when the client passed `-w/--workspace` explicitly (so it takes
    /// precedence over `initialize.params.roots`).
    pub explicit_workspace: bool,
    /// Optional per-client `--profile` / `CODEGRAPH_TOOL_PROFILE`.
    pub profile: Option<String>,
    /// Optional per-client `--allow-tools` / `CODEGRAPH_ALLOW_TOOLS`.
    pub allow_tools: Vec<String>,
}

/// `~/.codegraph/fastembed_cache` — where the embedding model is cached.
#[cfg(any(unix, windows))]
fn model_cache_dir() -> PathBuf {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".codegraph")
        .join("fastembed_cache")
}

/// Seconds with no requests before the engine self-exits (even if idle
/// `--connect` relays keep their IPC pipes open).
/// Override with `CODEGRAPH_ENGINE_IDLE_SECS` (default 1800 = 30 min).
#[cfg(any(unix, windows))]
fn idle_timeout_secs() -> u64 {
    std::env::var("CODEGRAPH_ENGINE_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1800)
}

/// Seconds a workspace may sit without requests before it is evicted from RAM
/// (`graph.db` and `projects/<slug>/` stay on disk and reload on next request).
/// Override with `CODEGRAPH_WORKSPACE_IDLE_SECS` (default 900 = 15 min; `0` disables).
#[cfg(any(unix, windows))]
fn workspace_idle_timeout_secs() -> u64 {
    std::env::var("CODEGRAPH_WORKSPACE_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(900)
}

#[cfg(any(unix, windows))]
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Derive a deterministic Windows Named Pipe path (`\\.\pipe\...`) from a
/// `--socket` path. If the caller already passed a `\\.\pipe\` path, use it
/// verbatim; otherwise hash the normalized path so different `--socket` values
/// (e.g. test tempdirs) map to distinct pipes while the default path is stable.
#[cfg(any(windows, test))]
pub(crate) fn windows_pipe_name(socket_path: &std::path::Path) -> String {
    let raw = socket_path.to_string_lossy();
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with(r"\\.\pipe\") {
        return raw.into_owned();
    }
    // Stable FNV-1a 64-bit hash of normalized lowercase path (forward slashes).
    let normalized = lower.replace('\\', "/");
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in normalized.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let stem: String = socket_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("engine")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect();
    let stem = if stem.is_empty() {
        "engine".to_string()
    } else {
        stem
    };
    format!(r"\\.\pipe\codegraph-{stem}-{hash:016x}")
}

/// Canonicalize a workspace path while stripping Windows' `\\?\` verbatim
/// prefix on normal drive paths so `project_slug` and returned file paths match
/// standalone `--mcp` mode and `file:///C:/...` URIs.
pub(crate) fn normalize_workspace_path(workspace: PathBuf) -> PathBuf {
    let canon = workspace.canonicalize().unwrap_or(workspace);
    #[cfg(windows)]
    {
        let s = canon.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            if !stripped.starts_with("UNC\\") {
                return PathBuf::from(stripped);
            }
        }
    }
    canon
}

#[cfg(any(unix, windows))]
mod imp {
    use super::*;
    use crate::mcp::protocol::InitializeParams;
    use crate::mcp::server::parse_file_uri_or_path;
    use crate::mcp::tools::ToolProfile;
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
    use tokio::sync::Mutex;

    use codegraph_memory::VectorEngine;

    /// One slot per workspace. The slot is created under the lock; the load
    /// runs inside it, outside the lock, and every concurrent attach for the
    /// same workspace awaits that one load.
    struct WorkspaceEntry {
        slot: Arc<tokio::sync::OnceCell<Arc<McpServer>>>,
        last_used: Arc<AtomicU64>,
        in_flight: Arc<AtomicUsize>,
    }

    impl WorkspaceEntry {
        fn new(now: u64) -> Self {
            Self {
                slot: Arc::new(tokio::sync::OnceCell::new()),
                last_used: Arc::new(AtomicU64::new(now)),
                in_flight: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    struct AtomicCounterGuard<'a> {
        counter: &'a AtomicUsize,
        last_ts: Option<&'a AtomicU64>,
    }

    impl Drop for AtomicCounterGuard<'_> {
        fn drop(&mut self) {
            if let Some(ts) = self.last_ts {
                ts.store(now_unix(), Ordering::SeqCst);
            }
            self.counter.fetch_sub(1, Ordering::SeqCst);
        }
    }

    type Registry = Arc<Mutex<HashMap<PathBuf, Arc<WorkspaceEntry>>>>;

    pub(crate) struct Engine {
        pub(crate) cfg: EngineConfig,
        registry: Registry,
        /// One model shared by every workspace; initialized asynchronously so
        /// HTTP/IPC listeners can bind and answer `initialize`/`tools/list`
        /// immediately without blocking on ONNX model load.
        shared_engine: Arc<tokio::sync::OnceCell<Option<Arc<VectorEngine>>>>,
        /// Live request tracking — drives idle workspace eviction and idle-exit
        /// even while idle `--connect` relays keep their IPC pipes open.
        in_flight: AtomicUsize,
        last_request_at: AtomicU64,
    }

    impl Engine {
        pub(crate) async fn wait_shared_engine(&self) -> Option<Arc<VectorEngine>> {
            self.shared_engine
                .get_or_init(|| async { load_shared_model(&self.cfg).await })
                .await
                .clone()
        }

        pub(crate) fn default_workspace(&self) -> PathBuf {
            let ws = self
                .cfg
                .seeds
                .first()
                .cloned()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            normalize_workspace_path(ws)
        }

        pub(crate) async fn dispatch_request(
            self: &Arc<Self>,
            workspace: PathBuf,
            req: crate::mcp::JsonRpcRequest,
            profile: Option<ToolProfile>,
            allow_tools: Option<&HashSet<String>>,
        ) -> Option<crate::mcp::JsonRpcResponse> {
            let req_now = now_unix();
            self.in_flight.fetch_add(1, Ordering::SeqCst);
            self.last_request_at.store(req_now, Ordering::SeqCst);
            let _eng_guard = AtomicCounterGuard {
                counter: &self.in_flight,
                last_ts: Some(&self.last_request_at),
            };

            let (server, entry) = get_or_load(self, workspace).await;
            let _ws_guard = AtomicCounterGuard {
                counter: &entry.in_flight,
                last_ts: Some(&entry.last_used),
            };

            server
                .handle_request_shared_with_filter(req, profile, allow_tools)
                .await
        }
    }

    #[derive(Debug, Default)]
    struct AttachInfo {
        workspace: Option<PathBuf>,
        explicit_workspace: bool,
        profile: Option<ToolProfile>,
        allow_tools: Option<HashSet<String>>,
    }

    /// Load (or fetch from the registry) the backend for `workspace`, reusing the
    /// shared model. Returns the entry alongside the server so the caller holds
    /// an in-flight guard only for the duration of a single request.
    async fn get_or_load(engine: &Arc<Engine>, workspace: PathBuf) -> (Arc<McpServer>, Arc<WorkspaceEntry>) {
        let ws = normalize_workspace_path(workspace);
        let now = now_unix();
        let entry = {
            let mut registry = engine.registry.lock().await;
            let e = Arc::clone(
                registry
                    .entry(ws.clone())
                    .or_insert_with(|| Arc::new(WorkspaceEntry::new(now))),
            );
            e.in_flight.fetch_add(1, Ordering::SeqCst);
            e.last_used.store(now, Ordering::SeqCst);
            e
        };
        let server = Arc::clone(entry.slot.get_or_init(|| load_workspace(engine, ws)).await);
        (server, entry)
    }

    /// Drop workspaces that have had no requests for at least `ws_timeout`
    /// seconds and have zero in-flight requests. Their persisted state remains
    /// on disk and reloads transparently on the next request.
    async fn evict_idle_workspaces(engine: &Arc<Engine>, ws_timeout: u64, now: u64) -> usize {
        let mut evicted = Vec::new();
        {
            let mut registry = engine.registry.lock().await;
            registry.retain(|path, entry| {
                let busy = entry.in_flight.load(Ordering::SeqCst) > 0;
                let idle_secs = now.saturating_sub(entry.last_used.load(Ordering::SeqCst));
                if !busy && idle_secs >= ws_timeout {
                    evicted.push(path.clone());
                    false
                } else {
                    true
                }
            });
        }
        let count = evicted.len();
        for path in evicted {
            tracing::info!("Engine: evicted idle workspace {}", path.display());
        }
        count
    }

    async fn load_workspace(engine: &Arc<Engine>, ws: PathBuf) -> Arc<McpServer> {
        tracing::info!("Engine: loading workspace {}", ws.display());
        let mut server = McpServer::new(
            vec![ws],
            engine.cfg.exclude_dirs.clone(),
            engine.cfg.max_files,
            engine.cfg.embedding_model.clone(),
            engine.cfg.full_body_embedding,
        )
        .with_split_identifiers(engine.cfg.split_identifiers)
        .with_graph_only(engine.cfg.graph_only);
        if let Some(shared) = engine.wait_shared_engine().await {
            server.set_shared_engine(shared).await;
        }
        server.ensure_indexed().await;
        Arc::new(server)
    }

    /// First line of a connection: an attach frame selects the workspace and
    /// optional per-client tool filter. Returns `(attach, leftover_request_line)`.
    fn parse_attach(line: &str) -> (AttachInfo, Option<String>) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            if let Some(att) = v.get("cg_attach") {
                let workspace = att
                    .get("workspace")
                    .and_then(|w| w.as_str())
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from);
                let explicit_workspace = att
                    .get("explicit_workspace")
                    .and_then(|b| b.as_bool())
                    .unwrap_or(false);
                let profile = att
                    .get("profile")
                    .and_then(|p| p.as_str())
                    .filter(|s| !s.is_empty())
                    .map(ToolProfile::from_str_or_all);
                let allow_tools = att
                    .get("allow_tools")
                    .and_then(|a| a.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|item| item.as_str())
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect::<HashSet<String>>()
                    })
                    .filter(|set| !set.is_empty());
                return (
                    AttachInfo {
                        workspace,
                        explicit_workspace,
                        profile,
                        allow_tools,
                    },
                    None,
                );
            }
        }
        (AttachInfo::default(), Some(line.to_string()))
    }

    /// If `line` is an MCP `initialize` request containing valid directory
    /// `params.roots`, return the first valid root path.
    fn extract_init_root(line: &str) -> Option<PathBuf> {
        let req: crate::mcp::JsonRpcRequest = serde_json::from_str(line).ok()?;
        if req.method != "initialize" {
            return None;
        }
        let init_params: InitializeParams = req
            .params
            .and_then(|p| serde_json::from_value(p).ok())?;
        let roots = init_params.roots?;
        roots
            .iter()
            .filter_map(|r| parse_file_uri_or_path(&r.uri))
            .find(|p| p.is_absolute() && p.is_dir())
    }

    async fn handle_conn<S>(engine: Arc<Engine>, stream: S)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        serve_conn(&engine, stream).await;
    }

    async fn serve_conn<S>(engine: &Arc<Engine>, stream: S)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (read_half, mut write_half) = tokio::io::split(stream);
        let mut lines = BufReader::new(read_half).lines();

        // Line 1: attach frame (or directly a JSON-RPC request).
        let first = match lines.next_line().await {
            Ok(Some(l)) => l,
            _ => return,
        };
        let (attach, mut queued) = parse_attach(&first);

        // Peek the first real JSON-RPC line before loading the workspace so
        // `initialize.params.roots` can override an implicit CWD attach.
        if queued.is_none() {
            loop {
                match lines.next_line().await {
                    Ok(Some(l)) if l.trim().is_empty() => continue,
                    Ok(Some(l)) => {
                        queued = Some(l);
                        break;
                    }
                    Ok(None) | Err(_) => return,
                }
            }
        }

        let init_root = if !attach.explicit_workspace {
            queued.as_deref().and_then(extract_init_root)
        } else {
            None
        };

        let workspace = init_root
            .or(attach.workspace)
            .or_else(|| engine.cfg.seeds.first().cloned())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let workspace = normalize_workspace_path(workspace);

        // Do NOT hold `Arc<McpServer>` across idle reads — look up per request
        // so `evict_idle_workspaces` can actually drop and free idle graphs.
        loop {
            let line = match queued.take() {
                Some(l) => l,
                None => match lines.next_line().await {
                    Ok(Some(l)) => l,
                    Ok(None) | Err(_) => break,
                },
            };
            if line.trim().is_empty() {
                continue;
            }
            if line.trim() == r#"{"cg_eof":true}"# {
                break;
            }
            let req: crate::mcp::JsonRpcRequest = match serde_json::from_str(&line) {
                Ok(r) => r,
                Err(e) => {
                    tracing::debug!("Engine: skipping malformed JSON-RPC line: {e}");
                    continue;
                }
            };

            let req_now = now_unix();
            engine.in_flight.fetch_add(1, Ordering::SeqCst);
            engine.last_request_at.store(req_now, Ordering::SeqCst);
            let _eng_guard = AtomicCounterGuard {
                counter: &engine.in_flight,
                last_ts: Some(&engine.last_request_at),
            };

            let (server, entry) = get_or_load(engine, workspace.clone()).await;
            let _ws_guard = AtomicCounterGuard {
                counter: &entry.in_flight,
                last_ts: Some(&entry.last_used),
            };

            if let Some(resp) = server
                .handle_request_shared_with_filter(req, attach.profile, attach.allow_tools.as_ref())
                .await
            {
                match serde_json::to_vec(&resp) {
                    Ok(mut bytes) => {
                        bytes.push(b'\n');
                        if write_half.write_all(&bytes).await.is_err() {
                            break;
                        }
                        let _ = write_half.flush().await;
                    }
                    Err(e) => tracing::warn!("Engine: failed to serialize response: {e}"),
                }
            }
        }
    }

    enum EngineLock {
        /// This process is the engine for the socket. Released by the OS when
        /// the process exits, crashes included.
        Held(std::fs::File),
        /// Another live process already is.
        Contended,
        /// The lock file could not be opened or locked.
        Unavailable,
    }

    fn engine_lock_path(socket_path: &std::path::Path) -> PathBuf {
        #[cfg(windows)]
        {
            let raw = socket_path.to_string_lossy();
            if raw.to_ascii_lowercase().starts_with(r"\\.\pipe\") {
                let tail = raw.rsplit('\\').next().unwrap_or("engine");
                let home = std::env::var_os("HOME")
                    .or_else(|| std::env::var_os("USERPROFILE"))
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."));
                return home.join(".codegraph").join(format!("{tail}.lock"));
            }
        }
        let mut lock_path = socket_path.as_os_str().to_owned();
        lock_path.push(".lock");
        PathBuf::from(lock_path)
    }

    /// Take the exclusive lock, kept beside the socket, that marks this process
    /// as the engine for `socket_path`.
    fn acquire_engine_lock(socket_path: &std::path::Path) -> EngineLock {
        let lock_path = engine_lock_path(socket_path);
        if let Some(parent) = lock_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = match std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
        {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!("Engine: cannot open {}: {e}", lock_path.display());
                return EngineLock::Unavailable;
            }
        };
        match file.try_lock() {
            Ok(()) => EngineLock::Held(file),
            Err(std::fs::TryLockError::WouldBlock) => EngineLock::Contended,
            Err(std::fs::TryLockError::Error(e)) => {
                tracing::warn!("Engine: cannot lock {}: {e}", lock_path.display());
                EngineLock::Unavailable
            }
        }
    }

    #[cfg(unix)]
    async fn engine_is_live(socket_path: &std::path::Path) -> bool {
        tokio::net::UnixStream::connect(socket_path).await.is_ok()
    }

    #[cfg(windows)]
    async fn engine_is_live(socket_path: &std::path::Path) -> bool {
        use tokio::net::windows::named_pipe::ClientOptions;
        let pipe = windows_pipe_name(socket_path);
        match ClientOptions::new().open(&pipe) {
            Ok(_) => true,
            // ERROR_PIPE_BUSY (231): pipe exists and an engine is serving it.
            Err(e) if e.raw_os_error() == Some(231) => true,
            Err(_) => false,
        }
    }

    async fn load_shared_model(cfg: &EngineConfig) -> Option<Arc<VectorEngine>> {
        if cfg.graph_only {
            tracing::info!("Engine: graph-only — not loading an embedding model");
            return None;
        }
        let model = cfg.embedding_model.clone();
        tokio::task::spawn_blocking(move || {
            let mut sys = sysinfo::System::new();
            sys.refresh_memory();
            let avail = sys.available_memory();
            let gate = crate::memory::evaluate_memory_gate(
                avail,
                crate::memory::MODEL_MIN_FREE_BYTES,
                crate::memory::memory_check_bypassed(),
            );
            if let crate::memory::MemoryGate::Skip(avail) = gate {
                tracing::warn!(
                    "Engine: only {} MB available — skipping shared embedding model to avoid OOM; running graph-only. Set CODEGRAPH_SKIP_MEMORY_CHECK=1 to override.",
                    avail / 1_000_000
                );
                None
            } else {
                if gate == crate::memory::MemoryGate::ProceedDetectionFailed {
                    tracing::warn!(
                        "Engine: available memory read as 0 MB — treating as a detection failure (common on macOS, where reclaimable memory is not counted as free) and proceeding with the shared model load. Set CODEGRAPH_SKIP_MEMORY_CHECK=1 to always bypass this check."
                    );
                }
                match VectorEngine::from_backend(model_cache_dir(), &model) {
                    Ok(e) => {
                        tracing::info!("Engine: shared embedding model loaded");
                        Some(Arc::new(e))
                    }
                    Err(e) => {
                        tracing::warn!("Engine: model load failed ({e}); running graph-only");
                        None
                    }
                }
            }
        })
        .await
        .unwrap_or(None)
    }

    fn spawn_background_housekeeping(engine: &Arc<Engine>, enable_idle_exit: bool) {
        // Best-effort cleanup of dead git/Pane worktree indices on engine start.
        if !stale_prune_disabled() {
            let seeds_for_prune = engine.cfg.seeds.clone();
            tokio::task::spawn_blocking(move || {
                let db_path = match crate::memory::shared_graph_db_path() {
                    Ok(p) if p.exists() => p,
                    _ => return (0, 0),
                };
                let projects_dir = crate::memory::codegraph_home_dir()
                    .ok()
                    .map(|d| d.join("projects"));
                prune_dead_worktrees_in_db(&db_path, projects_dir.as_deref(), &seeds_for_prune)
            });
        }

        // Warm up the shared ONNX model + seed workspaces in the background so
        // listeners bind and respond to `initialize`/`tools/list` immediately.
        {
            let engine = Arc::clone(engine);
            tokio::spawn(async move {
                let _ = engine.wait_shared_engine().await;
                for ws in engine.cfg.seeds.clone() {
                    let (_server, entry) = get_or_load(&engine, ws).await;
                    entry.in_flight.fetch_sub(1, Ordering::SeqCst);
                }
            });
        }

        // Idle monitor: evict idle workspaces from RAM and (when enabled)
        // self-exit after `idle_timeout_secs` without any JSON-RPC request.
        {
            let engine = Arc::clone(engine);
            let timeout = idle_timeout_secs();
            let ws_timeout = workspace_idle_timeout_secs();
            let check = if enable_idle_exit {
                let base = if ws_timeout > 0 {
                    timeout.min(ws_timeout)
                } else {
                    timeout
                };
                (base / 2).clamp(2, 30)
            } else if ws_timeout > 0 {
                (ws_timeout / 2).clamp(2, 30)
            } else {
                return;
            };
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(check)).await;
                    let now = now_unix();
                    if ws_timeout > 0 {
                        let _ = evict_idle_workspaces(&engine, ws_timeout, now).await;
                    }
                    if enable_idle_exit && engine.in_flight.load(Ordering::SeqCst) == 0 {
                        let last = engine.last_request_at.load(Ordering::SeqCst);
                        if now.saturating_sub(last) >= timeout {
                            tracing::info!(
                                "Engine: idle {timeout}s with no requests — shutting down"
                            );
                            crate::crash_phase::clear();
                            #[cfg(unix)]
                            let _ = std::fs::remove_file(&engine.cfg.socket_path);
                            std::process::exit(0);
                        }
                    }
                }
            });
        }
    }

    pub(crate) fn new_engine_for_http(cfg: EngineConfig) -> Arc<Engine> {
        let engine = Arc::new(Engine {
            cfg,
            registry: Arc::new(Mutex::new(HashMap::new())),
            shared_engine: Arc::new(tokio::sync::OnceCell::new()),
            in_flight: AtomicUsize::new(0),
            last_request_at: AtomicU64::new(now_unix()),
        });
        spawn_background_housekeeping(&engine, false);
        engine
    }

    async fn run_socket_accept_loop(engine: Arc<Engine>, socket_path: PathBuf) -> Result<(), String> {
        #[cfg(unix)]
        {
            use tokio::net::UnixListener;
            let _ = std::fs::remove_file(&socket_path);
            if let Some(parent) = socket_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let listener = UnixListener::bind(&socket_path)
                .map_err(|e| format!("Failed to bind {}: {e}", socket_path.display()))?;
            tracing::info!("Engine listening on {}", socket_path.display());

            loop {
                let (stream, _) = listener
                    .accept()
                    .await
                    .map_err(|e| format!("accept failed: {e}"))?;
                let engine = Arc::clone(&engine);
                tokio::spawn(handle_conn(engine, stream));
            }
        }

        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ServerOptions;
            let pipe_name = windows_pipe_name(&socket_path);
            let mut server = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&pipe_name)
                .map_err(|e| format!("Failed to create named pipe {pipe_name}: {e}"))?;
            tracing::info!("Engine listening on {pipe_name}");

            loop {
                server
                    .connect()
                    .await
                    .map_err(|e| format!("named pipe connect failed: {e}"))?;
                let next = ServerOptions::new()
                    .create(&pipe_name)
                    .map_err(|e| format!("Failed to create next named pipe instance: {e}"))?;
                let connected = std::mem::replace(&mut server, next);
                let engine = Arc::clone(&engine);
                tokio::spawn(handle_conn(engine, connected));
            }
        }
    }

    pub async fn serve(cfg: EngineConfig) -> Result<(), String> {
        // Held for the life of the engine so two concurrent auto-spawns don't
        // both load the ONNX model and fight over the endpoint.
        let _engine_lock = match acquire_engine_lock(&cfg.socket_path) {
            EngineLock::Held(lock) => Some(lock),
            EngineLock::Contended => {
                tracing::info!("Engine: another instance owns this endpoint — exiting");
                crate::crash_phase::clear();
                return Ok(());
            }
            EngineLock::Unavailable => None,
        };

        if engine_is_live(&cfg.socket_path).await {
            tracing::info!("Engine: another instance is already live — exiting");
            crate::crash_phase::clear();
            return Ok(());
        }

        let socket_path = cfg.socket_path.clone();
        let engine = Arc::new(Engine {
            cfg,
            registry: Arc::new(Mutex::new(HashMap::new())),
            shared_engine: Arc::new(tokio::sync::OnceCell::new()),
            in_flight: AtomicUsize::new(0),
            last_request_at: AtomicU64::new(now_unix()),
        });
        spawn_background_housekeeping(&engine, true);
        crate::crash_phase::mark("serving");

        run_socket_accept_loop(engine, socket_path).await
    }

    /// Run the resident engine over Streamable HTTP (no engine idle-exit;
    /// workspace RAM eviction via `CODEGRAPH_WORKSPACE_IDLE_SECS` remains active).
    /// Binds the TCP listener before loading the embedding model so duplicate
    /// launches exit cleanly on `AddrInUse` and clients can connect immediately.
    pub async fn serve_http(
        cfg: EngineConfig,
        http_cfg: crate::mcp::http::HttpConfig,
        also_serve_socket: bool,
    ) -> Result<(), String> {
        let listener = match tokio::net::TcpListener::bind(&http_cfg.bind_addr).await {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                tracing::info!(
                    "HTTP engine: {} already in use — another instance is running; exiting",
                    http_cfg.bind_addr
                );
                crate::crash_phase::clear();
                return Ok(());
            }
            Err(e) => {
                return Err(format!(
                    "Failed to bind HTTP listener {}: {e}",
                    http_cfg.bind_addr
                ));
            }
        };

        let socket_path = cfg.socket_path.clone();
        let engine = new_engine_for_http(cfg);
        crate::crash_phase::mark("serving");

        let _socket_lock = if also_serve_socket {
            match acquire_engine_lock(&socket_path) {
                EngineLock::Held(lock) => {
                    let eng = Arc::clone(&engine);
                    let sock = socket_path.clone();
                    tokio::spawn(async move {
                        if let Err(e) = run_socket_accept_loop(eng, sock).await {
                            tracing::warn!("Socket listener stopped: {e}");
                        }
                    });
                    Some(lock)
                }
                EngineLock::Contended => {
                    tracing::info!(
                        "Socket endpoint {} already owned by another engine; serving HTTP only",
                        socket_path.display()
                    );
                    None
                }
                EngineLock::Unavailable => None,
            }
        } else {
            None
        };

        crate::mcp::http::serve_listener(listener, engine, http_cfg).await
    }

    /// Spawn a detached engine for `socket_path` using this binary, so the engine
    /// outlives the shim. Best-effort; the caller retries the connect.
    fn spawn_engine(socket_path: &std::path::Path, engine_args: &[std::ffi::OsString]) {
        let exe = match std::env::current_exe() {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!("Engine auto-spawn: cannot resolve current exe: {e}");
                return;
            }
        };
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--serve")
            .arg("--socket")
            .arg(socket_path)
            .args(engine_args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
        }
        match cmd.spawn() {
            Ok(_) => tracing::info!(
                "Engine auto-spawn: started engine for {}",
                socket_path.display()
            ),
            Err(e) => tracing::warn!("Engine auto-spawn failed: {e}"),
        }
    }

    #[cfg(unix)]
    async fn connect_stream(
        socket_path: &std::path::Path,
        engine_args: &[std::ffi::OsString],
    ) -> Result<tokio::net::UnixStream, String> {
        use tokio::net::UnixStream;
        match UnixStream::connect(socket_path).await {
            Ok(s) => Ok(s),
            Err(_) => {
                spawn_engine(socket_path, engine_args);
                for _ in 0..60 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    if let Ok(s) = UnixStream::connect(socket_path).await {
                        return Ok(s);
                    }
                }
                Err(format!(
                    "engine did not come up at {} within 30s",
                    socket_path.display()
                ))
            }
        }
    }

    #[cfg(windows)]
    async fn connect_stream(
        socket_path: &std::path::Path,
        engine_args: &[std::ffi::OsString],
    ) -> Result<tokio::net::windows::named_pipe::NamedPipeClient, String> {
        use tokio::net::windows::named_pipe::ClientOptions;
        let pipe_name = windows_pipe_name(socket_path);
        const ERROR_PIPE_BUSY: i32 = 231;

        let try_open = |pipe: &str| ClientOptions::new().open(pipe);

        // Quick initial attempt (handles busy pipe without spawning a duplicate engine).
        let mut spawned = false;
        for attempt in 0..120 {
            match try_open(&pipe_name) {
                Ok(client) => return Ok(client),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(_) => {
                    if !spawned {
                        spawn_engine(socket_path, engine_args);
                        spawned = true;
                    }
                    if attempt >= 60 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
        Err(format!(
            "engine did not come up at {pipe_name} within 30s"
        ))
    }

    fn build_attach_frame(ws: &std::path::Path, opts: &ConnectOptions) -> String {
        let mut attach_obj = serde_json::Map::new();
        attach_obj.insert(
            "workspace".to_string(),
            serde_json::Value::String(ws.to_string_lossy().into_owned()),
        );
        if opts.explicit_workspace {
            attach_obj.insert("explicit_workspace".to_string(), serde_json::Value::Bool(true));
        }
        if let Some(profile) = opts.profile.as_deref().filter(|s| !s.is_empty()) {
            attach_obj.insert(
                "profile".to_string(),
                serde_json::Value::String(profile.to_string()),
            );
        }
        if !opts.allow_tools.is_empty() {
            attach_obj.insert(
                "allow_tools".to_string(),
                serde_json::Value::Array(
                    opts.allow_tools
                        .iter()
                        .cloned()
                        .map(serde_json::Value::String)
                        .collect(),
                ),
            );
        }
        format!(
            "{}\n",
            serde_json::json!({ "cg_attach": serde_json::Value::Object(attach_obj) })
        )
    }

    fn jsonrpc_method_and_id(line: &str) -> (Option<String>, Option<serde_json::Value>) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            return (None, None);
        };
        let method = v.get("method").and_then(|m| m.as_str()).map(String::from);
        let id = v.get("id").cloned();
        (method, id)
    }

    fn response_matches_id(line: &str, expected: &serde_json::Value) -> bool {
        serde_json::from_str::<serde_json::Value>(line)
            .ok()
            .and_then(|v| v.get("id").cloned())
            .as_ref()
            == Some(expected)
    }

    enum StdinMsg {
        Line(String),
        Eof,
    }

    /// `engine_args` are the engine-level settings an auto-spawned engine should
    /// start with. They only take effect when this call is the one that starts
    /// the engine: one already running keeps the settings it was started with.
    ///
    /// Lazily reconnects (and respawns `--serve`) if the engine exits on idle
    /// while the client's stdin stays open, replaying `cg_attach`, `initialize`,
    /// and `notifications/initialized` transparently.
    pub async fn connect(
        socket_path: &std::path::Path,
        workspace: PathBuf,
        engine_args: &[std::ffi::OsString],
        opts: ConnectOptions,
    ) -> Result<(), String> {
        let ws = normalize_workspace_path(workspace);
        let attach = build_attach_frame(&ws, &opts);

        let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::channel::<StdinMsg>(64);
        tokio::spawn(async move {
            let mut lines = BufReader::new(tokio::io::stdin()).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        if stdin_tx.send(StdinMsg::Line(line)).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) | Err(_) => {
                        let _ = stdin_tx.send(StdinMsg::Eof).await;
                        break;
                    }
                }
            }
        });

        let mut stdout = tokio::io::stdout();
        let mut cached_init: Option<(String, Option<serde_json::Value>)> = None;
        let mut cached_initialized: Option<String> = None;

        #[cfg(unix)]
        type ConnStream = tokio::net::UnixStream;
        #[cfg(windows)]
        type ConnStream = tokio::net::windows::named_pipe::NamedPipeClient;

        async fn open_and_attach(
            socket_path: &std::path::Path,
            engine_args: &[std::ffi::OsString],
            attach: &str,
            replay_init: Option<&(String, Option<serde_json::Value>)>,
            replay_initialized: Option<&str>,
        ) -> Result<
            (
                tokio::io::Lines<BufReader<tokio::io::ReadHalf<ConnStream>>>,
                tokio::io::WriteHalf<ConnStream>,
            ),
            String,
        > {
            let stream = connect_stream(socket_path, engine_args).await?;
            let (sock_read, mut sock_write) = tokio::io::split(stream);
            sock_write
                .write_all(attach.as_bytes())
                .await
                .map_err(|_| "failed to send attach frame".to_string())?;
            sock_write
                .flush()
                .await
                .map_err(|_| "failed to flush attach frame".to_string())?;
            let mut sock_lines = BufReader::new(sock_read).lines();

            if let Some((init_line, init_id)) = replay_init {
                sock_write
                    .write_all(init_line.as_bytes())
                    .await
                    .map_err(|_| "failed to replay initialize".to_string())?;
                sock_write
                    .write_all(b"\n")
                    .await
                    .map_err(|_| "failed to replay initialize newline".to_string())?;
                sock_write
                    .flush()
                    .await
                    .map_err(|_| "failed to flush replayed initialize".to_string())?;
                if let Some(expected_id) = init_id {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                    loop {
                        match tokio::time::timeout_at(deadline, sock_lines.next_line()).await {
                            Ok(Ok(Some(resp))) if response_matches_id(&resp, expected_id) => break,
                            Ok(Ok(Some(_))) => continue,
                            _ => return Err("failed to receive replayed initialize response".to_string()),
                        }
                    }
                }
            }
            if let Some(initialized_line) = replay_initialized {
                let _ = sock_write.write_all(initialized_line.as_bytes()).await;
                let _ = sock_write.write_all(b"\n").await;
                let _ = sock_write.flush().await;
            }
            Ok((sock_lines, sock_write))
        }

        // Open eagerly on startup so `--connect` confirms the engine comes up.
        let mut conn = Some(
            open_and_attach(socket_path, engine_args, &attach, None, None).await?,
        );

        loop {
            if let Some((ref mut sock_lines, ref mut sock_write)) = conn {
                tokio::select! {
                    msg = stdin_rx.recv() => {
                        match msg {
                            Some(StdinMsg::Line(line)) => {
                                if line.trim().is_empty() {
                                    continue;
                                }
                                let (method, id) = jsonrpc_method_and_id(&line);
                                let is_init = method.as_deref() == Some("initialize");
                                let is_initialized = method.as_deref() == Some("notifications/initialized");
                                if is_init {
                                    cached_init = Some((line.clone(), id));
                                } else if is_initialized {
                                    cached_initialized = Some(line.clone());
                                }
                                let write_ok = sock_write.write_all(line.as_bytes()).await.is_ok()
                                    && sock_write.write_all(b"\n").await.is_ok()
                                    && sock_write.flush().await.is_ok();
                                if !write_ok {
                                    // Engine likely idle-exited right as the client wrote;
                                    // reconnect once and replay the session handshake.
                                    let replay_init = if is_init { None } else { cached_init.as_ref() };
                                    let replay_inited = if is_init || is_initialized {
                                        None
                                    } else {
                                        cached_initialized.as_deref()
                                    };
                                    let mut new_conn = open_and_attach(
                                        socket_path,
                                        engine_args,
                                        &attach,
                                        replay_init,
                                        replay_inited,
                                    ).await?;
                                    new_conn.1.write_all(line.as_bytes()).await.map_err(|e| e.to_string())?;
                                    new_conn.1.write_all(b"\n").await.map_err(|e| e.to_string())?;
                                    new_conn.1.flush().await.map_err(|e| e.to_string())?;
                                    conn = Some(new_conn);
                                }
                            }
                            Some(StdinMsg::Eof) | None => {
                                let _ = sock_write.write_all(b"{\"cg_eof\":true}\n").await;
                                let _ = sock_write.flush().await;
                                while let Ok(Some(resp)) = sock_lines.next_line().await {
                                    if stdout.write_all(resp.as_bytes()).await.is_err()
                                        || stdout.write_all(b"\n").await.is_err()
                                    {
                                        break;
                                    }
                                    let _ = stdout.flush().await;
                                }
                                return Ok(());
                            }
                        }
                    }
                    resp = sock_lines.next_line() => {
                        match resp {
                            Ok(Some(line)) => {
                                if stdout.write_all(line.as_bytes()).await.is_err()
                                    || stdout.write_all(b"\n").await.is_err()
                                {
                                    return Ok(());
                                }
                                let _ = stdout.flush().await;
                            }
                            Ok(None) | Err(_) => {
                                // Engine exited (e.g., idle timeout). Stay asleep
                                // with zero engine RAM until the next client line.
                                tracing::debug!("Engine disconnected; will reconnect on next request");
                                conn = None;
                            }
                        }
                    }
                }
            } else {
                match stdin_rx.recv().await {
                    Some(StdinMsg::Line(line)) => {
                        if line.trim().is_empty() {
                            continue;
                        }
                        let (method, id) = jsonrpc_method_and_id(&line);
                        let is_init = method.as_deref() == Some("initialize");
                        let is_initialized = method.as_deref() == Some("notifications/initialized");
                        if is_init {
                            cached_init = Some((line.clone(), id));
                        } else if is_initialized {
                            cached_initialized = Some(line.clone());
                        }
                        let replay_init = if is_init { None } else { cached_init.as_ref() };
                        let replay_inited = if is_init || is_initialized {
                            None
                        } else {
                            cached_initialized.as_deref()
                        };
                        let mut new_conn = open_and_attach(
                            socket_path,
                            engine_args,
                            &attach,
                            replay_init,
                            replay_inited,
                        )
                        .await?;
                        new_conn
                            .1
                            .write_all(line.as_bytes())
                            .await
                            .map_err(|e| e.to_string())?;
                        new_conn
                            .1
                            .write_all(b"\n")
                            .await
                            .map_err(|e| e.to_string())?;
                        new_conn.1.flush().await.map_err(|e| e.to_string())?;
                        conn = Some(new_conn);
                    }
                    Some(StdinMsg::Eof) | None => return Ok(()),
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn only_one_engine_may_own_a_socket() {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("cg-engine.sock");

            let first = acquire_engine_lock(&socket);
            assert!(
                matches!(first, EngineLock::Held(_)),
                "first engine takes the lock"
            );
            assert!(
                matches!(acquire_engine_lock(&socket), EngineLock::Contended),
                "a second engine must back off before loading anything"
            );

            drop(first);
            assert!(matches!(acquire_engine_lock(&socket), EngineLock::Held(_)));
        }

        #[test]
        fn windows_pipe_name_is_deterministic_and_preserves_explicit_pipes() {
            let p1 = windows_pipe_name(std::path::Path::new(r"C:\Users\me\.codegraph\cg-engine.sock"));
            let p2 = windows_pipe_name(std::path::Path::new(r"c:/users/me/.codegraph/cg-engine.sock"));
            assert_eq!(p1, p2);
            assert!(p1.starts_with(r"\\.\pipe\codegraph-cg-engine-"));

            let p3 = windows_pipe_name(std::path::Path::new(r"C:\temp\other.sock"));
            assert_ne!(p1, p3);

            assert_eq!(
                windows_pipe_name(std::path::Path::new(r"\\.\pipe\my-custom-pipe")),
                r"\\.\pipe\my-custom-pipe"
            );
        }

        #[test]
        fn parse_attach_reads_workspace_and_filters() {
            let frame = serde_json::json!({
                "cg_attach": {
                    "workspace": r"C:\go\repo",
                    "explicit_workspace": true,
                    "profile": "core",
                    "allow_tools": ["codegraph_symbol_search", "codegraph_get_callers"]
                }
            })
            .to_string();
            let (att, leftover) = parse_attach(&frame);
            assert!(leftover.is_none());
            assert_eq!(att.workspace, Some(PathBuf::from(r"C:\go\repo")));
            assert!(att.explicit_workspace);
            assert_eq!(att.profile, Some(ToolProfile::Core));
            let allow = att.allow_tools.unwrap();
            assert_eq!(allow.len(), 2);
            assert!(allow.contains("codegraph_symbol_search"));
        }

        #[test]
        fn extract_init_root_parses_existing_directory_uri() {
            let dir = tempfile::tempdir().unwrap();
            let uri = tower_lsp::lsp_types::Url::from_file_path(dir.path())
                .unwrap()
                .to_string();
            let init = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "roots": [{"uri": uri}]
                }
            })
            .to_string();
            let got = extract_init_root(&init).expect("should resolve tempdir root");
            assert_eq!(
                got.canonicalize().unwrap(),
                dir.path().canonicalize().unwrap()
            );
        }

        #[test]
        fn prune_dead_worktrees_removes_only_missing_worktrees_and_ephemeral() {
            use codegraph::{RocksDBBackend, StorageBackend};

            let tmp = tempfile::tempdir().unwrap();
            let db_path = tmp.path().join("graph.db");
            let projects_dir = tmp.path().join("projects");
            std::fs::create_dir_all(&projects_dir).unwrap();

            let live_wt = tmp.path().join("worktrees").join("live-branch");
            std::fs::create_dir_all(&live_wt).unwrap();
            let dead_wt = tmp.path().join("worktrees").join("dead-branch");
            let dead_pane = tmp.path().join(".pane").join("dead-pane");
            let dead_regular = tmp.path().join("moved-regular-repo");
            let dead_ephemeral = tmp.path().join("codegraph-harness-abc");
            let seeded_dead = tmp.path().join("worktrees").join("seeded-branch");

            {
                let mut rocks = RocksDBBackend::open(&db_path).unwrap();
                let entries = [
                    ("live-wt-1111", live_wt.as_path()),
                    ("dead-wt-2222", dead_wt.as_path()),
                    ("dead-pane-3333", dead_pane.as_path()),
                    ("regular-4444", dead_regular.as_path()),
                    ("codegraph-harness-5555", dead_ephemeral.as_path()),
                    ("seeded-wt-6666", seeded_dead.as_path()),
                ];
                for (slug, ws) in entries {
                    let reg = serde_json::json!({ "workspace": ws.to_string_lossy() });
                    rocks
                        .put(format!("_registry:{slug}").as_bytes(), reg.to_string().as_bytes())
                        .unwrap();
                    rocks
                        .put(format!("{slug}:node:1").as_bytes(), b"v")
                        .unwrap();
                    std::fs::create_dir_all(projects_dir.join(slug)).unwrap();
                }
                rocks.flush().unwrap();
            }

            let (pruned_slugs, pruned_keys) =
                prune_dead_worktrees_in_db(&db_path, Some(&projects_dir), &[seeded_dead.clone()]);
            assert_eq!(pruned_slugs, 3); // dead-wt, dead-pane, codegraph-harness
            assert_eq!(pruned_keys, 6); // 3 * (node:1 + _registry)

            let rocks = RocksDBBackend::open(&db_path).unwrap();
            assert!(rocks.get(b"_registry:live-wt-1111").unwrap().is_some());
            assert!(rocks.get(b"_registry:regular-4444").unwrap().is_some());
            assert!(rocks.get(b"_registry:seeded-wt-6666").unwrap().is_some());
            assert!(rocks.get(b"_registry:dead-wt-2222").unwrap().is_none());
            assert!(rocks.get(b"dead-wt-2222:node:1").unwrap().is_none());
            assert!(rocks.get(b"_registry:dead-pane-3333").unwrap().is_none());
            assert!(rocks.get(b"_registry:codegraph-harness-5555").unwrap().is_none());

            assert!(projects_dir.join("live-wt-1111").exists());
            assert!(projects_dir.join("regular-4444").exists());
            assert!(projects_dir.join("seeded-wt-6666").exists());
            assert!(!projects_dir.join("dead-wt-2222").exists());
            assert!(!projects_dir.join("dead-pane-3333").exists());
            assert!(!projects_dir.join("codegraph-harness-5555").exists());
        }

        #[test]
        fn prune_dead_worktrees_uses_git_metadata_and_ancestor_ignore() {
            let tmp = tempfile::tempdir().unwrap();
            let main_repo = tmp.path().join("main-repo");
            let main_git = main_repo.join(".git");
            std::fs::create_dir_all(&main_git).unwrap();
            std::fs::write(main_repo.join(".gitignore"), ".wt/\n").unwrap();

            // 1. Custom-named worktree with exact registry metadata + live git_common_dir -> pruned
            let custom_wt = tmp.path().join("sibling-hotfix");
            assert!(is_dead_worktree_slug(
                "sibling-hotfix-1111",
                &custom_wt.to_string_lossy(),
                Some(true),
                Some(&main_git.to_string_lossy()),
                &[],
            ));

            // 2. Worktree metadata pointing to missing git_common_dir -> kept (unmounted/deleted main repo)
            let missing_git = tmp.path().join("gone-repo").join(".git");
            assert!(!is_dead_worktree_slug(
                "sibling-hotfix-2222",
                &custom_wt.to_string_lossy(),
                Some(true),
                Some(&missing_git.to_string_lossy()),
                &[],
            ));

            // 3. Explicit non-worktree regular repo -> kept even when missing
            assert!(!is_dead_worktree_slug(
                "moved-app-3333",
                &custom_wt.to_string_lossy(),
                Some(false),
                Some(&main_git.to_string_lossy()),
                &[],
            ));

            // 4. Legacy entry inside ancestor .gitignore folder (`.wt/feat`) -> pruned without hardcoding
            let ignored_wt = main_repo.join(".wt").join("feat");
            assert!(is_dead_worktree_slug(
                "feat-4444",
                &ignored_wt.to_string_lossy(),
                None,
                None,
                &[],
            ));

            // 5. Legacy deleted tracked subfolder inside live repo (NOT ignored) -> kept
            let tracked_sub = main_repo.join("services").join("old-svc");
            assert!(!is_dead_worktree_slug(
                "old-svc-5555",
                &tracked_sub.to_string_lossy(),
                None,
                None,
                &[],
            ));
        }

        #[tokio::test]
        async fn evict_idle_workspaces_drops_only_idle_entries() {
            let dir = tempfile::tempdir().unwrap();
            let engine = Arc::new(Engine {
                cfg: EngineConfig {
                    socket_path: dir.path().join("cg.sock"),
                    embedding_model: EmbeddingBackend::default(),
                    exclude_dirs: vec![],
                    max_files: 10,
                    full_body_embedding: false,
                    split_identifiers: false,
                    graph_only: true,
                    seeds: vec![],
                },
                registry: Arc::new(Mutex::new(HashMap::new())),
                shared_engine: Arc::new(tokio::sync::OnceCell::new_with(None)),
                in_flight: AtomicUsize::new(0),
                last_request_at: AtomicU64::new(1000),
            });

            let idle_entry = Arc::new(WorkspaceEntry::new(100));
            let fresh_entry = Arc::new(WorkspaceEntry::new(950));
            let busy_entry = Arc::new(WorkspaceEntry::new(100));
            busy_entry.in_flight.fetch_add(1, Ordering::SeqCst);

            {
                let mut reg = engine.registry.lock().await;
                reg.insert(PathBuf::from("idle"), idle_entry);
                reg.insert(PathBuf::from("fresh"), fresh_entry);
                reg.insert(PathBuf::from("busy"), busy_entry);
            }

            let count = evict_idle_workspaces(&engine, 300, 1000).await;
            assert_eq!(count, 1);
            let reg = engine.registry.lock().await;
            assert!(!reg.contains_key(std::path::Path::new("idle")));
            assert!(reg.contains_key(std::path::Path::new("fresh")));
            assert!(reg.contains_key(std::path::Path::new("busy")));
        }

        #[test]
        fn prune_stale_dry_run_reports_without_deleting() {
            use codegraph::{RocksDBBackend, StorageBackend};

            let tmp = tempfile::tempdir().unwrap();
            let db_path = tmp.path().join("graph.db");
            let projects_dir = tmp.path().join("projects");
            std::fs::create_dir_all(&projects_dir).unwrap();

            let live_ws = tmp.path().join("live-repo");
            std::fs::create_dir_all(&live_ws).unwrap();
            let dead_wt = tmp.path().join("worktrees").join("dead-wt");
            let missing_repo = tmp.path().join("missing-repo");

            {
                let mut rocks = RocksDBBackend::open(&db_path).unwrap();
                for (slug, ws, is_wt) in [
                    ("live-1111", live_ws.as_path(), false),
                    ("dead-wt-2222", dead_wt.as_path(), true),
                    ("missing-3333", missing_repo.as_path(), false),
                ] {
                    let reg = serde_json::json!({
                        "workspace": ws.to_string_lossy(),
                        "is_worktree": is_wt,
                    });
                    rocks
                        .put(format!("_registry:{slug}").as_bytes(), reg.to_string().as_bytes())
                        .unwrap();
                    rocks
                        .put(format!("{slug}:node:1").as_bytes(), b"v")
                        .unwrap();
                    rocks
                        .put(format!("{slug}:node:2").as_bytes(), b"v")
                        .unwrap();
                    std::fs::create_dir_all(projects_dir.join(slug)).unwrap();
                }
                rocks.flush().unwrap();
            }

            let report = prune_stale_indexes_in_db(
                &db_path,
                Some(&projects_dir),
                &PruneOptions {
                    dry_run: true,
                    include_missing_repos: false,
                    include_with_memory: false,
                    active_seeds: vec![],
                    slug_filter: None,
                },
            );
            assert!(report.dry_run);
            assert_eq!(report.pruned_slugs, 0);
            assert_eq!(report.pruned_keys, 0);
            assert_eq!(report.kept_count, 2);
            assert!(report.errors.is_empty());

            let by_slug: HashMap<&str, &PruneEntry> = report
                .entries
                .iter()
                .map(|e| (e.slug.as_str(), e))
                .collect();
            let wt = by_slug["dead-wt-2222"];
            assert_eq!(wt.action, "would_prune");
            assert!(!wt.exists);
            assert_eq!(wt.is_worktree, Some(true));
            assert!(wt.has_registry);
            assert!(!wt.has_memory);
            assert_eq!(wt.key_count, 3);
            assert_eq!(by_slug["live-1111"].action, "keep");
            assert_eq!(by_slug["missing-3333"].action, "keep");

            // Verify zero mutations in RocksDB or on disk.
            let rocks = RocksDBBackend::open(&db_path).unwrap();
            assert!(rocks.get(b"_registry:dead-wt-2222").unwrap().is_some());
            assert!(rocks.get(b"dead-wt-2222:node:1").unwrap().is_some());
            assert!(projects_dir.join("dead-wt-2222").exists());
        }

        #[test]
        fn prune_stale_protects_non_empty_memory_unless_requested() {
            use codegraph::{RocksDBBackend, StorageBackend};

            let tmp = tempfile::tempdir().unwrap();
            let db_path = tmp.path().join("graph.db");
            let projects_dir = tmp.path().join("projects");
            let dead_wt = tmp.path().join("worktrees").join("dead-with-mem");
            let mem_dir = projects_dir.join("dead-mem-1111").join("memory");
            std::fs::create_dir_all(&mem_dir).unwrap();
            std::fs::write(mem_dir.join("notes.json"), "{}").unwrap();

            {
                let mut rocks = RocksDBBackend::open(&db_path).unwrap();
                let reg = serde_json::json!({
                    "workspace": dead_wt.to_string_lossy(),
                    "is_worktree": true,
                });
                rocks
                    .put(b"_registry:dead-mem-1111", reg.to_string().as_bytes())
                    .unwrap();
                rocks.put(b"dead-mem-1111:node:1", b"v").unwrap();
                rocks.flush().unwrap();
            }

            let kept = prune_stale_indexes_in_db(
                &db_path,
                Some(&projects_dir),
                &PruneOptions {
                    dry_run: false,
                    include_missing_repos: false,
                    include_with_memory: false,
                    active_seeds: vec![],
                    slug_filter: None,
                },
            );
            assert_eq!(kept.pruned_slugs, 0);
            assert_eq!(kept.kept_count, 1);
            assert!(kept.entries[0].has_memory);
            assert_eq!(kept.entries[0].action, "keep");
            assert!(projects_dir.join("dead-mem-1111").exists());

            let pruned = prune_stale_indexes_in_db(
                &db_path,
                Some(&projects_dir),
                &PruneOptions {
                    dry_run: false,
                    include_missing_repos: false,
                    include_with_memory: true,
                    active_seeds: vec![],
                    slug_filter: None,
                },
            );
            assert_eq!(pruned.pruned_slugs, 1);
            assert_eq!(pruned.pruned_keys, 2);
            assert!(pruned.errors.is_empty());
            assert!(!projects_dir.join("dead-mem-1111").exists());
            let rocks = RocksDBBackend::open(&db_path).unwrap();
            assert!(rocks.get(b"_registry:dead-mem-1111").unwrap().is_none());
        }

        #[test]
        fn prune_stale_include_missing_repos_respects_live_and_active_seeds() {
            use codegraph::{RocksDBBackend, StorageBackend};

            let tmp = tempfile::tempdir().unwrap();
            let db_path = tmp.path().join("graph.db");
            let projects_dir = tmp.path().join("projects");
            std::fs::create_dir_all(&projects_dir).unwrap();

            let live_ws = tmp.path().join("live-repo");
            std::fs::create_dir_all(&live_ws).unwrap();
            let missing_repo = tmp.path().join("moved-repo");
            let active_missing = tmp.path().join("active-missing-repo");

            {
                let mut rocks = RocksDBBackend::open(&db_path).unwrap();
                for (slug, ws) in [
                    ("live-1111", live_ws.as_path()),
                    ("missing-2222", missing_repo.as_path()),
                    ("active-3333", active_missing.as_path()),
                ] {
                    let reg = serde_json::json!({
                        "workspace": ws.to_string_lossy(),
                        "is_worktree": false,
                    });
                    rocks
                        .put(format!("_registry:{slug}").as_bytes(), reg.to_string().as_bytes())
                        .unwrap();
                    rocks
                        .put(format!("{slug}:node:1").as_bytes(), b"v")
                        .unwrap();
                    std::fs::create_dir_all(projects_dir.join(slug)).unwrap();
                }
                rocks.flush().unwrap();
            }

            let report = prune_stale_indexes_in_db(
                &db_path,
                Some(&projects_dir),
                &PruneOptions {
                    dry_run: false,
                    include_missing_repos: true,
                    include_with_memory: false,
                    active_seeds: vec![active_missing.clone()],
                    slug_filter: None,
                },
            );
            assert_eq!(report.pruned_slugs, 1);
            assert_eq!(report.pruned_keys, 2);
            assert_eq!(report.kept_count, 2);
            assert!(report.errors.is_empty());

            let rocks = RocksDBBackend::open(&db_path).unwrap();
            assert!(rocks.get(b"_registry:live-1111").unwrap().is_some());
            assert!(rocks.get(b"_registry:active-3333").unwrap().is_some());
            assert!(rocks.get(b"_registry:missing-2222").unwrap().is_none());
            assert!(!projects_dir.join("missing-2222").exists());
        }

        #[test]
        fn prune_stale_slug_filter_orphans_and_unsafe_slugs() {
            use codegraph::{RocksDBBackend, StorageBackend};

            let tmp = tempfile::tempdir().unwrap();
            let db_path = tmp.path().join("graph.db");
            let projects_dir = tmp.path().join("projects");
            std::fs::create_dir_all(&projects_dir).unwrap();

            let wt_a = tmp.path().join("worktrees").join("wt-a");
            let wt_b = tmp.path().join("worktrees").join("wt-b");
            let orphan_ws = tmp.path().join("orphan-repo");
            let orphan_dir = projects_dir.join("orphan-9999");
            std::fs::create_dir_all(&orphan_dir).unwrap();
            let mut state = serde_json::Map::new();
            state.insert(
                orphan_ws.join("src").join("lib.rs").to_string_lossy().into_owned(),
                serde_json::json!(123u64),
            );
            state.insert(
                orphan_ws.join("src").join("main.rs").to_string_lossy().into_owned(),
                serde_json::json!(456u64),
            );
            std::fs::write(
                orphan_dir.join("index_state.json"),
                serde_json::Value::Object(state).to_string(),
            )
            .unwrap();

            {
                let mut rocks = RocksDBBackend::open(&db_path).unwrap();
                for (slug, ws) in [("wt-a-1111", wt_a.as_path()), ("wt-b-2222", wt_b.as_path())] {
                    let reg = serde_json::json!({
                        "workspace": ws.to_string_lossy(),
                        "is_worktree": true,
                    });
                    rocks
                        .put(format!("_registry:{slug}").as_bytes(), reg.to_string().as_bytes())
                        .unwrap();
                    rocks
                        .put(format!("{slug}:node:1").as_bytes(), b"v")
                        .unwrap();
                    std::fs::create_dir_all(projects_dir.join(slug)).unwrap();
                }
                rocks.flush().unwrap();
            }

            // Orphaned dir without explicit slug confirmation is kept in dry-run and real run.
            let unconfirmed = prune_stale_indexes_in_db(
                &db_path,
                Some(&projects_dir),
                &PruneOptions {
                    dry_run: false,
                    include_missing_repos: true,
                    include_with_memory: false,
                    active_seeds: vec![],
                    slug_filter: None,
                },
            );
            assert!(orphan_dir.exists());
            let orphan_entry = unconfirmed
                .entries
                .iter()
                .find(|e| e.slug == "orphan-9999")
                .expect("orphan reported");
            assert!(!orphan_entry.has_registry);
            assert_eq!(orphan_entry.action, "keep");
            assert!(orphan_entry.workspace.is_some());
            // Both dead worktrees were pruned when no filter was passed.
            assert_eq!(unconfirmed.pruned_slugs, 2);

            // Re-seed one dead worktree and verify slug_filter + unsafe slug rejection + orphan confirmation.
            {
                let mut rocks = RocksDBBackend::open(&db_path).unwrap();
                let reg = serde_json::json!({
                    "workspace": wt_a.to_string_lossy(),
                    "is_worktree": true,
                });
                rocks.put(b"_registry:wt-a-1111", reg.to_string().as_bytes()).unwrap();
                rocks.put(b"wt-a-1111:node:1", b"v").unwrap();
                let reg_b = serde_json::json!({
                    "workspace": wt_b.to_string_lossy(),
                    "is_worktree": true,
                });
                rocks.put(b"_registry:wt-b-2222", reg_b.to_string().as_bytes()).unwrap();
                rocks.put(b"wt-b-2222:node:1", b"v").unwrap();
                rocks.flush().unwrap();
            }
            std::fs::create_dir_all(projects_dir.join("wt-a-1111")).unwrap();
            std::fs::create_dir_all(projects_dir.join("wt-b-2222")).unwrap();

            let filtered = prune_stale_indexes_in_db(
                &db_path,
                Some(&projects_dir),
                &PruneOptions {
                    dry_run: false,
                    include_missing_repos: false,
                    include_with_memory: false,
                    active_seeds: vec![],
                    slug_filter: Some(vec![
                        "wt-a-1111".to_string(),
                        "orphan-9999".to_string(),
                        "../escape".to_string(),
                    ]),
                },
            );
            assert_eq!(filtered.pruned_slugs, 2);
            assert_eq!(filtered.kept_count, 1);
            assert!(filtered.errors.is_empty());
            assert!(!orphan_dir.exists());
            assert!(!projects_dir.join("wt-a-1111").exists());
            assert!(projects_dir.join("wt-b-2222").exists());
            let bad = filtered
                .entries
                .iter()
                .find(|e| e.slug == "../escape")
                .expect("unsafe slug reported");
            assert_eq!(bad.action, "keep");
            assert_eq!(bad.reason, "unsafe slug");
        }

        #[test]
        fn jsonrpc_id_matching_works_for_reconnect_replay() {
            let (m, id) = jsonrpc_method_and_id(
                r#"{"jsonrpc":"2.0","id":7,"method":"initialize","params":{}}"#,
            );
            assert_eq!(m.as_deref(), Some("initialize"));
            let id = id.unwrap();
            assert!(response_matches_id(r#"{"jsonrpc":"2.0","id":7,"result":{}}"#, &id));
            assert!(!response_matches_id(r#"{"jsonrpc":"2.0","id":8,"result":{}}"#, &id));
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PruneOptions {
    pub dry_run: bool,
    pub include_missing_repos: bool,
    pub include_with_memory: bool,
    pub active_seeds: Vec<PathBuf>,
    pub slug_filter: Option<Vec<String>>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct PruneEntry {
    pub slug: String,
    pub workspace: Option<String>,
    pub exists: bool,
    pub is_worktree: Option<bool>,
    pub has_registry: bool,
    pub has_memory: bool,
    pub key_count: usize,
    pub action: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct PruneReport {
    pub dry_run: bool,
    pub entries: Vec<PruneEntry>,
    pub pruned_slugs: usize,
    pub pruned_keys: usize,
    pub kept_count: usize,
    pub errors: Vec<String>,
}

fn stale_prune_disabled() -> bool {
    matches!(
        std::env::var("CODEGRAPH_DISABLE_STALE_PRUNE")
            .ok()
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref(),
        Some("1" | "true" | "yes")
    )
}

pub(crate) fn paths_equal_normalized(a: &std::path::Path, b: &std::path::Path) -> bool {
    let an = normalize_workspace_path(a.to_path_buf())
        .to_string_lossy()
        .replace('\\', "/");
    let bn = normalize_workspace_path(b.to_path_buf())
        .to_string_lossy()
        .replace('\\', "/");
    #[cfg(windows)]
    {
        an.trim_end_matches('/')
            .eq_ignore_ascii_case(bn.trim_end_matches('/'))
    }
    #[cfg(not(windows))]
    {
        an.trim_end_matches('/') == bn.trim_end_matches('/')
    }
}

pub(crate) fn is_safe_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug != "."
        && !slug.contains('/')
        && !slug.contains('\\')
        && !slug.contains("..")
        && !slug.contains('\0')
}

pub(crate) fn is_ignored_by_live_git_ancestor(ws: &std::path::Path) -> bool {
    for ancestor in ws.ancestors().skip(1) {
        let dot_git = ancestor.join(".git");
        if !dot_git.is_dir() && !dot_git.is_file() {
            continue;
        }
        let Ok(rel) = ws.strip_prefix(ancestor) else {
            break;
        };
        let mut builder = globset::GlobSetBuilder::new();
        let mut added = 0usize;
        for ignore_name in [".gitignore", ".codegraphignore"] {
            let ignore_path = ancestor.join(ignore_name);
            let Ok(content) = std::fs::read_to_string(ignore_path) else {
                continue;
            };
            for raw in content.lines() {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('!') {
                    continue;
                }
                for expanded in crate::indexer::normalize_exclude_pattern(trimmed) {
                    if let Ok(g) = globset::Glob::new(&expanded) {
                        builder.add(g);
                        added += 1;
                    }
                }
            }
        }
        if added == 0 {
            return false;
        }
        let Ok(set) = builder.build() else {
            return false;
        };
        // Check the full missing worktree path and each missing/intermediate
        // directory beneath the repo root (e.g. `.wt` or `.wt/feat`).
        let mut cur = PathBuf::new();
        for comp in rel.components() {
            cur.push(comp);
            let rel_norm = cur.to_string_lossy().replace('\\', "/");
            if set.is_match(rel_norm.as_str()) {
                return true;
            }
            if let Some(name) = cur.file_name().and_then(|n| n.to_str()) {
                if set.is_match(name) {
                    return true;
                }
            }
        }
        return false;
    }
    false
}

pub(crate) fn is_dead_worktree_slug(
    slug: &str,
    workspace: &str,
    is_worktree: Option<bool>,
    git_common_dir: Option<&str>,
    active_seeds: &[PathBuf],
) -> bool {
    if !is_safe_slug(slug) || workspace.trim().is_empty() {
        return false;
    }
    let ws = normalize_workspace_path(PathBuf::from(workspace.trim()));
    if ws.exists() {
        return false;
    }
    if active_seeds
        .iter()
        .any(|seed| paths_equal_normalized(seed, &ws))
    {
        return false;
    }
    // Guard against unmounted/offline drives or volumes.
    let Some(root) = ws.ancestors().last() else {
        return false;
    };
    if !root.exists() {
        return false;
    }
    if crate::memory::is_ephemeral_slug(slug) {
        return true;
    }
    // Exact metadata recorded at index time — works for ANY folder name.
    if let Some(flag) = is_worktree {
        if !flag {
            return false;
        }
        return match git_common_dir.filter(|s| !s.trim().is_empty()) {
            Some(common) => PathBuf::from(common).exists(),
            None => true,
        };
    }
    // Legacy fallback for pre-existing `_registry` entries without `is_worktree`.
    if is_ignored_by_live_git_ancestor(&ws) {
        return true;
    }
    ws.components().any(|c| {
        let s = c.as_os_str().to_string_lossy();
        s.eq_ignore_ascii_case("worktrees") || s.eq_ignore_ascii_case(".pane")
    })
}

fn has_non_empty_memory_dir(projects_dir: Option<&std::path::Path>, slug: &str) -> bool {
    let Some(dir) = projects_dir else {
        return false;
    };
    if !is_safe_slug(slug) {
        return false;
    }
    let mem_dir = dir.join(slug).join("memory");
    match std::fs::read_dir(mem_dir) {
        Ok(mut it) => it.next().is_some(),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

fn infer_workspace_from_index_state(slug_dir: &std::path::Path) -> Option<String> {
    let raw = std::fs::read_to_string(slug_dir.join("index_state.json")).ok()?;
    let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&raw).ok()?;
    let mut parents = map
        .keys()
        .filter_map(|k| std::path::Path::new(k).parent().map(PathBuf::from));
    let first = parents.next()?;
    let mut common: Vec<std::path::Component<'_>> = first.components().collect();
    for parent in parents {
        let next: Vec<std::path::Component<'_>> = parent.components().collect();
        let shared = common
            .iter()
            .zip(next.iter())
            .take_while(|(a, b)| a.as_os_str() == b.as_os_str())
            .count();
        common.truncate(shared);
        if common.is_empty() {
            return None;
        }
    }
    if !common
        .iter()
        .any(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    let mut out = PathBuf::new();
    for comp in common {
        out.push(comp);
    }
    Some(out.to_string_lossy().into_owned())
}

struct PruneCandidate {
    workspace: Option<String>,
    is_worktree: Option<bool>,
    git_common_dir: Option<String>,
    has_registry: bool,
    key_count: usize,
    scan_failed: bool,
}

fn classify_prune_candidate(
    slug: &str,
    cand: &PruneCandidate,
    projects_dir: Option<&std::path::Path>,
    opts: &PruneOptions,
    explicit_slug: bool,
) -> (bool, String, bool, bool) {
    let ws_trimmed = cand
        .workspace
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let ws_path = ws_trimmed.map(|s| normalize_workspace_path(PathBuf::from(s)));
    let exists = ws_path.as_ref().map(|p| p.exists()).unwrap_or(false);
    let has_memory = has_non_empty_memory_dir(projects_dir, slug);

    if !is_safe_slug(slug) {
        return (false, "unsafe slug".to_string(), exists, has_memory);
    }
    if cand.scan_failed {
        return (false, "failed to scan project keys".to_string(), exists, has_memory);
    }
    let is_active = opts.active_seeds.iter().any(|seed| {
        if crate::memory::project_slug(seed) == slug {
            return true;
        }
        ws_path
            .as_ref()
            .map(|ws| paths_equal_normalized(seed, ws))
            .unwrap_or(false)
    });
    if is_active {
        return (false, "active workspace".to_string(), exists, has_memory);
    }
    if exists {
        return (false, "workspace exists".to_string(), exists, has_memory);
    }
    if let Some(ref ws) = ws_path {
        let Some(root) = ws.ancestors().last() else {
            return (false, "missing workspace root".to_string(), exists, has_memory);
        };
        if !root.exists() {
            return (false, "unmounted or offline drive root".to_string(), exists, has_memory);
        }
    }
    if has_memory && !opts.include_with_memory {
        return (
            false,
            "has non-empty memory/ (pass includeWithMemory=true to prune)".to_string(),
            exists,
            has_memory,
        );
    }
    if !cand.has_registry {
        if explicit_slug {
            return (
                true,
                "orphaned project directory confirmed by slug filter".to_string(),
                exists,
                has_memory,
            );
        }
        return (
            false,
            "orphaned project directory without _registry entry (confirm with slug filter)"
                .to_string(),
            exists,
            has_memory,
        );
    }
    let Some(ws_str) = ws_trimmed else {
        if opts.include_missing_repos && explicit_slug {
            return (
                true,
                "missing workspace metadata confirmed by slug filter".to_string(),
                exists,
                has_memory,
            );
        }
        return (
            false,
            "registry entry has no workspace path".to_string(),
            exists,
            has_memory,
        );
    };
    if is_dead_worktree_slug(
        slug,
        ws_str,
        cand.is_worktree,
        cand.git_common_dir.as_deref(),
        &opts.active_seeds,
    ) {
        let reason = if crate::memory::is_ephemeral_slug(slug) {
            "ephemeral workspace slug"
        } else {
            "dead linked worktree"
        };
        return (true, reason.to_string(), exists, has_memory);
    }
    if opts.include_missing_repos {
        return (
            true,
            "missing repository (includeMissing=true)".to_string(),
            exists,
            has_memory,
        );
    }
    (
        false,
        "missing non-worktree repository (pass includeMissing=true to prune)".to_string(),
        exists,
        has_memory,
    )
}

/// Inspect and optionally prune stale project indexes from the shared RocksDB
/// and `projects/<slug>/` directory according to `opts`.
pub fn prune_stale_indexes_in_db(
    db_path: &std::path::Path,
    projects_dir: Option<&std::path::Path>,
    opts: &PruneOptions,
) -> PruneReport {
    use codegraph::storage::BatchOperation;
    use codegraph::StorageBackend;
    use std::collections::{BTreeMap, HashSet};

    let mut report = PruneReport {
        dry_run: opts.dry_run,
        ..Default::default()
    };
    let filter_set: Option<HashSet<&str>> = opts
        .slug_filter
        .as_ref()
        .map(|list| list.iter().map(|s| s.trim()).collect());

    let mut rocks = if db_path.exists() {
        match crate::memory::open_shared_graph_db(db_path) {
            Ok(r) => Some(r),
            Err(e) => {
                let msg = format!("Failed to open {}: {e}", db_path.display());
                tracing::warn!("Stale index prune: {msg}");
                report.errors.push(msg);
                return report;
            }
        }
    } else {
        None
    };

    let mut candidates: BTreeMap<String, PruneCandidate> = BTreeMap::new();
    if let Some(ref rocks) = rocks {
        let reg_entries = match rocks.scan_prefix(b"_registry:") {
            Ok(e) => e,
            Err(e) => {
                let msg = format!("Failed to scan _registry: prefix: {e}");
                tracing::warn!("Stale index prune: {msg}");
                report.errors.push(msg);
                return report;
            }
        };
        for (key, value) in reg_entries {
            let slug = String::from_utf8_lossy(&key)
                .strip_prefix("_registry:")
                .unwrap_or("")
                .to_string();
            let workspace =
                crate::domain::impact::extract_workspace_from_registry_value(&value);
            let git_common_dir =
                crate::domain::impact::extract_git_common_dir_from_registry_value(&value);
            let is_worktree = serde_json::from_slice::<serde_json::Value>(&value)
                .ok()
                .and_then(|v| v.get("is_worktree").and_then(|b| b.as_bool()));
            let (key_count, scan_failed) = if is_safe_slug(&slug) {
                match rocks.scan_prefix_keys(format!("{slug}:").as_bytes()) {
                    Ok(keys) => (keys.len() + 1, false),
                    Err(e) => {
                        let msg = format!("Failed to scan keys for {slug}: {e}");
                        tracing::warn!("Stale index prune: {msg}");
                        report.errors.push(msg);
                        (1, true)
                    }
                }
            } else {
                (1, false)
            };
            candidates.insert(
                slug,
                PruneCandidate {
                    workspace,
                    is_worktree,
                    git_common_dir,
                    has_registry: true,
                    key_count,
                    scan_failed,
                },
            );
        }
    }

    if let Some(dir) = projects_dir {
        if dir.exists() {
            match std::fs::read_dir(dir) {
                Ok(entries) => {
                    for entry in entries {
                        let entry = match entry {
                            Ok(e) => e,
                            Err(e) => {
                                report.errors.push(format!(
                                    "Failed to read entry in {}: {e}",
                                    dir.display()
                                ));
                                continue;
                            }
                        };
                        let is_dir = entry
                            .file_type()
                            .map(|t| t.is_dir())
                            .unwrap_or(false);
                        if !is_dir {
                            continue;
                        }
                        let slug = entry.file_name().to_string_lossy().into_owned();
                        if candidates.contains_key(&slug) {
                            continue;
                        }
                        let workspace = if is_safe_slug(&slug) {
                            infer_workspace_from_index_state(&entry.path())
                        } else {
                            None
                        };
                        let (key_count, scan_failed) = match (&rocks, is_safe_slug(&slug)) {
                            (Some(r), true) => {
                                match r.scan_prefix_keys(format!("{slug}:").as_bytes()) {
                                    Ok(keys) => (keys.len(), false),
                                    Err(e) => {
                                        let msg = format!("Failed to scan keys for {slug}: {e}");
                                        tracing::warn!("Stale index prune: {msg}");
                                        report.errors.push(msg);
                                        (0, true)
                                    }
                                }
                            }
                            _ => (0, false),
                        };
                        candidates.insert(
                            slug,
                            PruneCandidate {
                                workspace,
                                is_worktree: None,
                                git_common_dir: None,
                                has_registry: false,
                                key_count,
                                scan_failed,
                            },
                        );
                    }
                }
                Err(e) => {
                    report.errors.push(format!(
                        "Failed to read projects directory {}: {e}",
                        dir.display()
                    ));
                }
            }
        }
    }

    // Report explicitly requested unsafe slugs that were not found on disk/DB.
    if let Some(ref set) = filter_set {
        let mut extra_unsafe: Vec<&str> = set
            .iter()
            .copied()
            .filter(|s| !is_safe_slug(s) && !candidates.contains_key(*s))
            .collect();
        extra_unsafe.sort_unstable();
        for slug in extra_unsafe {
            report.kept_count += 1;
            report.entries.push(PruneEntry {
                slug: slug.to_string(),
                workspace: None,
                exists: false,
                is_worktree: None,
                has_registry: false,
                has_memory: false,
                key_count: 0,
                action: "keep".to_string(),
                reason: "unsafe slug".to_string(),
            });
        }
    }

    let mut db_mutated = false;
    for (slug, cand) in candidates {
        let explicit_slug = filter_set
            .as_ref()
            .map(|set| set.contains(slug.as_str()))
            .unwrap_or(false);
        if filter_set.is_some() && !explicit_slug {
            continue;
        }

        let (should_prune, reason, exists, has_memory) =
            classify_prune_candidate(&slug, &cand, projects_dir, opts, explicit_slug);

        if !should_prune {
            report.kept_count += 1;
            report.entries.push(PruneEntry {
                slug,
                workspace: cand.workspace,
                exists,
                is_worktree: cand.is_worktree,
                has_registry: cand.has_registry,
                has_memory,
                key_count: cand.key_count,
                action: "keep".to_string(),
                reason,
            });
            continue;
        }

        if opts.dry_run {
            report.entries.push(PruneEntry {
                slug,
                workspace: cand.workspace,
                exists,
                is_worktree: cand.is_worktree,
                has_registry: cand.has_registry,
                has_memory,
                key_count: cand.key_count,
                action: "would_prune".to_string(),
                reason,
            });
            continue;
        }

        let mut deleted_keys = 0usize;
        if let Some(ref mut rocks) = rocks {
            let mut ops: Vec<BatchOperation> =
                match rocks.scan_prefix_keys(format!("{slug}:").as_bytes()) {
                    Ok(keys) => keys
                        .into_iter()
                        .map(|key| BatchOperation::Delete { key })
                        .collect(),
                    Err(e) => {
                        let msg = format!("Scan failed for {slug}: {e}");
                        tracing::warn!("Stale index prune: {msg}");
                        report.errors.push(msg);
                        report.entries.push(PruneEntry {
                            slug,
                            workspace: cand.workspace,
                            exists,
                            is_worktree: cand.is_worktree,
                            has_registry: cand.has_registry,
                            has_memory,
                            key_count: cand.key_count,
                            action: "error".to_string(),
                            reason: format!("scan failed: {e}"),
                        });
                        continue;
                    }
                };
            if cand.has_registry {
                ops.push(BatchOperation::Delete {
                    key: format!("_registry:{slug}").into_bytes(),
                });
            }
            if !ops.is_empty() {
                let op_count = ops.len();
                if let Err(e) = rocks.write_batch(ops) {
                    let msg = format!("Delete failed for {slug}: {e}");
                    tracing::warn!("Stale index prune: {msg}");
                    report.errors.push(msg);
                    report.entries.push(PruneEntry {
                        slug,
                        workspace: cand.workspace,
                        exists,
                        is_worktree: cand.is_worktree,
                        has_registry: cand.has_registry,
                        has_memory,
                        key_count: cand.key_count,
                        action: "error".to_string(),
                        reason: format!("delete failed: {e}"),
                    });
                    continue;
                }
                deleted_keys = op_count;
                db_mutated = true;
            }
        }

        let mut dir_err = None;
        if let Some(dir) = projects_dir {
            let slug_dir = dir.join(&slug);
            if slug_dir.exists() {
                if let Err(e) = std::fs::remove_dir_all(&slug_dir) {
                    let msg = format!("Failed to remove {}: {e}", slug_dir.display());
                    tracing::warn!("Stale index prune: {msg}");
                    report.errors.push(msg.clone());
                    dir_err = Some(msg);
                }
            }
        }

        let action = if dir_err.is_some() && deleted_keys == 0 {
            "error"
        } else {
            report.pruned_slugs += 1;
            report.pruned_keys += deleted_keys;
            "prune"
        };
        let entry_reason = match dir_err {
            Some(ref err) if action == "error" => err.clone(),
            Some(ref err) => format!("{reason} (directory cleanup failed: {err})"),
            None => reason,
        };
        tracing::info!(
            "Stale index prune: {action} {slug} ({}, {deleted_keys} keys)",
            cand.workspace.as_deref().unwrap_or("<no workspace>")
        );
        report.entries.push(PruneEntry {
            slug,
            workspace: cand.workspace,
            exists,
            is_worktree: cand.is_worktree,
            has_registry: cand.has_registry,
            has_memory,
            key_count: deleted_keys.max(cand.key_count),
            action: action.to_string(),
            reason: entry_reason,
        });
    }

    if db_mutated {
        if let Some(ref mut rocks) = rocks {
            if let Err(e) = rocks.flush() {
                let msg = format!("Failed to flush shared graph.db: {e}");
                tracing::warn!("Stale index prune: {msg}");
                report.errors.push(msg);
            }
        }
        tracing::info!(
            "Stale index prune: removed {} index(es) ({} keys)",
            report.pruned_slugs,
            report.pruned_keys
        );
    }

    report
}

/// Inspect and optionally prune stale project indexes in the default shared
/// `~/.codegraph/` graph DB and `projects/` directory.
pub fn prune_stale_indexes(opts: &PruneOptions) -> PruneReport {
    let db_path = match crate::memory::shared_graph_db_path() {
        Ok(p) => p,
        Err(e) => {
            return PruneReport {
                dry_run: opts.dry_run,
                errors: vec![format!("Failed to resolve graph.db path: {e}")],
                ..Default::default()
            };
        }
    };
    let projects_dir = crate::memory::codegraph_home_dir()
        .ok()
        .map(|d| d.join("projects"));
    prune_stale_indexes_in_db(&db_path, projects_dir.as_deref(), opts)
}

pub(crate) fn prune_dead_worktrees_in_db(
    db_path: &std::path::Path,
    projects_dir: Option<&std::path::Path>,
    active_seeds: &[PathBuf],
) -> (usize, usize) {
    let report = prune_stale_indexes_in_db(
        db_path,
        projects_dir,
        &PruneOptions {
            dry_run: false,
            include_missing_repos: false,
            include_with_memory: false,
            active_seeds: active_seeds.to_vec(),
            slug_filter: None,
        },
    );
    (report.pruned_slugs, report.pruned_keys)
}

#[cfg(any(unix, windows))]
pub(crate) use imp::Engine;
#[cfg(all(test, any(unix, windows)))]
pub(crate) use imp::new_engine_for_http;
#[cfg(any(unix, windows))]
pub use imp::{connect, serve, serve_http};

#[cfg(not(any(unix, windows)))]
pub async fn serve(_cfg: EngineConfig) -> Result<(), String> {
    Err("the socket engine is not yet supported on this platform".to_string())
}

#[cfg(not(any(unix, windows)))]
pub async fn serve_http(
    _cfg: EngineConfig,
    _http_cfg: crate::mcp::http::HttpConfig,
    _also_serve_socket: bool,
) -> Result<(), String> {
    Err("the HTTP engine is not yet supported on this platform".to_string())
}

#[cfg(not(any(unix, windows)))]
pub async fn connect(
    _socket_path: &std::path::Path,
    _workspace: PathBuf,
    _engine_args: &[std::ffi::OsString],
    _opts: ConnectOptions,
) -> Result<(), String> {
    Err("the socket engine is not yet supported on this platform".to_string())
}
