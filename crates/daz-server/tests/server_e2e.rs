//! End-to-end server tests: static semantics, ranges, injection, live WS.

use daz_server::{serve, ServerHandle};
use std::path::PathBuf;
use std::time::Duration;

async fn temp_project(tag: &str) -> (PathBuf, ServerHandle) {
    let dir = std::env::temp_dir().join(format!(
        "daz_srv_e2e_{}_{}_{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let handle = serve(dir.clone()).await.unwrap();
    (dir, handle)
}

fn base_url(handle: &ServerHandle) -> String {
    format!("http://127.0.0.1:{}", handle.port)
}

async fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

#[tokio::test]
async fn serves_index_with_injected_client() {
    let (dir, handle) = temp_project("inject").await;
    std::fs::write(dir.join("index.html"), "<html><body>game</body></html>").unwrap();
    let res = client().await.get(base_url(&handle)).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert!(res.headers()["content-type"]
        .to_str()
        .unwrap()
        .starts_with("text/html"));
    let body = res.text().await.unwrap();
    assert!(body.contains("game"));
    assert!(body.contains("/__daz/client.js"));
    handle.shutdown();
}

#[tokio::test]
async fn serves_css_without_injection_and_missing_is_404() {
    let (dir, handle) = temp_project("mime").await;
    std::fs::write(dir.join("style.css"), "body{color:red}").unwrap();
    let c = client().await;

    let res = c
        .get(format!("{}/style.css", base_url(&handle)))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert!(res.headers()["content-type"]
        .to_str()
        .unwrap()
        .starts_with("text/css"));
    assert!(!res.text().await.unwrap().contains("client.js"));

    let missing = c
        .get(format!("{}/nope.js", base_url(&handle)))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    handle.shutdown();
}

#[tokio::test]
async fn range_requests_return_206_slices() {
    let (dir, handle) = temp_project("range").await;
    std::fs::write(dir.join("data.bin"), b"0123456789").unwrap();
    let res = client()
        .await
        .get(format!("{}/data.bin", base_url(&handle)))
        .header("range", "bytes=2-5")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 206);
    assert_eq!(
        res.headers()["content-range"].to_str().unwrap(),
        "bytes 2-5/10"
    );
    assert_eq!(res.bytes().await.unwrap(), b"2345".as_slice());
    handle.shutdown();
}

#[tokio::test]
async fn traversal_is_refused() {
    let (_dir, handle) = temp_project("traversal").await;
    let res = client()
        .await
        .get(format!("{}/..%2f..%2fetc%2fpasswd", base_url(&handle)))
        .send()
        .await
        .unwrap();
    assert!(
        res.status() == 403 || res.status() == 404,
        "must not leak files"
    );
    handle.shutdown();
}

#[tokio::test]
async fn directory_listing_fallback() {
    let (dir, handle) = temp_project("listing").await;
    std::fs::create_dir_all(dir.join("assets")).unwrap();
    std::fs::write(dir.join("assets/sprite.png"), b"png").unwrap();
    let res = client()
        .await
        .get(format!("{}/assets", base_url(&handle)))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let body = res.text().await.unwrap();
    assert!(body.contains("sprite.png"));
    handle.shutdown();
}

#[tokio::test]
async fn hot_apply_reaches_websocket_clients() {
    let (dir, handle) = temp_project("ws").await;
    std::fs::write(dir.join("index.html"), "<html><body>x</body></html>").unwrap();
    let url = format!("ws://127.0.0.1:{}/__daz/live", handle.port);
    let (mut ws, _resp) = tokio_tungstenite::connect_async(url).await.unwrap();

    // Give the subscription a beat, then broadcast.
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(handle.receivers(), 1);
    let ops = r#"{"ops":[{"type":"css","href":"style.css"}]}"#;
    assert_eq!(handle.hot_apply(ops), 1);

    let msg = tokio::time::timeout(Duration::from_secs(5), futures::StreamExt::next(&mut ws))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(msg.to_text().unwrap().contains("style.css"));
    handle.shutdown();
}

#[tokio::test]
async fn client_js_endpoint_serves_script() {
    let (_dir, handle) = temp_project("clientjs").await;
    let res = client()
        .await
        .get(format!("{}/__daz/client.js", base_url(&handle)))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert!(res.headers()["content-type"]
        .to_str()
        .unwrap()
        .contains("javascript"));
    let body = res.text().await.unwrap();
    assert!(body.contains("WebSocket"));
    handle.shutdown();
}

#[tokio::test]
async fn etag_and_head() {
    let (dir, handle) = temp_project("etag").await;
    std::fs::write(dir.join("a.txt"), "hello").unwrap();
    let c = client().await;
    let res = c
        .get(format!("{}/a.txt", base_url(&handle)))
        .send()
        .await
        .unwrap();
    assert!(res.headers().contains_key("etag"));
    let head = c
        .head(format!("{}/a.txt", base_url(&handle)))
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), 200);
    assert_eq!(head.bytes().await.unwrap().len(), 0);
    handle.shutdown();
}
