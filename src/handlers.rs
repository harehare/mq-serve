use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::UNIX_EPOCH,
};

use rayon::prelude::*;

use axum::{
    Json,
    body::Body,
    extract::{
        Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use notify::{RecommendedWatcher, Watcher};
use rust_embed::RustEmbed;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tracing::debug;

use crate::query::{execute_query, query_files};
use crate::security::HostPolicy;
use crate::session::save_session;
use crate::watcher::{collect_markdown_files, recursive_mode};

#[derive(RustEmbed)]
#[folder = "assets/dist/"]
struct FrontendAssets;

pub async fn serve_asset(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };

    match FrontendAssets::get(path) {
        Some(content) => {
            let mime = mime_guess::from_path(path)
                .first_or_octet_stream()
                .to_string();
            Response::builder()
                .header(header::CONTENT_TYPE, mime)
                .body(Body::from(content.data.into_owned()))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        None => {
            // SPA fallback: serve index.html for unknown paths
            match FrontendAssets::get("index.html") {
                Some(content) => Response::builder()
                    .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                    .body(Body::from(content.data.into_owned()))
                    .unwrap_or_else(|_| StatusCode::NOT_FOUND.into_response()),
                None => (StatusCode::NOT_FOUND, "Not found").into_response(),
            }
        }
    }
}

pub struct AppState {
    /// Include roots (files or directories) supplied at startup or via /api/add.
    pub paths: Arc<std::sync::RwLock<Vec<PathBuf>>>,
    /// Custom display names for roots, assigned via `-t/--target` or /api/add.
    pub targets: Arc<std::sync::RwLock<HashMap<String, String>>>,
    pub watch_tx: broadcast::Sender<String>,
    pub connection_count: Arc<AtomicUsize>,
    /// Live watcher – held behind a Mutex so /api/add can register new paths.
    pub watcher: Option<Arc<Mutex<RecommendedWatcher>>>,
    pub port: u16,
    /// Needed to spawn a replacement process on /api/restart.
    pub bind: String,
    pub no_watch: bool,
    pub no_ignore: bool,
    pub no_recursive: bool,
    pub allow_remote_access: bool,
    /// Extra `Host` names given with `--allowed-host`.
    pub allowed_hosts: Vec<String>,
    pub host_policy: HostPolicy,
    /// Secret required to change the served paths.
    pub token: String,
    /// Task-list checkbox state toggled in the browser, per file path.
    /// Kept in memory only, so it disappears when the server exits.
    pub checks: Mutex<HashMap<String, HashMap<usize, bool>>>,
}

fn persist(state: &AppState) {
    let paths = state.paths.read().unwrap().clone();
    let targets = state.targets.read().unwrap().clone();
    save_session(state.port, &paths, &targets);
}

// ── /api/status ───────────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct StatusResponse {
    pub name: &'static str,
    pub version: &'static str,
    pub pid: u32,
    pub file_count: usize,
}

pub async fn get_status(State(state): State<Arc<AppState>>) -> Json<StatusResponse> {
    let paths = state.paths.read().unwrap().clone();
    let file_count = collect_markdown_files(&paths).len();
    Json(StatusResponse {
        name: "mq-serve",
        version: env!("CARGO_PKG_VERSION"),
        pid: std::process::id(),
        file_count,
    })
}

// ── /api/add ──────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct AddRequest {
    pub paths: Vec<String>,
    #[serde(default)]
    pub target: Option<String>,
}

pub async fn add_files(
    State(state): State<Arc<AppState>>,
    Json(req): Json<AddRequest>,
) -> StatusCode {
    let new_paths: Vec<PathBuf> = req
        .paths
        .iter()
        .map(|s| crate::paths::normalize(&PathBuf::from(s)))
        .collect();

    {
        let mut paths = state.paths.write().unwrap();
        let existing: HashSet<PathBuf> = paths.iter().cloned().collect();
        for p in &new_paths {
            if !existing.contains(p) {
                paths.push(p.clone());
                if let Some(watcher) = &state.watcher {
                    let mut w = watcher.lock().unwrap();
                    let _ = w.watch(&crate::paths::watch_target(p), recursive_mode(p));
                }
            }
        }
    } // RwLock released before any further work

    if let Some(target) = &req.target {
        let mut targets = state.targets.write().unwrap();
        for p in &new_paths {
            targets.insert(p.to_string_lossy().into_owned(), target.clone());
        }
    }

    persist(&state);

    // Notify connected clients to refresh the file list.
    let msg = serde_json::json!({ "type": "reload" }).to_string();
    let _ = state.watch_tx.send(msg);

    StatusCode::OK
}

#[derive(Deserialize)]
pub struct RemoveRequest {
    pub paths: Vec<String>,
}

