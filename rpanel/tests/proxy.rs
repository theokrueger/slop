use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{ConnectInfo, Request},
    http::{HeaderMap, Method, StatusCode, header},
    response::IntoResponse,
    routing::any,
};
use futures_util::stream;
use hyper_util::rt::TokioIo;
use rpanel::{
    app::router,
    config::Config,
    net::NetworkHistory,
    route::build_routes,
    state::{AppState, PanelState, build_client},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

async fn upstream() -> String {
    let app = Router::new().fallback(any(|request: Request| async move {
        let (parts, body) = request.into_parts();
        let body = to_bytes(body, 1024 * 1024).await.unwrap();
        let get = |headers: &HeaderMap, name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_owned()
        };
        let text = format!(
            "{} {} host={} x-test={} proto={} xff={} real={} xfh={} xfp={} origin={} referer={} body={}",
            parts.method,
            parts.uri,
            get(&parts.headers, "host"),
            get(&parts.headers, "x-test"),
            get(&parts.headers, "x-forwarded-proto"),
            get(&parts.headers, "x-forwarded-for"),
            get(&parts.headers, "x-real-ip"),
            get(&parts.headers, "x-forwarded-host"),
            get(&parts.headers, "x-forwarded-prefix"),
            get(&parts.headers, "origin"),
            get(&parts.headers, "referer"),
            String::from_utf8_lossy(&body)
        );
        (
            StatusCode::CREATED,
            [(header::HeaderName::from_static("x-upstream"), "yes")],
            text,
        )
    }));

    serve(app).await
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr.to_string()
}

fn app(config: Config) -> Router {
    let routes = Arc::new(build_routes(&config.groups));
    let client = build_client(config.server.allow_insecure_upstream).unwrap();
    let panel = config.panel.enable.then(|| {
        Arc::new(PanelState {
            config: config.panel.clone(),
            network: Arc::new(NetworkHistory::new(Duration::from_secs(60))),
        })
    });
    router(Arc::new(AppState {
        config: Arc::new(config),
        routes,
        client,
        panel,
    }))
}

#[test]
fn example_config_parses() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/rpanel.example.yaml");
    let text = std::fs::read_to_string(path).unwrap();
    let config = Config::parse(&text).unwrap();
    assert_eq!(config.groups.len(), 3);
}

#[tokio::test]
async fn proxies_and_rewrites_paths() {
    let host = upstream().await;
    let config = Config::parse(&format!(
        r#"
server: {{ allow_insecure: true }}
groups:
  api:
    host: "{host}"
    paths:
      "/api/*": "/v1/*"
"#
    ))
    .unwrap();

    let mut request = Request::builder()
        .method("POST")
        .uri("/api/hello?x=1")
        .header("host", "example.test")
        .header("x-test", "yes")
        .header("x-forwarded-prefix", "/unrelated")
        .body(Body::from("hi"))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 1], 1234))));
    let response = app(config).oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()["x-upstream"], "yes");
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("POST /v1/hello?x=1"), "{text}");
    assert!(text.contains(&format!("host={host}")), "{text}");
    assert!(text.contains("x-test=yes"), "{text}");
    assert!(text.contains("proto=http"), "{text}");
    assert!(text.contains("xff=192.0.2.1"), "{text}");
    assert!(text.contains("real=192.0.2.1"), "{text}");
    assert!(text.contains("xfh=example.test xfp= origin="), "{text}");
    assert!(text.contains("body=hi"), "{text}");
}

#[tokio::test]
async fn sets_forwarded_prefix_without_trailing_slash() {
    let host = upstream().await;
    let config = Config::parse(&format!(
        r#"
server: {{ allow_insecure: true }}
groups:
  app:
    host: "{host}"
    forwarded_prefix: true
    paths:
      "/app/*": "/*"
"#
    ))
    .unwrap();

    let request = Request::builder()
        .uri("/app/x")
        .header("host", "example.test")
        .body(Body::empty())
        .unwrap();
    let response = app(config).oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("GET /x"), "{text}");
    assert!(text.contains("xfp=/app"), "{text}");
}

