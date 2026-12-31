// Copyright 2025-2026 Andrey Vasilevsky <anvanster@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Streamable HTTP MCP transport (MCP 2025-03-26 / 2025-11-25) on loopback.
//!
//! Serves a single resident [`Engine`] over `http://127.0.0.1:<port>/mcp` so
//! multiple AI agent sessions share one process with zero per-session `--connect`
//! wrapper processes.
//!
//! Workspace routing per session:
//! - Explicit `?workspace=<path>` query parameter (highest priority)
//! - `initialize.params.roots` when provided directly by the client
//! - Server-initiated MCP `roots/list` over `GET /mcp` SSE or `POST /mcp` SSE
//!   (on `tools/list` and as fallback on `tools/call` / after
//!   `notifications/roots/list_changed`)
//! - Fallback to engine seed workspace or current working directory
//!
//! Security:
//! - Validates `Host` is loopback (`127.0.0.1`, `localhost`, `[::1]`) to block
//!   DNS rebinding.
//! - When `Origin` is present (browser requests), requires a loopback origin to
//!   block cross-origin CSRF.
//! - When `bearer_token` is configured, requires `Authorization: Bearer <token>`
//!   on all `/mcp` requests using constant-time comparison. `HEAD /`, `GET /health`,
//!   and `GET /.well-known/*` remain unauthenticated probes.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Mutex};
use uuid::Uuid;

use crate::mcp::engine::{normalize_workspace_path, Engine};
use crate::mcp::pro_hooks::NoopProProvider;
use crate::mcp::protocol::{
    InitializeParams, InitializeResult, JsonRpcError, JsonRpcRequest, JsonRpcResponse,
    LoggingCapability, PingResult, ResourcesCapability, Root, ServerCapabilities, ServerInfo,
    ToolsCapability,
};
use crate::mcp::server::{build_filtered_tools_list, parse_file_uri_or_path};
use crate::mcp::tools::ToolProfile;

const SERVER_NAME: &str = "codegraph";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_HTTP_PROTOCOL_VERSION: &str = "2025-03-26";
const SUPPORTED_PROTOCOL_VERSIONS: [&str; 4] =
    ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const KEEP_ALIVE_READ_TIMEOUT: Duration = Duration::from_secs(60);
const ROOTS_LIST_TIMEOUT: Duration = Duration::from_secs(3);
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(25);
const SESSION_TTL_SECS: u64 = 24 * 60 * 60;

/// Configuration for the Streamable HTTP MCP transport.
#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub bind_addr: String,
    pub bearer_token: Option<String>,
    pub default_profile: Option<ToolProfile>,
    pub default_allow_tools: Option<HashSet<String>>,
}

struct SessionState {
    workspace: Option<PathBuf>,
    explicit_workspace: bool,
    workspace_dirty: bool,
    supports_roots: bool,
    profile: Option<ToolProfile>,
    allow_tools: Option<HashSet<String>>,
    pending_roots: HashMap<i64, oneshot::Sender<Option<PathBuf>>>,
    sse_tx: Option<mpsc::Sender<String>>,
}

struct HttpSession {
    id: String,
    state: Mutex<SessionState>,
    next_server_req_id: AtomicI64,
    last_seen: AtomicU64,
}

impl HttpSession {
    fn touch(&self) {
        self.last_seen.store(now_unix(), Ordering::SeqCst);
    }

    fn next_req_id(&self) -> i64 {
        self.next_server_req_id.fetch_add(1, Ordering::SeqCst)
    }
}

struct HttpServerState {
    engine: Arc<Engine>,
    cfg: HttpConfig,
    sessions: Mutex<HashMap<String, Arc<HttpSession>>>,
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Constant-time equality check for bearer tokens.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff: u8 = if a.len() == b.len() { 0 } else { 1 };
    for i in 0..max_len {
        let ba = a.get(i).copied().unwrap_or(0);
        let bb = b.get(i).copied().unwrap_or(0);
        diff |= ba ^ bb;
    }
    diff == 0
}

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("[::1]") {
        return rest.is_empty()
            || rest
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    }
    let (name, port) = match lower.split_once(':') {
        Some((n, p)) => (n, Some(p)),
        None => (lower.as_str(), None),
    };
    let port_ok = match port {
        None => true,
        Some(p) => !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()),
    };
    port_ok && matches!(name, "127.0.0.1" | "localhost")
}

fn is_loopback_origin(origin: &str) -> bool {
    let trimmed = origin.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"));
    let Some(host_part) = rest else {
        return false;
    };
    // Reject trailing paths/userinfo/subdomains.
    if host_part.contains('/') || host_part.contains('@') {
        return false;
    }
    is_loopback_host(host_part)
}

fn is_authorized(headers: &HashMap<String, String>, expected_token: Option<&str>) -> bool {
    let Some(expected) = expected_token.filter(|t| !t.is_empty()) else {
        return true;
    };
    let Some(auth) = headers.get("authorization") else {
        return false;
    };
    let trimmed = auth.trim();
    if trimmed.len() < 7 {
        return false;
    }
    let (scheme, rest) = trimmed.split_at(6);
    if !scheme.eq_ignore_ascii_case("bearer") || !rest.starts_with(' ') {
        return false;
    }
    let provided = rest.trim();
    ct_eq(provided.as_bytes(), expected.as_bytes())
}