pub async fn remove_files(
    State(state): State<Arc<AppState>>,
    Json(req): Json<RemoveRequest>,
) -> StatusCode {
    let remove_paths: HashSet<PathBuf> = req
        .paths
        .iter()
        .map(|s| crate::paths::normalize(&PathBuf::from(s)))
        .collect();

    {
        let mut paths = state.paths.write().unwrap();
        paths.retain(|p| !remove_paths.contains(p));
        if let Some(watcher) = &state.watcher {
            let mut w = watcher.lock().unwrap();
            for p in &remove_paths {
                let _ = w.unwatch(&crate::paths::watch_target(p));
            }
        }
    }

    {
        let mut targets = state.targets.write().unwrap();
        for p in &remove_paths {
            targets.remove(&p.to_string_lossy().into_owned());
        }
    }

    persist(&state);

    let msg = serde_json::json!({ "type": "reload" }).to_string();
    let _ = state.watch_tx.send(msg);

    StatusCode::OK
}

// ── /api/files ────────────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct FileEntry {
    pub path: String,
    pub name: String,
    pub modified: Option<u64>,
    pub title: Option<String>,
}

#[derive(Serialize)]
pub struct FileGroup {
    pub root: String,
    /// Directory the sidebar tree is built relative to. Only set for glob
    /// patterns, where `root` is the pattern itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    pub name: String,
    pub files: Vec<FileEntry>,
}

#[derive(Serialize)]
pub struct GroupsResponse {
    pub groups: Vec<FileGroup>,
}

fn extract_first_heading(path: &PathBuf) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    let mut lines = content.lines().peekable();

    // Skip YAML frontmatter if present
    if lines.peek() == Some(&"---") {
        lines.next();
        for line in lines.by_ref() {
            if line.trim() == "---" {
                break;
            }
        }
    }

    // Find first # heading
    for line in lines {
        if let Some(heading) = line.trim().strip_prefix("# ") {
            return Some(heading.trim().to_string());
        }
    }
    None
}

pub async fn list_files(State(state): State<Arc<AppState>>) -> Json<GroupsResponse> {
    let paths = state.paths.read().unwrap().clone();
    let targets = state.targets.read().unwrap().clone();
    let groups = tokio::task::spawn_blocking(move || {
        paths
            .iter()
            .map(|root| {
                let name = targets
                    .get(&root.to_string_lossy().into_owned())
                    .cloned()
                    .or_else(|| crate::paths::display_name(root))
                    .unwrap_or_else(|| root.to_string_lossy().into_owned());

                let mut files: Vec<FileEntry> = collect_markdown_files(std::slice::from_ref(root))
                    .into_par_iter()
                    .map(|p| {
                        let modified = p
                            .metadata()
                            .ok()
                            .and_then(|m| m.modified().ok())
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs());
                        let fname = p
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let title = extract_first_heading(&p);
                        FileEntry {
                            path: p.to_string_lossy().into_owned(),
                            name: fname,
                            modified,
                            title,
                        }
                    })
                    .collect();

                files.sort_by(|a, b| a.name.cmp(&b.name));

                let base = crate::paths::is_pattern(root).then(|| {
                    crate::paths::pattern_base(root)
                        .to_string_lossy()
                        .into_owned()
                });

                FileGroup {
                    root: root.to_string_lossy().into_owned(),
                    base,
                    name,
                    files,
                }
            })
            .collect()
    })
    .await
    .unwrap_or_default();

    Json(GroupsResponse { groups })
}

// ── GET /api/file?path=... ────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct FileQuery {
    pub path: String,
}

async fn read_allowed_file(state: &AppState, path: &str) -> Result<String, (StatusCode, String)> {
    let path = PathBuf::from(path);
    let paths = state.paths.read().unwrap().clone();
    let path_check = path.clone();

    let is_allowed =
        tokio::task::spawn_blocking(move || collect_markdown_files(&paths).contains(&path_check))
            .await
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "internal error".into()))?;

    if !is_allowed {
        return Err((StatusCode::FORBIDDEN, "access denied".into()));
    }

    tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, e.to_string()))
}

pub async fn get_file(
    State(state): State<Arc<AppState>>,
    Query(params): Query<FileQuery>,
) -> Result<String, (StatusCode, String)> {
    read_allowed_file(&state, &params.path).await
}

// ── /api/checks ───────────────────────────────────────────────────────────────

pub async fn get_checks(
    State(state): State<Arc<AppState>>,
    Query(params): Query<FileQuery>,
) -> Json<HashMap<usize, bool>> {
    let checks = state.checks.lock().unwrap();
    Json(checks.get(&params.path).cloned().unwrap_or_default())
}

#[derive(Deserialize)]
pub struct CheckRequest {
    pub path: String,
    pub index: usize,
    pub checked: bool,
}

pub async fn set_check(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CheckRequest>,
) -> StatusCode {
    state
        .checks
        .lock()
        .unwrap()
        .entry(req.path)
        .or_default()
        .insert(req.index, req.checked);
    StatusCode::NO_CONTENT
}

// ── POST /api/query ───────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct QueryRequest {
    /// Markdown to query. Takes precedence over `path`.
    #[serde(default)]
    pub content: Option<String>,
    /// A served file to query, as listed by /api/files.
    #[serde(default)]
    pub path: Option<String>,
    pub query: String,
}