#[tokio::test]
async fn keeps_cross_origin_headers_but_rewrites_same_origin() {
    let host = upstream().await;
    let config = Config::parse(&format!(
        r#"
server: {{ allow_insecure: true }}
groups:
  api:
    host: "{host}"
    paths:
      "/api/*": "/v1/*"
"#
    ))
    .unwrap();

    let request_with = |origin: &str| {
        Request::builder()
            .uri("/api/page")
            .header("host", "example.test")
            .header("origin", origin)
            .header("referer", format!("{origin}/api/page"))
            .body(Body::empty())
            .unwrap()
    };

    let same = app(config.clone())
        .oneshot(request_with("http://example.test"))
        .await
        .unwrap();
    let body = to_bytes(same.into_body(), 1024 * 1024).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains(&format!("origin=http://{host}")), "{text}");
    assert!(
        text.contains(&format!("referer=http://{host}/api/page")),
        "{text}"
    );

    let cross = app(config)
        .oneshot(request_with("http://evil.test"))
        .await
        .unwrap();
    let body = to_bytes(cross.into_body(), 1024 * 1024).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("origin=http://evil.test"), "{text}");
    assert!(text.contains("referer=http://evil.test/api/page"), "{text}");
}

#[tokio::test]
async fn exact_route_wins_over_its_wildcard_and_the_catch_all() {
    let host = upstream().await;
    let config = Config::parse(&format!(
        r#"
server: {{ allow_insecure: true }}
panel: {{ enable: false }}
groups:
  root:
    host: "{host}"
    paths:
      "/*": "/root/*"
  health:
    host: "{host}"
    paths:
      "/health": "/health"
      "/health/*": "/nested/*"
"#
    ))
    .unwrap();

    let request = Request::builder()
        .uri("/health")
        .body(Body::empty())
        .unwrap();
    let app = app(config);
    let response = app.clone().oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("GET /health"));

    let root = Request::builder().uri("/").body(Body::empty()).unwrap();
    let response = app.oneshot(root).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("GET /root/"));
}

#[tokio::test]
async fn returns_404_for_unmatched_paths() {
    let config = Config::parse(
        r#"
server: { allow_insecure: true }
groups:
  api:
    host: "127.0.0.1:1"
    paths:
      "/api/*": "/v1/*"
"#,
    )
    .unwrap();

    let request = Request::builder()
        .uri("/other")
        .body(Body::empty())
        .unwrap();
    let response = app(config).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn serves_panel_at_root() {
    let config = Config::parse(
        r#"
server: { allow_insecure: true }
panel:
  status: { storage: false, ram: false, uptime: false, network: false }
  links: { Tary: /tary }
groups: {}
"#,
    )
    .unwrap();

    let app = app(config);

    let request = Request::builder().uri("/").body(Body::empty()).unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        response.headers()[header::X_CONTENT_TYPE_OPTIONS],
        "nosniff"
    );
    assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
    assert!(
        response.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("default-src 'none'")
    );
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("rpanel"), "{text}");
    assert!(text.contains("Tary"), "{text}");
}

/// An upstream that emits root-absolute URLs and echoes the accepted encoding,
/// like a WebUI that does not know it is served under a path prefix.
async fn upstream_absolute() -> String {
    let app = Router::new().fallback(any(|request: Request| async move {
        let encoding = request
            .headers()
            .get(header::ACCEPT_ENCODING)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("none")
            .to_owned();
        let body = format!(
            r#"<!doctype html><link href="/css/style.css"><script>fetch("/api/v2/x")</script><!-- encoding: {encoding} -->"#
        );
        (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "text/html"),
                (header::LOCATION, "/login"),
                (header::ACCEPT_RANGES, "bytes"),
                (header::ETAG, r#""original""#),
            ],
            body,
        )
    }));

    serve(app).await
}