fn negotiate_protocol_version(requested: Option<&str>) -> String {
    if let Some(req) = requested {
        if SUPPORTED_PROTOCOL_VERSIONS.contains(&req) {
            return req.to_string();
        }
    }
    DEFAULT_HTTP_PROTOCOL_VERSION.to_string()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_target(target: &str) -> (&str, HashMap<String, String>) {
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };
    let mut params = HashMap::new();
    if let Some(q) = query {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = match pair.split_once('=') {
                Some((k, v)) => (percent_decode(k), percent_decode(v)),
                None => (percent_decode(pair), String::new()),
            };
            if !k.is_empty() {
                params.insert(k, v);
            }
        }
    }
    (path, params)
}

fn accept_includes_sse(headers: &HashMap<String, String>) -> bool {
    headers
        .get("accept")
        .is_some_and(|a| a.to_ascii_lowercase().contains("text/event-stream"))
}

fn extract_first_valid_root(roots: &[Root]) -> Option<PathBuf> {
    roots
        .iter()
        .filter_map(|r| parse_file_uri_or_path(&r.uri))
        .find(|p| p.is_absolute() && p.is_dir())
        .map(normalize_workspace_path)
}

fn parse_roots_from_result(result: &Value) -> Option<PathBuf> {
    let roots_val = result.get("roots")?.clone();
    let roots: Vec<Root> = serde_json::from_value(roots_val).ok()?;
    extract_first_valid_root(&roots)
}

struct ParsedRequest {
    method: String,
    target: String,
    version: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

enum ReadReqError {
    Eof,
    BadRequest(&'static str),
    HeadersTooLarge,
    PayloadTooLarge,
}

async fn read_http_request<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
) -> Result<ParsedRequest, ReadReqError> {
    let mut req_line = String::new();
    let n = match tokio::time::timeout(KEEP_ALIVE_READ_TIMEOUT, reader.read_line(&mut req_line))
        .await
    {
        Ok(Ok(n)) => n,
        _ => return Err(ReadReqError::Eof),
    };
    if n == 0 {
        return Err(ReadReqError::Eof);
    }
    let trimmed = req_line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed.split_whitespace();
    let Some(method) = parts.next() else {
        return Err(ReadReqError::BadRequest("missing method"));
    };
    let Some(target) = parts.next() else {
        return Err(ReadReqError::BadRequest("missing target"));
    };
    let version = parts.next().unwrap_or("HTTP/1.1").to_string();

    let mut headers = HashMap::new();
    let mut header_bytes = req_line.len();
    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|_| ReadReqError::Eof)?;
        if n == 0 {
            return Err(ReadReqError::Eof);
        }
        header_bytes += n;
        if header_bytes > MAX_HEADER_BYTES {
            return Err(ReadReqError::HeadersTooLarge);
        }
        let line_trimmed = line.trim_end_matches(['\r', '\n']);
        if line_trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = line_trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            headers
                .entry(key)
                .and_modify(|existing: &mut String| {
                    existing.push_str(", ");
                    existing.push_str(&val);
                })
                .or_insert(val);
        }
    }

    if headers
        .get("expect")
        .is_some_and(|e| e.eq_ignore_ascii_case("100-continue"))
    {
        let _ = writer.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await;
        let _ = writer.flush().await;
    }

    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|te| te.to_ascii_lowercase().contains("chunked"));

    let body = if is_chunked {
        let mut out = Vec::new();
        loop {
            let mut size_line = String::new();
            let n = reader
                .read_line(&mut size_line)
                .await
                .map_err(|_| ReadReqError::BadRequest("truncated chunk size"))?;
            if n == 0 {
                return Err(ReadReqError::BadRequest("unexpected eof in chunked body"));
            }
            let size_hex = size_line
                .trim_end_matches(['\r', '\n'])
                .split(';')
                .next()
                .unwrap_or("")
                .trim();
            let chunk_len = usize::from_str_radix(size_hex, 16)
                .map_err(|_| ReadReqError::BadRequest("invalid chunk size"))?;
            if chunk_len == 0 {
                // Consume trailing headers until blank line.
                loop {
                    let mut trailer = String::new();
                    let tn = reader
                        .read_line(&mut trailer)
                        .await
                        .map_err(|_| ReadReqError::BadRequest("truncated chunk trailer"))?;
                    if tn == 0 || trailer.trim_end_matches(['\r', '\n']).is_empty() {
                        break;
                    }
                }
                break;
            }
            if out.len().saturating_add(chunk_len) > MAX_BODY_BYTES {
                return Err(ReadReqError::PayloadTooLarge);
            }
            let start = out.len();
            out.resize(start + chunk_len, 0);
            reader
                .read_exact(&mut out[start..])
                .await
                .map_err(|_| ReadReqError::BadRequest("truncated chunk data"))?;
            let mut crlf = [0u8; 2];
            reader
                .read_exact(&mut crlf)
                .await
                .map_err(|_| ReadReqError::BadRequest("missing chunk crlf"))?;
        }
        out
    } else if let Some(cl) = headers.get("content-length") {
        let len: usize = cl
            .trim()
            .parse()
            .map_err(|_| ReadReqError::BadRequest("invalid content-length"))?;
        if len > MAX_BODY_BYTES {
            return Err(ReadReqError::PayloadTooLarge);
        }
        let mut buf = vec![0u8; len];
        reader
            .read_exact(&mut buf)
            .await
            .map_err(|_| ReadReqError::BadRequest("truncated body"))?;
        buf
    } else {
        Vec::new()
    };

    Ok(ParsedRequest {
        method: method.to_string(),
        target: target.to_string(),
        version,
        headers,
        body,
    })
}

