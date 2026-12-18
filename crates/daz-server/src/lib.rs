//! daz-server: every game runs on its own loopback origin — never `file://`.
//!
//! One server per session, bound to `127.0.0.1` on an ephemeral port:
//! correct MIME types, range requests (audio/video seeking), ES modules and
//! WASM work out of the box, and a WebSocket channel at `/__daz/live`
//! carries hot-apply ops so edits land while the game keeps its state.

pub mod live;
pub mod static_files;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use daz_core::error::{CoreError, CoreResult};
use tokio::sync::{broadcast, oneshot};

pub struct ServerState {
    pub dir: PathBuf,
    pub reload_tx: broadcast::Sender<String>,
}

/// Handle to a running per-session server.
pub struct ServerHandle {
    pub port: u16,
    reload_tx: broadcast::Sender<String>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    pub addr: SocketAddr,
}

impl ServerHandle {
    /// Push a hot-apply message (JSON: `{"ops": [...]}`) to every connected
    /// game view. Returns the number of live receivers.
    pub fn hot_apply(&self, ops_json: &str) -> usize {
        self.reload_tx.send(ops_json.to_string()).unwrap_or(0)
    }

    pub fn receivers(&self) -> usize {
        self.reload_tx.receiver_count()
    }

    pub fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Bind and serve `dir` on a random free loopback port.
pub async fn serve(dir: PathBuf) -> CoreResult<ServerHandle> {
    std::fs::create_dir_all(&dir)?;
    let (reload_tx, _) = broadcast::channel(64);
    let state = Arc::new(ServerState {
        dir,
        reload_tx: reload_tx.clone(),
    });

    let app = axum::Router::new()
        .route("/__daz/live", axum::routing::get(live::ws_handler))
        .route("/__daz/client.js", axum::routing::get(live::client_js))
        .fallback(axum::routing::get(static_files::handler))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| CoreError::Other(format!("bind: {e}")))?;
    let addr = listener
        .local_addr()
        .map_err(|e| CoreError::Other(format!("addr: {e}")))?;
    let port = addr.port();

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await;
    });

    tracing::info!(port, "game server started");
    Ok(ServerHandle {
        port,
        reload_tx,
        shutdown_tx: Some(shutdown_tx),
        addr,
    })
}