#[derive(Serialize)]
pub struct QueryResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn query_error(status: StatusCode, error: String) -> Response {
    (
        status,
        Json(QueryResponse {
            result: None,
            error: Some(error),
        }),
    )
        .into_response()
}

pub async fn run_query(
    State(state): State<Arc<AppState>>,
    Json(req): Json<QueryRequest>,
) -> Response {
    let content = match (req.content, req.path) {
        (Some(content), _) => content,
        (None, Some(path)) => match read_allowed_file(&state, &path).await {
            Ok(content) => content,
            Err((status, msg)) => return query_error(status, msg),
        },
        (None, None) => {
            return query_error(
                StatusCode::BAD_REQUEST,
                "either `content` or `path` is required".into(),
            );
        }
    };

    let query = req.query;
    let result = tokio::task::spawn_blocking(move || execute_query(&content, &query)).await;

    match result {
        Ok(Ok(result)) => Json(QueryResponse {
            result: Some(result),
            error: None,
        })
        .into_response(),
        Ok(Err(e)) => Json(QueryResponse {
            result: None,
            error: Some(e.to_string()),
        })
        .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

// ── POST /api/query-all ───────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct QueryAllRequest {
    pub query: String,
}

pub async fn run_query_all(
    State(state): State<Arc<AppState>>,
    Json(req): Json<QueryAllRequest>,
) -> Response {
    let paths = state.paths.read().unwrap().clone();
    match tokio::task::spawn_blocking(move || query_files(&paths, &req.query)).await {
        Ok(result) => Json(result).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

// ── POST /api/search ──────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct SearchRequest {
    pub query: String,
}

#[derive(Serialize)]
pub struct SearchResult {
    pub path: String,
    pub name: String,
    pub snippet: String,
    pub line: usize,
}

pub async fn search_files(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SearchRequest>,
) -> Json<Vec<SearchResult>> {
    let paths = state.paths.read().unwrap().clone();
    let query_lower = req.query.to_lowercase();
    let files = collect_markdown_files(&paths);
    let mut results: Vec<SearchResult> = Vec::new();

    'outer: for file in files {
        let name = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();

        if let Ok(content) = std::fs::read_to_string(&file) {
            for (i, line) in content.lines().enumerate() {
                if line.to_lowercase().contains(&query_lower) {
                    results.push(SearchResult {
                        path: file.to_string_lossy().into_owned(),
                        name: name.clone(),
                        snippet: line.trim().to_string(),
                        line: i + 1,
                    });
                    if results.len() >= 200 {
                        break 'outer;
                    }
                }
            }
        }
    }

    Json(results)
}

// ── POST /api/restart ─────────────────────────────────────────────────────────

pub async fn restart(State(state): State<Arc<AppState>>) -> StatusCode {
    // Respond immediately, then spawn a replacement and exit. Restart has to
    // spawn its own successor here: this endpoint is also hit directly from
    // the browser's restart button, which has no external process watching
    // to bring the server back up the way the CLI's `--restart` flow does.
    let port = state.port;
    let bind = state.bind.clone();
    let no_watch = state.no_watch;
    let allow_remote_access = state.allow_remote_access;
    let no_ignore = state.no_ignore;
    let no_recursive = state.no_recursive;
    let allowed_hosts = state.allowed_hosts.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        crate::registry::unregister(port);
        let pid = crate::proc::spawn_background(&crate::proc::SpawnOptions {
            port,
            bind: &bind,
            no_watch,
            no_ignore,
            no_recursive,
            allow_remote_access,
            allowed_hosts: &allowed_hosts,
            paths: &[],
            target: None,
        });
        crate::proc::write_pid_file(port, pid);
        std::process::exit(0);
    });
    StatusCode::OK
}

// ── GET /ws ───────────────────────────────────────────────────────────────────

pub async fn ws_handler(ws: WebSocketUpgrade, State(state): State<Arc<AppState>>) -> Response {
    ws.on_upgrade(move |socket| {
        handle_ws(
            socket,
            state.watch_tx.subscribe(),
            state.connection_count.clone(),
        )
    })
}

async fn handle_ws(
    mut socket: WebSocket,
    mut rx: broadcast::Receiver<String>,
    connection_count: Arc<AtomicUsize>,
) {
    connection_count.fetch_add(1, Ordering::SeqCst);

    loop {
        tokio::select! {
            msg = rx.recv() => {
                match msg {
                    Ok(json_msg) => {
                        // Messages are already serialized JSON – forward as-is.
                        debug!("sending ws message: {}", json_msg);
                        if socket.send(Message::Text(json_msg.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                }
            }
            msg = socket.recv() => {
                if msg.is_none() {
                    break;
                }
            }
        }
    }

    // Closing the last tab does NOT shut the server down: it runs as a
    // persistent background daemon until explicitly stopped (--stop/--stop-all).
    connection_count.fetch_sub(1, Ordering::SeqCst);
}
