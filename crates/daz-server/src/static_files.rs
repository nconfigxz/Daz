//! Static file handler with the semantics games actually need.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use percent_encoding::percent_decode_str;

use super::ServerState;

const LIVE_CLIENT_TAG: &str = r#"<script src="/__daz/client.js"></script>"#;

pub async fn handler(State(state): State<Arc<ServerState>>, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let decoded = match percent_decode_str(&path).decode_utf8() {
        Ok(d) => d.to_string(),
        Err(_) => return plain(StatusCode::BAD_REQUEST, "bad encoding"),
    };

    // Refuse traversal outright; the join check below is belt and braces.
    if decoded.split('/').any(|seg| seg == "..") {
        return plain(StatusCode::FORBIDDEN, "forbidden");
    }

    let rel = decoded.trim_start_matches('/');
    let fs_path = if rel.is_empty() {
        state.dir.join("index.html")
    } else {
        state.dir.join(rel)
    };

    let meta = match std::fs::metadata(&fs_path) {
        Ok(m) => m,
        Err(_) => return plain(StatusCode::NOT_FOUND, "not found"),
    };

    let fs_path = if meta.is_dir() {
        let idx = fs_path.join("index.html");
        match std::fs::metadata(&idx) {
            Ok(_) => idx,
            // Directory without index: directory-index fallback page.
            Err(_) => return directory_listing(&state, &fs_path, rel),
        }
    } else {
        fs_path
    };

    let bytes = match std::fs::read(&fs_path) {
        Ok(b) => b,
        Err(_) => return plain(StatusCode::NOT_FOUND, "not found"),
    };

    let mime = mime_guess::from_path(&fs_path)
        .first_raw()
        .unwrap_or("application/octet-stream")
        .to_string();

    let is_html = mime == "text/html";
    let body = if is_html {
        inject_live_client(bytes)
    } else {
        bytes
    };

    // Range support (single range; enough for media seeking on Android).
    if let Some(range) = req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(resp) = serve_range(&body, &mime, range) {
            return resp;
        }
    }

    let etag = etag_for(&fs_path, body.len());
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::ETAG, etag)
        .body(Body::from(body))
        .unwrap()
}

/// Inject the live-reload client into HTML just before `</body>` (or append).
fn inject_live_client(bytes: Vec<u8>) -> Vec<u8> {
    let mut html = String::from_utf8_lossy(&bytes).into_owned();
    if html.contains(LIVE_CLIENT_TAG) {
        return html.into_bytes();
    }
    let lower = html.to_lowercase();
    if let Some(pos) = lower.rfind("</body>") {
        html.insert_str(pos, LIVE_CLIENT_TAG);
    } else {
        html.push_str(LIVE_CLIENT_TAG);
    }
    html.into_bytes()
}

fn serve_range(body: &[u8], mime: &str, range: &str) -> Option<Response> {
    let spec = range.strip_prefix("bytes=")?;
    let (start_s, end_s) = spec.split_once('-')?;
    let len = body.len() as u64;
    let (start, end) = if start_s.is_empty() {
        // suffix range: last N bytes
        let n: u64 = end_s.parse().ok()?;
        let s = len.saturating_sub(n);
        (s, len.saturating_sub(1))
    } else {
        let s: u64 = start_s.parse().ok()?;
        if s >= len {
            return Some(
                Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                    .body(Body::empty())
                    .unwrap(),
            );
        }
        let e = if end_s.is_empty() {
            len.saturating_sub(1)
        } else {
            end_s.parse().ok()?
        };
        (s, e.min(len.saturating_sub(1)))
    };
    if start > end || len == 0 {
        return Some(
            Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .body(Body::empty())
                .unwrap(),
        );
    }
    let slice = body[start as usize..=(end as usize)].to_vec();
    Some(
        Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_TYPE, mime)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from(slice))
            .unwrap(),
    )
}

fn etag_for(path: &std::path::Path, len: usize) -> String {
    let mtime = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("W/\"{len:x}-{mtime:x}\"")
}

/// Minimal directory-index fallback so agents can browse generated folders.
fn directory_listing(_state: &Arc<ServerState>, fs_path: &std::path::Path, rel: &str) -> Response {
    let mut rows = String::new();
    if let Ok(entries) = std::fs::read_dir(fs_path) {
        let mut names: Vec<_> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        for name in names {
            let href = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            rows.push_str(&format!("<li><a href=\"/{href}\">{name}</a></li>"));
        }
    }
    let html = format!(
        "<!doctype html><html><head><meta charset='utf-8'><title>Index</title>\
         <style>body{{background:#000;color:#ddd;font-family:system-ui;padding:24px}}\
         a{{color:#7cc4ff}}li{{margin:4px 0}}</style></head>\
         <body><h2>Index of /{rel}</h2><ul>{rows}</ul>\
         <script src=\"/__daz/client.js\"></script></body></html>"
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html")
        .body(Body::from(html))
        .unwrap()
}

fn plain(status: StatusCode, msg: &str) -> Response {
    (status, msg.to_string()).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injects_client_once() {
        let html = b"<html><body><h1>hi</h1></body></html>".to_vec();
        let out = inject_live_client(html);
        let s = String::from_utf8(out).unwrap();
        assert_eq!(s.matches("/__daz/client.js").count(), 1);
        assert!(s.rfind("</body>").unwrap() > s.find("/__daz/client.js").unwrap());
        let twice = inject_live_client(
            String::from_utf8(inject_live_client(b"<html><body></body></html>".to_vec()))
                .unwrap()
                .into_bytes(),
        );
        assert_eq!(
            String::from_utf8(twice)
                .unwrap()
                .matches("client.js")
                .count(),
            1
        );
    }

    #[test]
    fn injects_when_no_body_tag() {
        let out = inject_live_client(b"<p>fragment</p>".to_vec());
        assert!(String::from_utf8(out).unwrap().ends_with(LIVE_CLIENT_TAG));
    }

    #[test]
    fn range_slices() {
        let body = b"0123456789";
        let resp = serve_range(body, "text/plain", "bytes=2-5").unwrap();
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        let cr = resp
            .headers()
            .get(header::CONTENT_RANGE)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(cr, "bytes 2-5/10");
        let suffix = serve_range(body, "text/plain", "bytes=-3").unwrap();
        assert_eq!(suffix.status(), StatusCode::PARTIAL_CONTENT);
        let unsat = serve_range(body, "text/plain", "bytes=50-60").unwrap();
        assert_eq!(unsat.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    }
}