async fn write_simple_response(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    status: u16,
    reason: &str,
    content_type: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: &[u8],
    keep_alive: bool,
) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    if let Some(ct) = content_type {
        head.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    head.push_str(if keep_alive {
        "Connection: keep-alive\r\n"
    } else {
        "Connection: close\r\n"
    });
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    writer.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        writer.write_all(body).await?;
    }
    writer.flush().await
}

async fn write_sse_headers(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    session_id: &str,
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/event-stream\r\n\
         Cache-Control: no-cache\r\n\
         Connection: close\r\n\
         Mcp-Session-Id: {session_id}\r\n\
         \r\n"
    );
    writer.write_all(head.as_bytes()).await?;
    writer.flush().await
}

async fn write_sse_event(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    json_data: &str,
) -> std::io::Result<()> {
    let frame = format!("event: message\ndata: {json_data}\n\n");
    writer.write_all(frame.as_bytes()).await?;
    writer.flush().await
}

fn should_keep_alive(req: &ParsedRequest) -> bool {
    if let Some(conn) = req.headers.get("connection") {
        let lower = conn.to_ascii_lowercase();
        if lower.contains("close") {
            return false;
        }
        if lower.contains("keep-alive") {
            return true;
        }
    }
    req.version.eq_ignore_ascii_case("HTTP/1.1")
}

/// Serve MCP over Streamable HTTP on an already-bound `TcpListener`.
pub(crate) async fn serve_listener(
    listener: TcpListener,
    engine: Arc<Engine>,
    cfg: HttpConfig,
) -> Result<(), String> {
    let local_addr = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| cfg.bind_addr.clone());
    tracing::info!(
        "Streamable HTTP MCP listening on http://{local_addr}/mcp (auth={})",
        if cfg.bearer_token.is_some() {
            "bearer"
        } else {
            "none"
        }
    );

    let state = Arc::new(HttpServerState {
        engine,
        cfg,
        sessions: Mutex::new(HashMap::new()),
    });

    // Periodic cleanup for abandoned sessions whose clients never sent DELETE.
    {
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(600)).await;
                let now = now_unix();
                let mut sessions = state.sessions.lock().await;
                sessions.retain(|_, s| {
                    now.saturating_sub(s.last_seen.load(Ordering::SeqCst)) < SESSION_TTL_SECS
                });
            }
        });
    }

    loop {
        let (stream, _peer) = listener
            .accept()
            .await
            .map_err(|e| format!("HTTP accept failed: {e}"))?;
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            handle_tcp_conn(state, stream).await;
        });
    }
}

async fn handle_tcp_conn(state: Arc<HttpServerState>, stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    loop {
        let req = match read_http_request(&mut reader, &mut write_half).await {
            Ok(r) => r,
            Err(ReadReqError::Eof) => break,
            Err(ReadReqError::BadRequest(msg)) => {
                let _ = write_simple_response(
                    &mut write_half,
                    400,
                    "Bad Request",
                    Some("text/plain"),
                    &[],
                    msg.as_bytes(),
                    false,
                )
                .await;
                break;
            }
            Err(ReadReqError::HeadersTooLarge) => {
                let _ = write_simple_response(
                    &mut write_half,
                    431,
                    "Request Header Fields Too Large",
                    Some("text/plain"),
                    &[],
                    b"headers too large",
                    false,
                )
                .await;
                break;
            }
            Err(ReadReqError::PayloadTooLarge) => {
                let _ = write_simple_response(
                    &mut write_half,
                    413,
                    "Payload Too Large",
                    Some("text/plain"),
                    &[],
                    b"payload too large",
                    false,
                )
                .await;
                break;
            }
        };

        let keep_alive = should_keep_alive(&req);
        let stay_open = handle_http_request(&state, req, &mut write_half, keep_alive).await;
        if !stay_open {
            break;
        }
    }
}

/// Returns `true` if the TCP connection may stay open for another HTTP/1.1 request.
async fn handle_http_request(
    state: &Arc<HttpServerState>,
    req: ParsedRequest,
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    keep_alive: bool,
) -> bool {
    let (path, query) = parse_target(&req.target);

    // DNS rebinding protection: Host must be loopback on every endpoint.
    if let Some(host) = req.headers.get("host") {
        if !is_loopback_host(host) {
            let _ = write_simple_response(
                writer,
                403,
                "Forbidden",
                Some("text/plain"),
                &[],
                b"non-loopback Host rejected",
                false,
            )
            .await;
            return false;
        }
    } else if req.version.eq_ignore_ascii_case("HTTP/1.1") {
        let _ = write_simple_response(
            writer,
            400,
            "Bad Request",
            Some("text/plain"),
            &[],
            b"missing Host header",
            false,
        )
        .await;
        return false;
    }

    // Unauthenticated probes expected by MCP clients and watchdog hooks.
    if req.method == "HEAD" && (path == "/" || path == "/health") {
        return write_simple_response(writer, 204, "No Content", None, &[], &[], keep_alive)
            .await
            .is_ok()
            && keep_alive;
    }
    if req.method == "GET" && path == "/health" {
        return write_simple_response(
            writer,
            200,
            "OK",
            Some("application/json"),
            &[],
            br#"{"status":"ok"}"#,
            keep_alive,
        )
        .await
        .is_ok()
            && keep_alive;
    }
    if req.method == "GET" && path.starts_with("/.well-known/") {
        return write_simple_response(writer, 404, "Not Found", None, &[], &[], keep_alive)
            .await
            .is_ok()
            && keep_alive;
    }

    if path != "/mcp" {
        return write_simple_response(writer, 404, "Not Found", None, &[], &[], keep_alive)
            .await
            .is_ok()
            && keep_alive;
    }

    // CSRF protection: if Origin is sent (browser), require loopback origin.
    if let Some(origin) = req.headers.get("origin") {
        if !is_loopback_origin(origin) {
            let _ = write_simple_response(
                writer,
                403,
                "Forbidden",
                Some("text/plain"),
                &[],
                b"non-loopback Origin rejected",
                false,
            )
            .await;
            return false;
        }
    }

    // Bearer authentication on /mcp.
    if !is_authorized(&req.headers, state.cfg.bearer_token.as_deref()) {
        let _ = write_simple_response(
            writer,
            401,
            "Unauthorized",
            Some("text/plain"),
            &[("WWW-Authenticate", "Bearer")],
            b"unauthorized",
            false,
        )
        .await;
        return false;
    }

    match req.method.as_str() {
        "GET" => {
            handle_mcp_get(state, &req, writer).await;
            false
        }
        "DELETE" => {
            handle_mcp_delete(state, &req, writer, keep_alive).await
        }
        "POST" => {
            handle_mcp_post(state, &req, &query, writer, keep_alive).await
        }
        _ => {
            let _ = write_simple_response(
                writer,
                405,
                "Method Not Allowed",
                Some("text/plain"),
                &[("Allow", "POST, GET, DELETE")],
                b"method not allowed",
                keep_alive,
            )
            .await;
            keep_alive
        }
    }
}

