//! Live-reload WebSocket + the injected client script.
//!
//! Protocol (server → clients): JSON `{"ops": [{"type": "css"|"module"|"reload", "href": "..."}]}`.
//! The client hot-swaps CSS, cache-busts modules, hands everything to
//! `DazShell.dispatchApply` so games can patch their own state, and falls
//! back to a full reload only when nothing else works.

use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use futures::{SinkExt, StreamExt};

use super::ServerState;

pub async fn ws_handler(ws: WebSocketUpgrade, State(state): State<Arc<ServerState>>) -> Response {
    ws.on_upgrade(move |socket| async move { run_socket(socket, state).await })
}

async fn run_socket(socket: WebSocket, state: Arc<ServerState>) {
    let (mut tx, mut rx) = socket.split();
    let mut reload_rx = state.reload_tx.subscribe();

    // Forward reload ops to the browser; ignore client messages we don't
    // need (keep the connection alive by draining).
    loop {
        tokio::select! {
            Ok(ops) = reload_rx.recv() => {
                if tx.send(Message::Text(ops.into())).await.is_err() {
                    break;
                }
            }
            msg = rx.next() => {
                match msg {
                    Some(Ok(Message::Ping(p))) => { let _ = tx.send(Message::Pong(p)).await; }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }
    let _ = tx.close().await;
}

/// The client script injected into every HTML response.
pub const CLIENT_JS: &str = r#"(function () {
  'use strict';
  var backoff = 800;

  function connect() {
    var ws;
    try { ws = new WebSocket('ws://' + location.host + '/__daz/live'); }
    catch (e) { return; }
    ws.onopen = function () { backoff = 800; };
    ws.onmessage = function (ev) {
      var msg;
      try { msg = JSON.parse(ev.data); } catch (e) { return; }
      apply(msg);
    };
    ws.onclose = function () {
      setTimeout(connect, backoff);
      backoff = Math.min(backoff * 2, 5000);
    };
  }

  function bust(url) {
    return url + (url.indexOf('?') >= 0 ? '&' : '?') + 'daz_ts=' + Date.now();
  }

  function swapStylesheet(href) {
    var links = document.querySelectorAll('link[rel="stylesheet"]');
    for (var i = 0; i < links.length; i++) {
      if (links[i].getAttribute('href') === href) {
        var next = document.createElement('link');
        next.rel = 'stylesheet';
        next.href = bust(href);
        next.onload = function () { links[i] && links[i].parentNode && links[i].parentNode.removeChild(links[i]); };
        links[i].parentNode.insertBefore(next, links[i].nextSibling);
        return true;
      }
    }
    return false;
  }

  function reimportModule(href) {
    import(bust(href)).catch(function () { location.reload(); });
  }

  function apply(msg) {
    if (!msg || !msg.ops) return;
    var needsReload = false;
    for (var i = 0; i < msg.ops.length; i++) {
      var op = msg.ops[i];
      try {
        if (op.type === 'css') {
          if (!swapStylesheet(op.href)) needsReload = true;
        } else if (op.type === 'module') {
          reimportModule(op.href);
        } else if (op.type === 'reload') {
          needsReload = true;
        }
      } catch (e) { console.error('[daz] apply failed', op, e); needsReload = true; }
    }
    // Give the game shell a chance to patch state instead of reloading.
    try {
      if (window.DazShell && window.DazShell.dispatchApply(msg)) {
        needsReload = false; // shell consumed the ops
      }
    } catch (e) { /* shell absent */ }
    if (needsReload) location.reload();
  }

  connect();
})();
"#;

pub async fn client_js() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "application/javascript"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        CLIENT_JS,
    )
}
