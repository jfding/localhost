//! Black-box integration tests: spin up a mock backend on a free port,
//! point the proxy at it, drive curl-style requests through the proxy
//! via `reqwest`, and assert routing, headers, errors, and hot reload.

use arc_swap::ArcSwap;
use bytes::Bytes;
use http_body_util::Full;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use localhost::loader::{load_from_path, spawn_watcher, ConfigHandle};
use localhost::proxy;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

/// Spawn a tiny HTTP server that echoes the request method, path, and selected headers.
async fn spawn_mock_backend() -> SocketAddr {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { break };
            tokio::spawn(async move {
                let _ = http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(|req: Request<hyper::body::Incoming>| async move {
                            let method = req.method().clone();
                            let path = req.uri().path().to_string();
                            let auth = req
                                .headers()
                                .get("authorization")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_string();
                            let xff = req
                                .headers()
                                .get("x-forwarded-for")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_string();
                            let body = format!("{method} {path} auth={auth} xff={xff}");
                            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(body))))
                        }),
                    )
                    .await;
            });
        }
    });
    addr
}

/// Spawn the proxy on the configured port using the given config TOML.
async fn spawn_proxy(config_toml: &str) -> (SocketAddr, tempfile::TempDir, ConfigHandle) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cfg.toml");
    std::fs::write(&path, config_toml).unwrap();
    let loaded = load_from_path(&path).unwrap();
    let listen: SocketAddr = loaded.config.server.listen.parse().unwrap();
    let handle: ConfigHandle = Arc::new(ArcSwap::from(Arc::new(loaded)));
    let watcher = spawn_watcher(path, handle.clone()).unwrap();
    let listener = TcpListener::bind(listen).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle_clone = handle.clone();
    tokio::spawn(async move {
        let _w = watcher; // keep alive for the test lifetime
        loop {
            let Ok((stream, peer)) = listener.accept().await else { break };
            let handle = handle_clone.clone();
            tokio::spawn(async move {
                let _ = http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req| {
                            let handle = handle.clone();
                            async move { proxy::handle(req, handle, peer.ip()).await }
                        }),
                    )
                    .await;
            });
        }
    });
    (addr, dir, handle)
}

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

/// Send a GET to `proxy_addr` with an explicit Host header so dispatch works
/// even though we're connecting by IP.
async fn get_with_host(
    client: &reqwest::Client,
    proxy_addr: SocketAddr,
    host: &str,
    path: &str,
) -> reqwest::Response {
    client
        .get(format!("http://{proxy_addr}{path}"))
        .header("host", host)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn happy_path_forwards_path_and_injects_header() {
    let backend = spawn_mock_backend().await;
    let port = free_port();
    let toml = format!(
        r#"
            [server]
            listen = "127.0.0.1:{port}"

            [services.order-svc]
            host = "order.localhost"
            target = "http://{backend}"
            inject_headers = {{ Authorization = "Bearer injected" }}
        "#
    );
    let (proxy_addr, _dir, _h) = spawn_proxy(&toml).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client = reqwest::Client::new();
    let resp = get_with_host(&client, proxy_addr, "order.localhost", "/customers/42").await;
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    // Path is forwarded verbatim — no prefix stripping.
    assert!(body.contains("/customers/42"), "got: {body}");
    assert!(body.contains("auth=Bearer injected"), "got: {body}");
    assert!(body.contains("xff=127.0.0.1"), "got: {body}");
}

#[tokio::test]
async fn host_lookup_ignores_port_and_case() {
    let backend = spawn_mock_backend().await;
    let port = free_port();
    let toml = format!(
        r#"
            [server]
            listen = "127.0.0.1:{port}"

            [services.svc]
            host = "svc.localhost"
            target = "http://{backend}"
        "#
    );
    let (proxy_addr, _dir, _h) = spawn_proxy(&toml).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client = reqwest::Client::new();
    let r = get_with_host(&client, proxy_addr, "SVC.LOCALHOST:8888", "/ping").await;
    assert_eq!(r.status(), 200);
}

#[tokio::test]
async fn no_rule_returns_404_with_error_header() {
    let port = free_port();
    let toml = format!(
        r#"
            [server]
            listen = "127.0.0.1:{port}"

            [services.only-this]
            host = "only.localhost"
            target = "http://127.0.0.1:1"
        "#
    );
    let (proxy_addr, _dir, _h) = spawn_proxy(&toml).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let client = reqwest::Client::new();
    let resp = get_with_host(&client, proxy_addr, "missing.localhost", "/x").await;
    assert_eq!(resp.status(), 404);
    let hdr = resp.headers().get("x-localhost-error").unwrap();
    assert!(hdr.to_str().unwrap().contains("missing.localhost"));
}

#[tokio::test]
async fn backend_down_returns_502() {
    let port = free_port();
    let bad_port = free_port();
    let toml = format!(
        r#"
            [server]
            listen = "127.0.0.1:{port}"

            [services.dead]
            host = "dead.localhost"
            target = "http://127.0.0.1:{bad_port}"
            timeout_ms = 2000
        "#
    );
    let (proxy_addr, _dir, _h) = spawn_proxy(&toml).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let client = reqwest::Client::new();
    let resp = get_with_host(&client, proxy_addr, "dead.localhost", "/x").await;
    assert_eq!(resp.status(), 502);
    assert!(resp.headers().contains_key("x-localhost-error"));
}

#[tokio::test]
async fn upgrade_request_returns_501() {
    let backend = spawn_mock_backend().await;
    let port = free_port();
    let toml = format!(
        r#"
            [server]
            listen = "127.0.0.1:{port}"

            [services.ws]
            host = "ws.localhost"
            target = "http://{backend}"
        "#
    );
    let (proxy_addr, _dir, _h) = spawn_proxy(&toml).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let resp = reqwest::Client::new()
        .get(format!("http://{proxy_addr}/x"))
        .header("host", "ws.localhost")
        .header("upgrade", "websocket")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 501);
    let hdr = resp.headers().get("x-localhost-error").unwrap();
    assert!(hdr.to_str().unwrap().contains("websocket"));
}

