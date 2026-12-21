use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex, atomic::AtomicUsize},
};

use axum::{
    Router, middleware,
    routing::{get, post},
};
use tokio::{signal, sync::broadcast};
use tracing::info;

use crate::{
    handlers::{
        AppState, add_files, get_checks, get_file, get_status, list_files, remove_files, restart, run_query,
        run_query_all, search_files, serve_asset, set_check, ws_handler,
    },
    registry,
    security::{HostPolicy, generate_token, guard_origin, require_token, write_token_file},
    session::{load_session, save_session},
    watcher::spawn_watcher,
};

fn is_loopback(bind: &str) -> bool {
    matches!(bind, "127.0.0.1" | "localhost" | "::1")
}

#[allow(clippy::too_many_arguments)]
pub async fn start(
    paths: Vec<PathBuf>,
    port: u16,
    bind: &str,
    no_open: bool,
    no_watch: bool,
    target: Option<String>,
    allow_remote_access: bool,
    no_ignore: bool,
    no_recursive: bool,
    allowed_hosts: Vec<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    if !is_loopback(bind) && !allow_remote_access {
        return Err(format!(
            "refusing to bind to non-loopback address {} without --dangerously-allow-remote\n\
             mq-serve has no authentication; anyone who can reach this address can read your files.",
            bind
        )
        .into());
    }

    // Merge session-persisted paths with command-line paths (session first).
    // If nothing is provided at all, fall back to the current directory.
    let (mut merged, mut targets): (Vec<PathBuf>, HashMap<String, String>) = load_session(port);
    let existing_set: HashSet<PathBuf> = merged.iter().cloned().collect();
    let mut new_canonical_paths = Vec::new();
    for p in paths {
        let canonical = crate::paths::normalize(&p);
        if !existing_set.contains(&canonical) {
            merged.push(canonical.clone());
            new_canonical_paths.push(canonical);
        }
    }
    if merged.is_empty() {
        merged.push(std::env::current_dir().unwrap_or_default());
    }
    if let Some(target) = target {
        for p in &new_canonical_paths {
            targets.insert(p.to_string_lossy().into_owned(), target.clone());
        }
    }

    crate::watcher::configure_scan(no_ignore, no_recursive);

    let (watch_tx, _) = broadcast::channel::<String>(128);

    let watcher = if !no_watch {
        let w = spawn_watcher(&merged, watch_tx.clone())
            .map_err(|e| format!("Failed to start watcher: {}", e))?;
        Some(Arc::new(Mutex::new(w)))
    } else {
        None
    };

    let paths_arc = Arc::new(std::sync::RwLock::new(merged.clone()));
    let targets_arc = Arc::new(std::sync::RwLock::new(targets.clone()));

    let state = Arc::new(AppState {
        paths: paths_arc,
        targets: targets_arc,
        watch_tx,
        connection_count: Arc::new(AtomicUsize::new(0)),
        watcher,
        port,
        bind: bind.to_string(),
        no_watch,
        no_ignore,
        no_recursive,
        allow_remote_access,
        host_policy: HostPolicy::new(bind, &allowed_hosts),
        allowed_hosts,
        token: generate_token()?,
        checks: Mutex::new(HashMap::new()),
    });

    save_session(port, &merged, &targets);
    registry::register(port, std::process::id(), bind);

    let token = state.token.clone();
    let protected = Router::new()
        .route("/api/add", post(add_files))
        .route("/api/remove", post(remove_files))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_token));

    let app = Router::new()
        .merge(protected)
        .route("/api/status", get(get_status))
        .route("/api/files", get(list_files))
        .route("/api/file", get(get_file))
        .route("/api/checks", get(get_checks).post(set_check))
        .route("/api/query", post(run_query))
        .route("/api/query-all", post(run_query_all))
        .route("/api/search", post(search_files))
        .route("/api/restart", post(restart))
        .route("/ws", get(ws_handler))
        .fallback(serve_asset)
        .layer(middleware::from_fn_with_state(state.clone(), guard_origin))
        .with_state(state);

    let addr: SocketAddr = format!("{}:{}", bind, port).parse()?;
    let display_host = if bind == "0.0.0.0" { "localhost" } else { bind };
    let url = format!("http://{}:{}", display_host, port);

    // On /api/restart the replacement process is spawned before the old one
    // has released the port, so give it a few seconds to become free.
    let listener = bind_with_retry(addr).await?;

    // Written only once the port is ours, so that a failed start cannot clobber
    // the token of the server already listening there.
    write_token_file(port, &token)?;

    info!("mq-serve listening on {}", addr);
    println!("mq-serve: serving at {} (pid {})", url, std::process::id());
    println!("Press Ctrl+C to stop.");

    if !no_open {
        let url_clone = url.clone();
        tokio::spawn(async move {
            // Small delay so the listener is definitely ready before the browser hits it.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            if let Err(e) = open::that(&url_clone) {
                tracing::warn!("Failed to open browser: {}", e);
            }
        });
    }

    tokio::spawn(async move {
        shutdown_signal().await;
        println!("\nShutting down.");
        registry::unregister(port);
        std::process::exit(0);
    });

    axum::serve(listener, app).await?;

    Ok(())
}

async fn bind_with_retry(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    let mut last_err = None;
    for _ in 0..20 {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => return Ok(listener),
            Err(e) => {
                last_err = Some(e);
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
    }
    Err(last_err.unwrap())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