async fn handle_mcp_get(
    state: &Arc<HttpServerState>,
    req: &ParsedRequest,
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
) {
    if !accept_includes_sse(&req.headers) {
        let _ = write_simple_response(
            writer,
            405,
            "Method Not Allowed",
            Some("text/plain"),
            &[],
            b"Accept: text/event-stream required",
            false,
        )
        .await;
        return;
    }

    let Some(session_id) = req.headers.get("mcp-session-id") else {
        let _ = write_simple_response(
            writer,
            400,
            "Bad Request",
            Some("text/plain"),
            &[],
            b"missing Mcp-Session-Id",
            false,
        )
        .await;
        return;
    };

    let session = {
        let sessions = state.sessions.lock().await;
        sessions.get(session_id).cloned()
    };
    let Some(session) = session else {
        let _ = write_simple_response(
            writer,
            404,
            "Not Found",
            Some("text/plain"),
            &[],
            b"unknown session",
            false,
        )
        .await;
        return;
    };
    session.touch();

    if write_sse_headers(writer, &session.id).await.is_err() {
        return;
    }
    if writer.write_all(b": connected\n\n").await.is_err() || writer.flush().await.is_err() {
        return;
    }

    let (tx, mut rx) = mpsc::channel::<String>(16);
    let initial_roots_req = {
        let mut st = session.state.lock().await;
        st.sse_tx = Some(tx);
        if !st.explicit_workspace
            && st.supports_roots
            && (st.workspace.is_none() || st.workspace_dirty)
        {
            let req_id = session.next_req_id();
            Some(
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": "roots/list"
                })
                .to_string(),
            )
        } else {
            None
        }
    };

    if let Some(roots_json) = initial_roots_req {
        if write_sse_event(writer, &roots_json).await.is_err() {
            return;
        }
    }

    loop {
        tokio::select! {
            msg = rx.recv() => {
                match msg {
                    Some(data) => {
                        if write_sse_event(writer, &data).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
            _ = tokio::time::sleep(SSE_KEEPALIVE_INTERVAL) => {
                if writer.write_all(b": keepalive\n\n").await.is_err()
                    || writer.flush().await.is_err()
                {
                    break;
                }
            }
        }
    }

    let mut st = session.state.lock().await;
    st.sse_tx = None;
}

async fn handle_mcp_delete(
    state: &Arc<HttpServerState>,
    req: &ParsedRequest,
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    keep_alive: bool,
) -> bool {
    let Some(session_id) = req.headers.get("mcp-session-id") else {
        let _ = write_simple_response(
            writer,
            400,
            "Bad Request",
            Some("text/plain"),
            &[],
            b"missing Mcp-Session-Id",
            keep_alive,
        )
        .await;
        return keep_alive;
    };

    let removed = {
        let mut sessions = state.sessions.lock().await;
        sessions.remove(session_id)
    };
    if let Some(sess) = removed {
        let mut st = sess.state.lock().await;
        st.sse_tx = None;
        st.pending_roots.clear();
        write_simple_response(writer, 200, "OK", None, &[], &[], keep_alive)
            .await
            .is_ok()
            && keep_alive
    } else {
        write_simple_response(
            writer,
            404,
            "Not Found",
            Some("text/plain"),
            &[],
            b"unknown session",
            keep_alive,
        )
        .await
        .is_ok()
            && keep_alive
    }
}

async fn handle_mcp_post(
    state: &Arc<HttpServerState>,
    req: &ParsedRequest,
    query: &HashMap<String, String>,
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    keep_alive: bool,
) -> bool {
    let raw_val: Value = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(_) => {
            let _ = write_simple_response(
                writer,
                400,
                "Bad Request",
                Some("text/plain"),
                &[],
                b"invalid JSON body",
                keep_alive,
            )
            .await;
            return keep_alive;
        }
    };

    // Client response to a server-initiated request (e.g. `roots/list`).
    if raw_val.get("method").is_none()
        && (raw_val.get("result").is_some() || raw_val.get("error").is_some())
    {
        if let Some(session_id) = req.headers.get("mcp-session-id") {
            let session = {
                let sessions = state.sessions.lock().await;
                sessions.get(session_id).cloned()
            };
            if let Some(session) = session {
                session.touch();
                let resolved = raw_val.get("result").and_then(parse_roots_from_result);
                let mut st = session.state.lock().await;
                if let Some(ref ws) = resolved {
                    if !st.explicit_workspace {
                        st.workspace = Some(ws.clone());
                        st.workspace_dirty = false;
                        tracing::info!(
                            "HTTP session {} bound workspace from roots/list: {}",
                            session.id,
                            ws.display()
                        );
                    }
                } else {
                    st.workspace_dirty = false;
                }
                let final_ws = st.workspace.clone();
                // Wake any waiter waiting on `roots/list` (even if an earlier id answered first).
                for (_, tx) in st.pending_roots.drain() {
                    let _ = tx.send(final_ws.clone());
                }
                return write_simple_response(
                    writer,
                    202,
                    "Accepted",
                    None,
                    &[("Mcp-Session-Id", &session.id)],
                    &[],
                    keep_alive,
                )
                .await
                .is_ok()
                    && keep_alive;
            }
        }
        return write_simple_response(writer, 202, "Accepted", None, &[], &[], keep_alive)
            .await
            .is_ok()
            && keep_alive;
    }

    let rpc_req: JsonRpcRequest = match serde_json::from_value(raw_val) {
        Ok(r) => r,
        Err(_) => {
            let _ = write_simple_response(
                writer,
                400,
                "Bad Request",
                Some("text/plain"),
                &[],
                b"invalid JSON-RPC request",
                keep_alive,
            )
            .await;
            return keep_alive;
        }
    };

    // Unauthenticated-session discovery probe (`server/discover`): reply -32601
    // so clients cleanly fall back to standard `initialize`.
    if rpc_req.method == "server/discover" {
        let resp = JsonRpcResponse::error(
            rpc_req.id,
            JsonRpcError::method_not_found("server/discover"),
        );
        let bytes = serde_json::to_vec(&resp).unwrap_or_default();
        return write_simple_response(
            writer,
            200,
            "OK",
            Some("application/json"),
            &[],
            &bytes,
            keep_alive,
        )
        .await
        .is_ok()
            && keep_alive;
    }

    // `initialize` creates a new session and returns `Mcp-Session-Id`.
    if rpc_req.method == "initialize" {
        let init_params: InitializeParams = rpc_req
            .params
            .clone()
            .and_then(|p| serde_json::from_value(p).ok())
            .unwrap_or_default();

        let query_ws = query
            .get("workspace")
            .filter(|s| !s.trim().is_empty())
            .and_then(|s| parse_file_uri_or_path(s).or_else(|| Some(PathBuf::from(s))))
            .map(normalize_workspace_path);
        let explicit_workspace = query_ws.is_some();
        let init_root = init_params
            .roots
            .as_deref()
            .and_then(extract_first_valid_root);
        let workspace = query_ws.or(init_root);
        let supports_roots = init_params.capabilities.roots.is_some();

        let profile = query
            .get("profile")
            .filter(|s| !s.trim().is_empty())
            .map(|s| ToolProfile::from_str_or_all(s))
            .or(state.cfg.default_profile);
        let allow_tools = query
            .get("allow_tools")
            .map(|s| {
                s.split(',')
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect::<HashSet<String>>()
            })
            .filter(|s| !s.is_empty())
            .or_else(|| state.cfg.default_allow_tools.clone());

        let session_id = Uuid::new_v4().to_string();
        let session = Arc::new(HttpSession {
            id: session_id.clone(),
            state: Mutex::new(SessionState {
                workspace,
                explicit_workspace,
                workspace_dirty: false,
                supports_roots,
                profile,
                allow_tools,
                pending_roots: HashMap::new(),
                sse_tx: None,
            }),
            next_server_req_id: AtomicI64::new(1),
            last_seen: AtomicU64::new(now_unix()),
        });
        state
            .sessions
            .lock()
            .await
            .insert(session_id.clone(), session);

        let negotiated = negotiate_protocol_version(init_params.protocol_version.as_deref());
        let result = InitializeResult {
            protocol_version: negotiated,
            capabilities: ServerCapabilities {
                experimental: None,
                logging: Some(LoggingCapability {}),
                prompts: None,
                resources: Some(ResourcesCapability {
                    subscribe: Some(false),
                    list_changed: Some(false),
                }),
                tools: Some(ToolsCapability {
                    list_changed: Some(false),
                }),
            },
            server_info: ServerInfo {
                name: SERVER_NAME.to_string(),
                version: Some(SERVER_VERSION.to_string()),
            },
        };
        let resp = JsonRpcResponse::success(rpc_req.id, serde_json::to_value(result).unwrap());
        let bytes = serde_json::to_vec(&resp).unwrap_or_default();
        return write_simple_response(
            writer,
            200,
            "OK",
            Some("application/json"),
            &[("Mcp-Session-Id", &session_id)],
            &bytes,
            keep_alive,
        )
        .await
        .is_ok()
            && keep_alive;
    }

    // All other requests require a valid session when `Mcp-Session-Id` is provided.
    let session = match req.headers.get("mcp-session-id") {
        Some(sid) => {
            let found = state.sessions.lock().await.get(sid).cloned();
            match found {
                Some(s) => {
                    s.touch();
                    Some(s)
                }
                None => {
                    let _ = write_simple_response(
                        writer,
                        404,
                        "Not Found",
                        Some("text/plain"),
                        &[],
                        b"unknown session",
                        keep_alive,
                    )
                    .await;
                    return keep_alive;
                }
            }
        }
        None => None,
    };

    // Notifications (no id).
    if rpc_req.id.is_none() {
        if rpc_req.method == "notifications/roots/list_changed" {
            if let Some(ref s) = session {
                let mut st = s.state.lock().await;
                if !st.explicit_workspace {
                    st.workspace_dirty = true;
                }
            }
        }
        let extra: Vec<(&str, &str)> = session
            .as_ref()
            .map(|s| vec![("Mcp-Session-Id", s.id.as_str())])
            .unwrap_or_default();
        return write_simple_response(writer, 202, "Accepted", None, &extra, &[], keep_alive)
            .await
            .is_ok()
            && keep_alive;
    }

    // `ping` — static, no workspace load.
    if rpc_req.method == "ping" {
        let resp = JsonRpcResponse::success(rpc_req.id, serde_json::to_value(PingResult {}).unwrap());
        let bytes = serde_json::to_vec(&resp).unwrap_or_default();
        let extra: Vec<(&str, &str)> = session
            .as_ref()
            .map(|s| vec![("Mcp-Session-Id", s.id.as_str())])
            .unwrap_or_default();
        return write_simple_response(
            writer,
            200,
            "OK",
            Some("application/json"),
            &extra,
            &bytes,
            keep_alive,
        )
        .await
        .is_ok()
            && keep_alive;
    }

    // `tools/list` — static tool listing; also proactively requests `roots/list`
    // over POST SSE when workspace is not yet resolved so the workspace is bound
    // before the first `tools/call`.
    if rpc_req.method == "tools/list" {
        let (profile, allow_tools, need_roots) = match &session {
            Some(s) => {
                let st = s.state.lock().await;
                let need = !st.explicit_workspace
                    && st.supports_roots
                    && (st.workspace.is_none() || st.workspace_dirty);
                (
                    st.profile.unwrap_or(ToolProfile::All),
                    st.allow_tools.clone(),
                    need,
                )
            }
            None => (
                state.cfg.default_profile.unwrap_or(ToolProfile::All),
                state.cfg.default_allow_tools.clone(),
                false,
            ),
        };
        let resp = build_filtered_tools_list(
            rpc_req.id,
            profile,
            allow_tools.as_ref(),
            &NoopProProvider,
        );

        if need_roots && accept_includes_sse(&req.headers) {
            if let Some(ref s) = session {
                if write_sse_headers(writer, &s.id).await.is_err() {
                    return false;
                }
                let _ = request_roots_over_post_sse(s, writer).await;
                let json = serde_json::to_string(&resp).unwrap_or_default();
                let _ = write_sse_event(writer, &json).await;
                return false;
            }
        }

        let bytes = serde_json::to_vec(&resp).unwrap_or_default();
        let extra: Vec<(&str, &str)> = session
            .as_ref()
            .map(|s| vec![("Mcp-Session-Id", s.id.as_str())])
            .unwrap_or_default();
        return write_simple_response(
            writer,
            200,
            "OK",
            Some("application/json"),
            &extra,
            &bytes,
            keep_alive,
        )
        .await
        .is_ok()
            && keep_alive;
    }

    // Tool calls and resource requests: ensure workspace is resolved, then dispatch.
    let mut sse_opened = false;
    let (workspace, profile, allow_tools) = if let Some(ref s) = session {
        let (ws_opt, need_roots, profile, allow_tools) = {
            let st = s.state.lock().await;
            let need = !st.explicit_workspace
                && st.supports_roots
                && (st.workspace.is_none() || st.workspace_dirty);
            (st.workspace.clone(), need, st.profile, st.allow_tools.clone())
        };

        let resolved = if need_roots {
            if accept_includes_sse(&req.headers) {
                if write_sse_headers(writer, &s.id).await.is_err() {
                    return false;
                }
                sse_opened = true;
                request_roots_over_post_sse(s, writer)
                    .await
                    .or(ws_opt)
            } else {
                request_roots_over_get_sse(s).await.or(ws_opt)
            }
        } else {
            ws_opt
        };

        let ws = resolved.unwrap_or_else(|| state.engine.default_workspace());
        (ws, profile, allow_tools)
    } else {
        let query_ws = query
            .get("workspace")
            .filter(|s| !s.trim().is_empty())
            .and_then(|s| parse_file_uri_or_path(s).or_else(|| Some(PathBuf::from(s))))
            .map(normalize_workspace_path);
        (
            query_ws.unwrap_or_else(|| state.engine.default_workspace()),
            state.cfg.default_profile,
            state.cfg.default_allow_tools.clone(),
        )
    };

    let resp = state
        .engine
        .dispatch_request(workspace, rpc_req, profile, allow_tools.as_ref())
        .await;

    if sse_opened {
        if let Some(resp) = resp {
            let json = serde_json::to_string(&resp).unwrap_or_default();
            let _ = write_sse_event(writer, &json).await;
        }
        return false;
    }

    let extra: Vec<(&str, &str)> = session
        .as_ref()
        .map(|s| vec![("Mcp-Session-Id", s.id.as_str())])
        .unwrap_or_default();

    match resp {
        Some(resp) => {
            let bytes = serde_json::to_vec(&resp).unwrap_or_default();
            write_simple_response(
                writer,
                200,
                "OK",
                Some("application/json"),
                &extra,
                &bytes,
                keep_alive,
            )
            .await
            .is_ok()
                && keep_alive
        }
        None => {
            write_simple_response(writer, 202, "Accepted", None, &extra, &[], keep_alive)
                .await
                .is_ok()
                && keep_alive
        }
    }
}

async fn request_roots_over_post_sse(
    session: &Arc<HttpSession>,
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
) -> Option<PathBuf> {
    let req_id = session.next_req_id();
    let (tx, rx) = oneshot::channel();
    {
        let mut st = session.state.lock().await;
        // Another concurrent response may have already populated workspace.
        if st.workspace.is_some() && !st.workspace_dirty {
            return st.workspace.clone();
        }
        st.pending_roots.insert(req_id, tx);
    }

    let roots_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "roots/list"
    })
    .to_string();

    if write_sse_event(writer, &roots_req).await.is_err() {
        session.state.lock().await.pending_roots.remove(&req_id);
        return None;
    }

    match tokio::time::timeout(ROOTS_LIST_TIMEOUT, rx).await {
        Ok(Ok(ws)) => ws,
        _ => {
            session.state.lock().await.pending_roots.remove(&req_id);
            session.state.lock().await.workspace.clone()
        }
    }
}