#[tokio::test]
async fn hot_reload_picks_up_new_rules() {
    let backend = spawn_mock_backend().await;
    let port = free_port();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cfg.toml");
    std::fs::write(
        &path,
        format!(
            r#"
                [server]
                listen = "127.0.0.1:{port}"
                [services.old]
                host = "old.localhost"
                target = "http://{backend}"
            "#
        ),
    )
    .unwrap();

    let loaded = load_from_path(&path).unwrap();
    let listen: SocketAddr = loaded.config.server.listen.parse().unwrap();
    let handle: ConfigHandle = Arc::new(ArcSwap::from(Arc::new(loaded)));
    let watcher = spawn_watcher(path.clone(), handle.clone()).unwrap();
    let listener = TcpListener::bind(listen).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let h2 = handle.clone();
    tokio::spawn(async move {
        let _w = watcher;
        loop {
            let Ok((stream, _peer)) = listener.accept().await else { break };
            let h2 = h2.clone();
            tokio::spawn(async move {
                let _ = http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req| {
                            let h2 = h2.clone();
                            async move { proxy::handle(req, h2, IpAddr::V4(Ipv4Addr::LOCALHOST)).await }
                        }),
                    )
                    .await;
            });
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client = reqwest::Client::new();

    // Old rule works
    let r = get_with_host(&client, addr, "old.localhost", "/a").await;
    assert_eq!(r.status(), 200);

    // New rule absent
    let r = get_with_host(&client, addr, "new.localhost", "/a").await;
    assert_eq!(r.status(), 404);

    // Rewrite config
    std::fs::write(
        &path,
        format!(
            r#"
                [server]
                listen = "127.0.0.1:{port}"
                [services.new]
                host = "new.localhost"
                target = "http://{backend}"
            "#
        ),
    )
    .unwrap();

    // Poll for reload
    let mut got = false;
    for _ in 0..40 {
        let r = get_with_host(&client, addr, "new.localhost", "/a").await;
        if r.status() == 200 {
            got = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(got, "hot reload didn't apply new rule within 2s");
}

/// Mock backend that replies with a 302 to an absolute upstream URL.
/// The Location header is exactly what we want the proxy to rewrite.
async fn spawn_redirect_backend() -> SocketAddr {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { break };
            let self_addr = addr;
            tokio::spawn(async move {
                let _ = http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |_req: Request<hyper::body::Incoming>| async move {
                            let loc = format!("http://{self_addr}/dashboard?welcome=1");
                            let resp = Response::builder()
                                .status(302)
                                .header("location", loc)
                                .body(Full::new(Bytes::new()))
                                .unwrap();
                            Ok::<_, Infallible>(resp)
                        }),
                    )
                    .await;
            });
        }
    });
    addr
}

#[tokio::test]
async fn rewrites_location_header_on_3xx() {
    let backend = spawn_redirect_backend().await;
    let port = free_port();
    let toml = format!(
        r#"
            [server]
            listen = "127.0.0.1:{port}"

            [services.shop]
            host = "shop.localhost"
            target = "http://{backend}"
        "#
    );
    let (proxy_addr, _dir, _h) = spawn_proxy(&toml).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // reqwest follows redirects by default; disable so we can inspect the 302 itself.
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let resp = client
        .get(format!("http://{proxy_addr}/login"))
        .header("host", "shop.localhost:8888")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 302);
    let loc = resp.headers().get("location").unwrap().to_str().unwrap();
    // The upstream's Location pointed at `http://<backend>/dashboard?welcome=1`.
    // The proxy must rewrite the host portion to the inbound Host (so the browser stays on the proxy).
    assert!(
        loc.starts_with("http://shop.localhost:8888/dashboard"),
        "expected rewritten Location, got: {loc}"
    );
    assert!(loc.contains("welcome=1"), "query preserved, got: {loc}");
}