async fn proxy_html(rewrite: bool) -> (StatusCode, HeaderMap, String) {
    let host = upstream_absolute().await;
    let config = Config::parse(&format!(
        r#"
server: {{ allow_insecure: true }}
groups:
  app:
    host: "{host}"
    rewrite: {rewrite}
    paths:
      "/app/*": "/*"
"#
    ))
    .unwrap();

    let request = Request::builder()
        .uri("/app/")
        .header("accept-encoding", "gzip")
        .body(Body::empty())
        .unwrap();
    let response = app(config).oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, headers, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn rewrites_absolute_urls_and_redirects() {
    let (status, headers, body) = proxy_html(true).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::LOCATION], "/app/login");
    assert!(!headers.contains_key(header::ACCEPT_RANGES));
    assert!(!headers.contains_key(header::ETAG));
    assert!(body.contains(r#"href="/app/css/style.css""#), "{body}");
    // Script strings are never rewritten (that corrupts regex literals);
    // only markup attributes and CSS urls are.
    assert!(body.contains(r#"fetch("/api/v2/x")"#), "{body}");
    // The upstream was asked for an uncompressed body so it can be rewritten.
    assert!(body.contains("encoding: none"), "{body}");
    assert_eq!(
        headers[header::CONTENT_LENGTH],
        body.len().to_string().as_str()
    );
}

#[tokio::test]
async fn leaves_responses_alone_without_rewrite() {
    let (status, headers, body) = proxy_html(false).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::LOCATION], "/login");
    assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
    assert_eq!(headers[header::ETAG], r#""original""#);
    assert!(body.contains(r#"href="/css/style.css""#), "{body}");
    assert!(body.contains(r#"fetch("/api/v2/x")"#), "{body}");
    assert!(body.contains("encoding: gzip"), "{body}");
}

#[tokio::test]
async fn preserves_origin_and_referer_for_reverse_proxy_aware_apps() {
    let host = upstream().await;
    let config = Config::parse(&format!(
        r#"
server: {{ allow_insecure: true }}
groups:
  app:
    host: "{host}"
    preserve_origin: true
    paths:
      "/app/*": "/*"
"#
    ))
    .unwrap();

    let request = Request::builder()
        .uri("/app/x")
        .header("host", "example.test")
        .header("origin", "https://example.test")
        .header("referer", "https://example.test/app/x")
        .body(Body::empty())
        .unwrap();
    let response = app(config).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    // qBittorrent compares these against X-Forwarded-Host, so they must arrive
    // as the client sent them.
    assert!(text.contains("origin=https://example.test"), "{text}");
    assert!(
        text.contains("referer=https://example.test/app/x"),
        "{text}"
    );
    assert!(text.contains("xfh=example.test"), "{text}");
}

#[tokio::test]
async fn canonicalizes_default_ports_for_origin_checks() {
    let host = upstream().await;
    let config = Config::parse(&format!(
        r#"
server: {{ cert: "/dev/null", key: "/dev/null" }}
groups:
  app:
    host: "{host}"
    preserve_origin: true
    paths:
      "/app/*": "/*"
"#
    ))
    .unwrap();

    // A browser on https://example.test:443 sends `Origin`/`Referer` without
    // the default port, but the `Host` header can keep it.
    let request = Request::builder()
        .uri("/app/x")
        .header("host", "example.test:443")
        .header("origin", "https://example.test:443")
        .header("referer", "https://example.test:443/app/x")
        .body(Body::empty())
        .unwrap();
    let response = app(config).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("xfh=example.test "), "{text}");
    assert!(
        text.contains("origin=https://example.test referer="),
        "{text}"
    );
    assert!(
        text.contains("referer=https://example.test/app/x "),
        "{text}"
    );
}

async fn upstream_cookies() -> String {
    let app = Router::new().fallback(any(|request: Request| async move {
        let cookie = request
            .headers()
            .get(header::COOKIE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        (
            StatusCode::OK,
            [
                (header::SET_COOKIE, "SID=upstream; path=/; HttpOnly"),
                (header::CONTENT_TYPE, "text/plain"),
            ],
            format!("cookie={cookie}"),
        )
    }));

    serve(app).await
}

#[tokio::test]
async fn namespaces_cookies_per_group() {
    let host = upstream_cookies().await;
    let config = Config::parse(&format!(
        r#"
server: {{ allow_insecure: true }}
groups:
  app:
    host: "{host}"
    cookie_namespace: true
    paths:
      "/app/*": "/*"
"#
    ))
    .unwrap();

    // The browser still holds a bare `SID` for the whole origin; it must not
    // shadow the group's own cookie, and it must not be forwarded.
    let request = Request::builder()
        .uri("/app/x")
        .header("cookie", "SID=stale; other=1; rp_app_SID=fresh")
        .body(Body::empty())
        .unwrap();
    let response = app(config).oneshot(request).await.unwrap();

    let cookies: Vec<_> = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| value.to_str().unwrap().to_owned())
        .collect();
    assert_eq!(cookies, ["rp_app_SID=upstream; path=/; HttpOnly"]);

    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&body), "cookie=other=1; SID=fresh");
}

/// An upstream that sends a chunked HTML response with no `Content-Length`.
async fn upstream_chunked_html(chunks: Vec<Bytes>) -> String {
    let app = Router::new().fallback(any(move |_request: Request| {
        let chunks = chunks.clone();
        async move {
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "text/html")],
                Body::from_stream(stream::iter(
                    chunks.into_iter().map(Ok::<_, std::io::Error>),
                )),
            )
        }
    }));

    serve(app).await
}