async fn request_roots_over_get_sse(session: &Arc<HttpSession>) -> Option<PathBuf> {
    let req_id = session.next_req_id();
    let (tx, rx) = oneshot::channel();
    let sse_tx = {
        let mut st = session.state.lock().await;
        if st.workspace.is_some() && !st.workspace_dirty {
            return st.workspace.clone();
        }
        let Some(sse) = st.sse_tx.clone() else {
            return st.workspace.clone();
        };
        st.pending_roots.insert(req_id, tx);
        sse
    };

    let roots_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "roots/list"
    })
    .to_string();

    if sse_tx.send(roots_req).await.is_err() {
        session.state.lock().await.pending_roots.remove(&req_id);
        return None;
    }

    match tokio::time::timeout(ROOTS_LIST_TIMEOUT, rx).await {
        Ok(Ok(ws)) => ws,
        _ => {
            session.state.lock().await.pending_roots.remove(&req_id);
            session.state.lock().await.workspace.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::engine::{new_engine_for_http, EngineConfig};
    use codegraph_memory::EmbeddingBackend;

    #[test]
    fn host_and_origin_validation_blocks_non_loopback() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("127.0.0.1:47891"));
        assert!(is_loopback_host("localhost:47891"));
        assert!(is_loopback_host("LOCALHOST"));
        assert!(is_loopback_host("[::1]:47891"));
        assert!(is_loopback_host("[::1]"));
        assert!(!is_loopback_host("evil.com"));
        assert!(!is_loopback_host("127.0.0.1.evil.com"));
        assert!(!is_loopback_host("localhost:abc"));
        assert!(!is_loopback_host(""));

        assert!(is_loopback_origin("http://127.0.0.1:47891"));
        assert!(is_loopback_origin("http://localhost:3000"));
        assert!(is_loopback_origin("https://[::1]:443"));
        assert!(!is_loopback_origin("http://localhost.evil.com"));
        assert!(!is_loopback_origin("http://evil.com"));
        assert!(!is_loopback_origin("http://localhost:3000/path"));
        assert!(!is_loopback_origin("file://localhost"));
    }

    #[test]
    fn bearer_auth_checks_constant_time() {
        let mut h = HashMap::new();
        assert!(is_authorized(&h, None));
        assert!(!is_authorized(&h, Some("secret-123")));

        h.insert("authorization".into(), "Bearer secret-123".into());
        assert!(is_authorized(&h, Some("secret-123")));
        assert!(!is_authorized(&h, Some("secret-124")));
        assert!(!is_authorized(&h, Some("secret-12")));

        h.insert("authorization".into(), "bearer secret-123".into());
        assert!(is_authorized(&h, Some("secret-123")));

        h.insert("authorization".into(), "Basic secret-123".into());
        assert!(!is_authorized(&h, Some("secret-123")));
    }

    #[test]
    fn query_parsing_decodes_workspace_without_corrupting_plus() {
        let (path, q) = parse_target("/mcp?workspace=C%3A%2Fmy%20c%2B%2B%2Fproj&profile=core");
        assert_eq!(path, "/mcp");
        assert_eq!(q.get("workspace").map(String::as_str), Some("C:/my c++/proj"));
        assert_eq!(q.get("profile").map(String::as_str), Some("core"));
    }

    async fn send_raw(addr: std::net::SocketAddr, raw: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(raw.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        let mut buf = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut buf)).await;
        String::from_utf8_lossy(&buf).into_owned()
    }

    async fn spawn_test_server(
        token: Option<&str>,
    ) -> (std::net::SocketAddr, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let engine = new_engine_for_http(EngineConfig {
            socket_path: dir.path().join("cg.sock"),
            embedding_model: EmbeddingBackend::default(),
            exclude_dirs: vec![],
            max_files: 50,
            full_body_embedding: false,
            split_identifiers: false,
            graph_only: true,
            seeds: vec![],
        });
        let cfg = HttpConfig {
            bind_addr: addr.to_string(),
            bearer_token: token.map(String::from),
            default_profile: None,
            default_allow_tools: None,
        };
        tokio::spawn(async move {
            let _ = serve_listener(listener, engine, cfg).await;
        });
        (addr, dir)
    }

    #[tokio::test]
    async fn probes_and_auth_and_dns_rebinding_checks_work() {
        let (addr, _dir) = spawn_test_server(Some("tok-xyz")).await;

        // HEAD / works without auth
        let resp = send_raw(
            addr,
            &format!("HEAD / HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 204 No Content"), "got: {resp}");

        // /.well-known returns 404 without auth
        let resp = send_raw(
            addr,
            &format!(
                "GET /.well-known/oauth-protected-resource HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 404 Not Found"), "got: {resp}");

        // /mcp without token -> 401
        let resp = send_raw(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 401 Unauthorized"), "got: {resp}");

        // /mcp with non-loopback Host -> 403
        let resp = send_raw(
            addr,
            "POST /mcp HTTP/1.1\r\nHost: evil.example\r\nAuthorization: Bearer tok-xyz\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "got: {resp}");

        // /mcp with non-loopback Origin -> 403
        let resp = send_raw(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer tok-xyz\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "got: {resp}");
    }

    #[tokio::test]
    async fn full_mcp_lifecycle_with_roots_list_over_post_sse_and_delete() {
        let (addr, dir) = spawn_test_server(Some("tok-abc")).await;

        // Create a tiny Rust project in tempdir to verify roots/list routing!
        let ws = dir.path().join("demo_proj");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(
            ws.join("lib.rs"),
            "pub fn unique_http_probe_symbol() -> i32 { 42 }\n",
        )
        .unwrap();

        // 1. initialize
        let init_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": { "roots": { "listChanged": true } },
                "clientInfo": { "name": "test-client", "version": "1.0" }
            }
        })
        .to_string();
        let init_resp = send_raw(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer tok-abc\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                init_body.len(),
                init_body
            ),
        )
        .await;
        assert!(init_resp.starts_with("HTTP/1.1 200 OK"), "got: {init_resp}");
        assert!(init_resp.contains("\"protocolVersion\":\"2025-11-25\""));
        let session_id = init_resp
            .lines()
            .find_map(|l| l.strip_prefix("Mcp-Session-Id: "))
            .expect("Mcp-Session-Id header")
            .trim()
            .to_string();

        // 2. tools/list with Accept: text/event-stream -> server asks roots/list
        let list_body = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
        let mut sse_stream = TcpStream::connect(addr).await.unwrap();
        let req_str = format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer tok-abc\r\nAccept: application/json, text/event-stream\r\nMcp-Session-Id: {session_id}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            list_body.len(),
            list_body
        );
        sse_stream.write_all(req_str.as_bytes()).await.unwrap();
        sse_stream.flush().await.unwrap();

        let mut sse_reader = BufReader::new(sse_stream);
        // Read response headers
        loop {
            let mut line = String::new();
            sse_reader.read_line(&mut line).await.unwrap();
            if line.trim().is_empty() {
                break;
            }
        }
        // Read first SSE event (roots/list request)
        let mut roots_req_id = None;
        loop {
            let mut line = String::new();
            sse_reader.read_line(&mut line).await.unwrap();
            if let Some(data) = line.strip_prefix("data: ") {
                let v: Value = serde_json::from_str(data.trim()).unwrap();
                assert_eq!(v["method"], "roots/list");
                roots_req_id = Some(v["id"].clone());
                break;
            }
        }
        let roots_req_id = roots_req_id.unwrap();

        // Reply to roots/list on a second POST /mcp
        let ws_uri = format!(
            "file:///{}",
            ws.to_string_lossy().replace('\\', "/").trim_start_matches('/')
        );
        let roots_reply = serde_json::json!({
            "jsonrpc": "2.0",
            "id": roots_req_id,
            "result": { "roots": [{ "uri": ws_uri }] }
        })
        .to_string();
        let ack = send_raw(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer tok-abc\r\nMcp-Session-Id: {session_id}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                roots_reply.len(),
                roots_reply
            ),
        )
        .await;
        assert!(ack.starts_with("HTTP/1.1 202 Accepted"), "got: {ack}");

        // Now read the rest of the tools/list SSE stream
        let mut rest = String::new();
        sse_reader.read_to_string(&mut rest).await.unwrap();
        assert!(
            rest.contains("codegraph_symbol_search"),
            "expected tools/list reply in SSE, got: {rest}"
        );

        // 3. tools/call search for our unique symbol in the roots/list workspace!
        let call_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "codegraph_symbol_search",
                "arguments": { "query": "unique_http_probe_symbol", "compact": true }
            }
        })
        .to_string();
        let call_resp = send_raw(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer tok-abc\r\nAccept: application/json, text/event-stream\r\nMcp-Session-Id: {session_id}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                call_body.len(),
                call_body
            ),
        )
        .await;
        assert!(call_resp.starts_with("HTTP/1.1 200 OK"), "got: {call_resp}");
        assert!(
            call_resp.contains("unique_http_probe_symbol"),
            "expected symbol from roots/list workspace, got: {call_resp}"
        );

        // 4. DELETE /mcp removes session; subsequent DELETE returns 404
        let del1 = send_raw(
            addr,
            &format!(
                "DELETE /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer tok-abc\r\nMcp-Session-Id: {session_id}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(del1.starts_with("HTTP/1.1 200 OK"), "got: {del1}");

        let del2 = send_raw(
            addr,
            &format!(
                "DELETE /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer tok-abc\r\nMcp-Session-Id: {session_id}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(del2.starts_with("HTTP/1.1 404 Not Found"), "got: {del2}");
    }

    #[tokio::test]
    async fn chunked_post_body_is_supported() {
        let (addr, _dir) = spawn_test_server(None).await;
        let payload = r#"{"jsonrpc":"2.0","id":9,"method":"ping","params":{}}"#;
        let chunked = format!("{:x}\r\n{}\r\n0\r\n\r\n", payload.len(), payload);
        let resp = send_raw(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{chunked}"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "got: {resp}");
        assert!(resp.contains("\"id\":9"), "got: {resp}");
    }
}