#[tokio::test]
async fn rewrites_chunked_html_without_a_content_length() {
    let host =
        upstream_chunked_html(vec![Bytes::from_static(br#"<link href="/css/style.css">"#)]).await;
    let config = Config::parse(&format!(
        r#"
server: {{ allow_insecure: true }}
groups:
  app:
    host: "{host}"
    rewrite: true
    paths:
      "/app/*": "/*"
"#
    ))
    .unwrap();

    let request = Request::builder().uri("/app/").body(Body::empty()).unwrap();
    let response = app(config).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains(r#"href="/app/css/style.css""#), "{text}");
}

#[tokio::test]
async fn streams_responses_larger_than_the_rewrite_buffer() {
    const CHUNK: usize = 1024 * 1024;
    let chunks: Vec<Bytes> = (0..5u8)
        .map(|marker| Bytes::from(vec![b'a' + marker; CHUNK]))
        .collect();
    let expected: Vec<u8> = chunks
        .iter()
        .flat_map(|chunk| chunk.iter().copied())
        .collect();
    let host = upstream_chunked_html(chunks).await;
    let config = Config::parse(&format!(
        r#"
server: {{ allow_insecure: true }}
groups:
  app:
    host: "{host}"
    rewrite: true
    paths:
      "/app/*": "/*"
"#
    ))
    .unwrap();

    let request = Request::builder().uri("/app/").body(Body::empty()).unwrap();
    let response = app(config).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = to_bytes(response.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(body.as_ref(), expected.as_slice());
}

/// An upstream that reports the length of the equivalent GET for a HEAD.
async fn upstream_head_and_get() -> String {
    let mut page = String::from(r#"<link href="/x">"#);
    page.push_str(&"x".repeat(1024 - page.len()));
    let app = Router::new().fallback(any(move |request: Request| {
        let page = page.clone();
        async move {
            let body = if request.method() == Method::HEAD {
                Body::empty()
            } else {
                Body::from(page)
            };
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "text/html"),
                    (header::CONTENT_LENGTH, "1024"),
                ],
                body,
            )
        }
    }));

    serve(app).await
}

#[tokio::test]
async fn head_responses_keep_the_upstream_content_length() {
    let host = upstream_head_and_get().await;
    let config = Config::parse(&format!(
        r#"
server: {{ allow_insecure: true }}
groups:
  app:
    host: "{host}"
    rewrite: true
    paths:
      "/app/*": "/*"
"#
    ))
    .unwrap();

    let request = Request::builder()
        .method("HEAD")
        .uri("/app/")
        .body(Body::empty())
        .unwrap();
    let response = app(config.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_LENGTH], "1024");

    // The equivalent GET is rewritten, so the HEAD assertion above proves the
    // body was deliberately skipped rather than never being a candidate.
    let request = Request::builder().uri("/app/").body(Body::empty()).unwrap();
    let response = app(config).oneshot(request).await.unwrap();
    let length = response.headers()[header::CONTENT_LENGTH]
        .to_str()
        .unwrap()
        .to_owned();
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains(r#"href="/app/x""#), "{text}");
    assert_eq!(length, "1028");
}

/// An upstream that serves JavaScript with a string the rewriter would alter.
async fn upstream_javascript() -> String {
    let app = Router::new().fallback(any(|_request: Request| async move {
        (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/javascript"),
                (header::LOCATION, "/login"),
            ],
            r#"const css = "url(/x)";"#,
        )
    }));

    serve(app).await
}

#[tokio::test]
async fn leaves_javascript_responses_untouched() {
    let host = upstream_javascript().await;
    let config = Config::parse(&format!(
        r#"
server: {{ allow_insecure: true }}
groups:
  app:
    host: "{host}"
    rewrite: true
    paths:
      "/app/*": "/*"
"#
    ))
    .unwrap();

    let request = Request::builder().uri("/app/").body(Body::empty()).unwrap();
    let response = app(config).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // Redirects are rewritten regardless of the body type.
    assert_eq!(response.headers()[header::LOCATION], "/app/login");

    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&body), r#"const css = "url(/x)";"#);
}

#[tokio::test]
async fn redirects_a_bare_prefix_when_only_a_wildcard_route_exists() {
    let config = Config::parse(
        r#"
server: { allow_insecure: true }
groups:
  app:
    host: "127.0.0.1:1"
    paths:
      "/app/*": "/*"
"#,
    )
    .unwrap();

    let request = Request::builder()
        .uri("/app?x=1")
        .body(Body::empty())
        .unwrap();
    let response = app(config).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(response.headers()[header::LOCATION], "/app/?x=1");
}

#[tokio::test]
async fn relays_an_http1_upgrade_and_tunnels_data_both_ways() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let upstream = Router::new().fallback(any(|mut request: Request| async move {
            assert_eq!(request.headers()[header::CONNECTION], "upgrade");
            assert_eq!(request.headers()[header::UPGRADE], "echo-test");
            assert!(!request.headers().contains_key("x-hop"));
            let upgraded = hyper::upgrade::on(&mut request);
            tokio::spawn(async move {
                let mut io = TokioIo::new(upgraded.await.unwrap());
                let mut message = [0; 4];
                io.read_exact(&mut message).await.unwrap();
                assert_eq!(&message, b"ping");
                io.write_all(b"pong").await.unwrap();
            });
            (
                StatusCode::SWITCHING_PROTOCOLS,
                [
                    (header::CONNECTION, "upgrade, x-hop"),
                    (header::UPGRADE, "echo-test"),
                    (header::HeaderName::from_static("x-hop"), "not forwarded"),
                ],
            )
                .into_response()
        }));
        let upstream = serve(upstream).await;
        let config = Config::parse(&format!(
            r#"
server: {{ allow_insecure: true }}
groups:
  app:
    host: "{upstream}"
    paths: {{ "/app/*": "/*" }}
"#
        ))
        .unwrap();
        let proxy = serve(app(config)).await;
        let request = Request::builder()
            .uri(format!("http://{proxy}/app/"))
            .header(header::CONNECTION, "upgrade, x-hop")
            .header(header::UPGRADE, "echo-test")
            .header("x-hop", "not forwarded")
            .body(Body::empty())
            .unwrap();
        let mut response = build_client(false).unwrap().request(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(response.headers()[header::CONNECTION], "upgrade");
        assert_eq!(response.headers()[header::UPGRADE], "echo-test");
        assert!(!response.headers().contains_key("x-hop"));

        let mut io = TokioIo::new(hyper::upgrade::on(&mut response).await.unwrap());
        io.write_all(b"ping").await.unwrap();
        let mut reply = [0; 4];
        io.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"pong");
    })
    .await
    .expect("upgrade and echo should complete");
}

#[tokio::test]
async fn rejects_an_incomplete_upgrade_response() {
    let upstream = serve(Router::new().fallback(any(|| async {
        (
            StatusCode::SWITCHING_PROTOCOLS,
            [(header::UPGRADE, "echo-test")],
        )
    })))
    .await;
    let config = Config::parse(&format!(
        r#"
server: {{ allow_insecure: true }}
groups:
  app:
    host: "{upstream}"
    paths: {{ "/app/*": "/*" }}
"#
    ))
    .unwrap();
    let request = Request::builder()
        .uri("/app/")
        .header(header::CONNECTION, "upgrade")
        .header(header::UPGRADE, "echo-test")
        .body(Body::empty())
        .unwrap();
    let response = app(config).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
}
