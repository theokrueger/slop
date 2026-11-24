use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    body::{Body, Bytes},
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use hyper_util::rt::TokioIo;
use tracing::{debug, info, warn};

use crate::{
    route::Route,
    state::{AppState, ProxyClient},
};

const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(60);

/// Larger bodies are streamed through unrewritten instead of buffered.
const REWRITE_BODY_LIMIT: usize = 4 * 1024 * 1024;

/// How long a response body may take to arrive before it is streamed
/// unrewritten. This keeps a slow or endless chunked page from delaying the
/// response just because it could have been rewritten.
const REWRITE_BUFFER_TIMEOUT: Duration = Duration::from_secs(2);

const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");
const X_FORWARDED_HOST: HeaderName = HeaderName::from_static("x-forwarded-host");
const X_FORWARDED_PROTO: HeaderName = HeaderName::from_static("x-forwarded-proto");
const X_REAL_IP: HeaderName = HeaderName::from_static("x-real-ip");
const X_FORWARDED_PREFIX: HeaderName = HeaderName::from_static("x-forwarded-prefix");
const CONTENT_MD5: HeaderName = HeaderName::from_static("content-md5");

pub async fn handler(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    if let Some(location) = trailing_slash_redirect(&state.routes, &path, req.uri().query()) {
        return (
            StatusCode::PERMANENT_REDIRECT,
            [(header::LOCATION, location)],
        )
            .into_response();
    }
    let Some(route) = state
        .routes
        .iter()
        .find(|route| route.capture(&path).is_some())
    else {
        // Root-absolute requests from a proxied app land here instead of on
        // the app's prefix; this line names the ones that escaped rewriting.
        info!(method = %req.method(), %path, "no route");
        return (StatusCode::NOT_FOUND, "not found\n").into_response();
    };

    let Some(uri) = route.upstream_uri(&path, req.uri().query()) else {
        warn!(group = %route.group, path = %path, "could not build upstream URI");
        return (StatusCode::BAD_GATEWAY, "bad gateway\n").into_response();
    };

    // Captured before the request is forwarded, for the access log: enough to
    // tell why an upstream rejected a request (CSRF headers, session cookie).
    // Only built when debug logging is enabled; fingerprinting cookies is not
    // worth the cost on every proxied request.
    let access = tracing::enabled!(tracing::Level::DEBUG).then(|| access_log(req.headers()));

    let client_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());
    let proto = if state.config.server.allow_insecure {
        "http"
    } else {
        "https"
    };

    let result = if is_upgrade_request(&req) {
        forward_upgrade(&state.client, route, uri, req, client_ip, proto).await
    } else {
        forward(&state.client, route, uri, req, client_ip, proto).await
    };
    match result {
        Ok(response) => {
            if let Some(access) = &access {
                debug!(
                    group = %route.group,
                    method = %method,
                    %path,
                    status = response.status().as_u16(),
                    referer = %access.referer,
                    origin = %access.origin,
                    credentials = access.credentials,
                    cookie_names = %access.cookies,
                    set_cookie = %set_cookie_description(response.headers()),
                    "proxied"
                );
            }
            response
        }
        Err(error) => {
            warn!(group = %route.group, %error, "upstream request failed");
            (StatusCode::BAD_GATEWAY, "bad gateway\n").into_response()
        }
    }
}

#[derive(Debug)]
struct AccessLog {
    referer: String,
    origin: String,
    credentials: &'static str,
    cookies: String,
}

fn access_log(headers: &HeaderMap) -> AccessLog {
    AccessLog {
        referer: header(headers, header::REFERER),
        origin: header(headers, header::ORIGIN),
        credentials: if headers.contains_key(header::COOKIE) {
            "cookie"
        } else if headers.contains_key(header::AUTHORIZATION) {
            "authorization"
        } else {
            "none"
        },
        // Cookie names only; values are session secrets. Duplicates here mean
        // the browser holds a stale cookie the upstream may pick over the
        // fresh one.
        cookies: cookie_names(headers),
    }
}

fn cookie_names(headers: &HeaderMap) -> String {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            let name = name.trim();
            (!name.is_empty()).then(|| format!("{name}#{:x}", fingerprint(value.trim())))
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Stable-within-a-run hash of a cookie value, so a request can be matched to
/// the `Set-Cookie` that produced it without logging the secret itself.
fn fingerprint(value: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// `name[attributes]` for each `Set-Cookie`, with the value redacted.
fn set_cookie_description(headers: &HeaderMap) -> String {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(|value| {
            let mut parts = value.split(';').map(str::trim);
            let (name, value) = parts
                .next()
                .and_then(|pair| pair.split_once('='))
                .unwrap_or(("", ""));
            let attributes = parts
                .filter(|attribute| {
                    let attribute = attribute.to_ascii_lowercase();
                    attribute.starts_with("path")
                        || attribute.starts_with("domain")
                        || attribute.starts_with("samesite")
                        || attribute == "secure"
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{name}#{:x}[{attributes}]", fingerprint(value.trim()))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn header(headers: &HeaderMap, name: HeaderName) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

/// Whether the request asks to switch protocols (a WebSocket handshake, or any
/// other `Connection: Upgrade` request).
fn is_upgrade_request(req: &Request) -> bool {
    req.headers().contains_key(header::UPGRADE)
        && req
            .headers()
            .get_all(header::CONNECTION)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
}

/// Proxies a protocol-upgrade request (WebSocket) by tunnelling the two upgraded
/// connections after the upstream answers `101 Switching Protocols`.
async fn forward_upgrade(
    client: &ProxyClient,
    route: &Route,
    uri: Uri,
    mut req: Request,
    client_ip: Option<IpAddr>,
    proto: &'static str,
) -> Result<Response> {
    // Capture the downstream upgrade before splitting the request: `Parts` is
    // not upgradeable, but `&mut Request` is.
    let downstream = hyper::upgrade::on(&mut req);
    let (parts, body) = req.into_parts();

    let mut request = Request::new(body);
    *request.version_mut() = hyper::Version::HTTP_11;
    copy_upstream_headers(request.headers_mut(), &parts, route, client_ip, proto, true)?;
    let head = parts.method == http::Method::HEAD;
    *request.method_mut() = parts.method;
    *request.uri_mut() = uri;

    let mut response = tokio::time::timeout(UPSTREAM_TIMEOUT, client.request(request))
        .await
        .context("upstream timed out")?
        .context("upstream request failed")?;

    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        // The upstream declined the upgrade; relay its response as a normal one.
        return Ok(relay_response(response, route, head).await);
    }

    let upstream = hyper::upgrade::on(&mut response);

    tokio::spawn(async move {
        let (down, up) = match (downstream.await, upstream.await) {
            (Ok(down), Ok(up)) => (down, up),
            (down, up) => {
                if let Err(error) = down {
                    warn!(%error, "downstream upgrade failed");
                }
                if let Err(error) = up {
                    warn!(%error, "upstream upgrade failed");
                }
                return;
            }
        };
        let mut down = TokioIo::new(down);
        let mut up = TokioIo::new(up);
        // Copy both directions until each side closes its write half, so a
        // client half-close does not truncate the upstream response.
        if let Err(error) = tokio::io::copy_bidirectional(&mut down, &mut up).await {
            warn!(%error, "upgraded connection copy failed");
        }
    });

    // Relay the 101 handshake response; hyper flushes it and upgrades the
    // downstream connection, which resolves the `downstream` future above.
    Ok(relay_upgrade_response(response))
}

async fn forward(
    client: &ProxyClient,
    route: &Route,
    uri: Uri,
    req: Request,
    client_ip: Option<IpAddr>,
    proto: &'static str,
) -> Result<Response> {
    let (parts, body) = req.into_parts();

    let mut request = Request::new(body);
    copy_upstream_headers(
        request.headers_mut(),
        &parts,
        route,
        client_ip,
        proto,
        false,
    )?;
    let head = parts.method == http::Method::HEAD;
    *request.method_mut() = parts.method;
    *request.uri_mut() = uri;

    let response = tokio::time::timeout(UPSTREAM_TIMEOUT, client.request(request))
        .await
        .context("upstream timed out")?
        .context("upstream request failed")?;

    Ok(relay_response(response, route, head).await)
}

/// Copies end-to-end request headers to `target` and adds the forwarding
/// headers rpanel sets. When `upgrade` is set, the `Connection`/`Upgrade`
/// handshake headers are kept instead of stripped as hop-by-hop headers.
fn copy_upstream_headers(
    target: &mut HeaderMap,
    parts: &http::request::Parts,
    route: &Route,
    client_ip: Option<IpAddr>,
    proto: &'static str,
    upgrade: bool,
) -> Result<()> {
    let source = &parts.headers;
    if upgrade {
        copy_upgrade_headers(source, target);
    } else {
        copy_headers(source, target);
    }

    // Rewriting needs the plain upstream bytes: ask for an identity response
    // rather than decompressing.
    if route.rewrite_prefix().is_some() {
        target.remove(header::ACCEPT_ENCODING);
    }
    if let Some(namespace) = route.cookie_prefix() {
        namespace_request_cookies(target, namespace);
    }

    target.insert(
        header::HOST,
        HeaderValue::from_str(&route.host).context("invalid upstream host")?,
    );

    // The host the client used, for deciding whether `Origin`/`Referer` are
    // same-origin and for `X-Forwarded-Host`. HTTP/2 carries it as `:authority`
    // rather than `Host`, and the authority wins when both are present. Apps
    // that validate `Origin`/`Referer` against `X-Forwarded-Host` want them
    // untouched, apart from the default port: qBittorrent compares host and
    // port, and browsers omit `:443` from `Origin`/`Referer`.
    let public_host = parts
        .uri
        .authority()
        .map(|authority| authority.as_str())
        .or_else(|| {
            source
                .get(header::HOST)
                .and_then(|value| value.to_str().ok())
        })
        .filter(|host| !host.is_empty());
    if route.preserve_origin() {
        canonicalize_default_port(target, header::ORIGIN);
        canonicalize_default_port(target, header::REFERER);
    } else {
        rewrite_origin_headers(target, route, public_host, proto);
    }

    if let Some(ip) = client_ip {
        let ip = ip.to_string();
        append_forwarded(target, X_FORWARDED_FOR, &ip);
        target.insert(
            X_REAL_IP,
            HeaderValue::from_str(&ip).context("invalid client IP")?,
        );
    }
    if let Some(host) = public_host
        && let Ok(value) = HeaderValue::from_str(strip_default_port(host, proto))
    {
        target.insert(X_FORWARDED_HOST, value);
    }
    target.insert(X_FORWARDED_PROTO, HeaderValue::from_static(proto));
    if let Some(prefix) = route.forwarded_prefix()
        && let Ok(value) = HeaderValue::from_str(prefix)
    {
        target.insert(X_FORWARDED_PREFIX, value);
    }
    Ok(())
}

/// Converts an upstream response into a downstream one, dropping hop-by-hop
/// headers. When the route opts into rewriting, root-absolute URLs in the body
/// and in `Location` are re-pointed at the public prefix.
async fn relay_response(
    response: hyper::Response<hyper::body::Incoming>,
    route: &Route,
    head: bool,
) -> Response {
    let prefix = route.rewrite_prefix();
    let (parts, body) = response.into_parts();

    let location = prefix.and_then(|prefix| {
        parts
            .headers
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| rewrite_location(value, prefix, &route.host, route.https))
    });

    // A HEAD response has no body to rewrite, but its `Content-Length`
    // describes the body of the equivalent GET and must survive.
    if !head
        && let Some(prefix) = prefix
        && rewrite_candidate(parts.status, &parts.headers)
    {
        match buffer_body(Body::new(body), REWRITE_BODY_LIMIT).await {
            Ok(RewriteBody::Streamed(body)) => {
                debug!(
                    group = %route.group,
                    prefix,
                    "response too large or slow to rewrite; streaming"
                );
                return relay(parts, body, location, route);
            }
            Ok(RewriteBody::Complete(bytes)) => {
                if let Some(bytes) = rewrite_body(&bytes, prefix) {
                    debug!(
                        group = %route.group,
                        prefix,
                        bytes = bytes.len(),
                        "rewrote response body"
                    );
                    let length = bytes.len();
                    let mut response = relay(parts, Body::from(bytes), location, route);
                    let headers = response.headers_mut();
                    // The body changed, so its length and validators are stale.
                    headers.remove(header::CONTENT_ENCODING);
                    headers.remove(header::ETAG);
                    headers.remove(header::LAST_MODIFIED);
                    headers.remove(CONTENT_MD5);
                    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
                    return response;
                }
                // Nothing needed rewriting; keep the upstream bytes and their
                // validators intact.
                return relay(parts, Body::from(bytes), location, route);
            }
            Err(error) => {
                warn!(group = %route.group, %error, "buffering response for rewriting");
                return (StatusCode::BAD_GATEWAY, "bad gateway\n").into_response();
            }
        }
    }

    relay(parts, Body::new(body), location, route)
}

fn relay(
    parts: http::response::Parts,
    body: Body,
    location: Option<HeaderValue>,
    route: &Route,
) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = parts.status;
    *response.version_mut() = parts.version;
    copy_headers(&parts.headers, response.headers_mut());
    if let Some(namespace) = route.cookie_prefix() {
        namespace_response_cookies(response.headers_mut(), namespace);
    }
    if let Some(location) = location {
        response.headers_mut().insert(header::LOCATION, location);
    }
    response
}

/// A body buffered for rewriting, or replayed as a stream when it is too large
/// or takes too long.
enum RewriteBody {
    Complete(Vec<u8>),
    Streamed(Body),
}

/// Buffer a response body up to `limit` bytes and for at most
/// [`REWRITE_BUFFER_TIMEOUT`]. Once either bound is exceeded, the bytes already
/// read are replayed in front of the remaining stream so the response can still
/// be relayed unmodified. Data-frame trailers are dropped by
/// `into_data_stream` on both paths, which is acceptable for the text responses
/// we rewrite.
async fn buffer_body(body: Body, limit: usize) -> Result<RewriteBody, axum::Error> {
    let mut stream = body.into_data_stream();
    let mut chunks: Vec<Bytes> = Vec::new();
    let mut size: usize = 0;
    let deadline = tokio::time::Instant::now() + REWRITE_BUFFER_TIMEOUT;
    loop {
        let chunk = match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(chunk)) => chunk?,
            Ok(None) => break,
            Err(_) => {
                let replay =
                    futures_util::stream::iter(chunks.into_iter().map(Ok::<_, axum::Error>));
                return Ok(RewriteBody::Streamed(Body::from_stream(
                    replay.chain(stream),
                )));
            }
        };
        if size.saturating_add(chunk.len()) > limit {
            let replay = futures_util::stream::iter(
                chunks
                    .into_iter()
                    .chain(std::iter::once(chunk))
                    .map(Ok::<_, axum::Error>),
            );
            return Ok(RewriteBody::Streamed(Body::from_stream(
                replay.chain(stream),
            )));
        }
        size += chunk.len();
        chunks.push(chunk);
    }
    let mut bytes = Vec::with_capacity(size);
    for chunk in chunks {
        bytes.extend_from_slice(&chunk);
    }
    Ok(RewriteBody::Complete(bytes))
}

/// Renames this group's cookies into the group namespace on the way to the
/// client, so another app on the same origin cannot shadow them (two `SID`s
/// on one host is a login loop waiting to happen).
fn namespace_response_cookies(headers: &mut HeaderMap, namespace: &str) {
    let values: Vec<String> = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::to_owned)
        .collect();
    if values.is_empty() {
        return;
    }
    headers.remove(header::SET_COOKIE);
    for value in values {
        let renamed = match value.split_once('=') {
            Some((name, rest)) if !name.trim().starts_with(namespace) => {
                format!("{namespace}{name}={rest}")
            }
            _ => value,
        };
        if let Ok(value) = HeaderValue::from_str(&renamed) {
            headers.append(header::SET_COOKIE, value);
        }
    }
}

/// Restores the group's cookie names for the upstream. Stale, un-namespaced
/// cookies with the same name are dropped: they belong to the whole origin and
/// would otherwise be picked over the fresh session.
fn namespace_request_cookies(target: &mut HeaderMap, namespace: &str) {
    let values: Vec<String> = target
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::to_owned)
        .collect();
    if values.is_empty() {
        return;
    }
    let mut plain: Vec<(String, String)> = Vec::new();
    let mut namespaced: Vec<(String, String)> = Vec::new();
    for value in &values {
        for pair in value.split(';') {
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            let (name, value) = (name.trim(), value.trim());
            if name.is_empty() {
                continue;
            }
            match name.strip_prefix(namespace) {
                Some(name) => namespaced.push((name.to_owned(), value.to_owned())),
                None => plain.push((name.to_owned(), value.to_owned())),
            }
        }
    }
    if namespaced.is_empty() {
        return;
    }
    plain.retain(|(name, _)| !namespaced.iter().any(|(fresh, _)| fresh == name));
    // Namespaced cookies go last so a duplicate the browser kept resolves to
    // the fresh value.
    let pairs: Vec<String> = plain
        .iter()
        .chain(namespaced.iter())
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    target.remove(header::COOKIE);
    if let Ok(value) = HeaderValue::from_str(&pairs.join("; ")) {
        target.insert(header::COOKIE, value);
    }
}

/// Whether a response body can be rewritten: a plain 200 of an HTML or CSS
/// document. A declared length above the buffer limit is relayed untouched; a
/// body without a length is still buffered up to the limit.
fn rewrite_candidate(status: StatusCode, headers: &HeaderMap) -> bool {
    if status != StatusCode::OK || headers.contains_key(header::CONTENT_ENCODING) {
        return false;
    }
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    if declared.is_some_and(|length| length > REWRITE_BODY_LIMIT) {
        return false;
    }
    let Some(content_type) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(
        mime.as_str(),
        "text/html" | "application/xhtml+xml" | "text/css"
    )
}

/// Rewrite absolute paths in `bytes`. `None` means the body was not valid UTF-8
/// or contained nothing to rewrite, so the caller can keep it as-is.
fn rewrite_body(bytes: &[u8], prefix: &str) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(bytes).ok()?;
    rewrite_absolute_paths(text, prefix).map(String::into_bytes)
}

/// Prefixes root-absolute URLs in a document: values of HTML attributes
/// (`href="/x"`, `src='/x'`, `action`, `poster`) and CSS `url(/x)`.
/// Bare quoted strings are left alone: rewriting every `"/` corrupts regex
/// literals in vendored scripts (`replace(/"/g, ...)`), which silently breaks
/// the pages that load them.
fn rewrite_absolute_paths(text: &str, prefix: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut result: Option<String> = None;
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        let at = attribute_target(bytes, i).or_else(|| url_target(bytes, i));
        if let Some(at) = at
            && needs_prefix(&text[at..], prefix)
        {
            let out = result.get_or_insert_with(|| String::with_capacity(text.len() + 256));
            out.push_str(&text[copied..at]);
            out.push_str(prefix);
            copied = at;
            i = at;
        }
        i += 1;
    }
    result.map(|mut out| {
        out.push_str(&text[copied..]);
        out
    })
}

/// Byte offset of the `/` in an HTML attribute value that starts a path, e.g.
/// `href="/x"` or `src='/x'`. The value must be quoted and the attribute must
/// follow markup, so JS assignments are not touched.
fn attribute_target(bytes: &[u8], i: usize) -> Option<usize> {
    const ATTRIBUTES: [&[u8]; 4] = [b"href", b"src", b"action", b"poster"];
    if i > 0 && !matches!(bytes[i - 1], b' ' | b'\t' | b'\r' | b'\n' | b'<') {
        return None;
    }
    for attribute in ATTRIBUTES {
        if bytes.len() < i + attribute.len() + 3
            || !bytes[i..i + attribute.len()].eq_ignore_ascii_case(attribute)
        {
            continue;
        }
        let mut at = i + attribute.len();
        while bytes.get(at).is_some_and(|byte| byte.is_ascii_whitespace()) {
            at += 1;
        }
        if bytes.get(at) != Some(&b'=') {
            continue;
        }
        at += 1;
        while bytes.get(at).is_some_and(|byte| byte.is_ascii_whitespace()) {
            at += 1;
        }
        if !matches!(bytes.get(at), Some(b'"') | Some(b'\'')) {
            continue;
        }
        at += 1;
        if starts_root_path(bytes, at) {
            return Some(at);
        }
    }
    None
}

/// Byte offset of the `/` in an unquoted CSS `url(/...)`, if `i` starts one.
fn url_target(bytes: &[u8], i: usize) -> Option<usize> {
    if i + 5 > bytes.len() || !bytes[i..i + 4].eq_ignore_ascii_case(b"url(") {
        return None;
    }
    // Require a boundary so `curl(` is not mistaken for the CSS function.
    if i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'-' | b'_')) {
        return None;
    }
    let mut at = i + 4;
    while bytes.get(at).is_some_and(|byte| byte.is_ascii_whitespace()) {
        at += 1;
    }
    if matches!(bytes.get(at), Some(b'"') | Some(b'\'')) {
        at += 1;
    }
    starts_root_path(bytes, at).then_some(at)
}

/// Whether a URL value starts with a root-absolute path. Protocol-relative
/// URLs (`//cdn.example/x`) are left alone, but `/` itself is rewritten so an
/// app's own home link points at its prefix.
fn starts_root_path(bytes: &[u8], at: usize) -> bool {
    bytes.get(at) == Some(&b'/') && bytes.get(at + 1) != Some(&b'/')
}

/// Whether `/x` still needs the prefix, i.e. it is not already `/prefix/...`,
/// `/prefix?query`, or `/prefix#fragment`.
fn needs_prefix(path: &str, prefix: &str) -> bool {
    match path.strip_prefix(prefix) {
        Some(rest) => {
            !rest.is_empty()
                && !rest.starts_with('/')
                && !rest.starts_with('?')
                && !rest.starts_with('#')
        }
        None => true,
    }
}

/// Re-points a redirect at the public prefix: either a root-relative path or
/// an absolute URL naming the upstream itself.
fn rewrite_location(
    location: &str,
    prefix: &str,
    upstream_host: &str,
    upstream_https: bool,
) -> Option<HeaderValue> {
    let path = if location.starts_with('/') {
        location.to_owned()
    } else {
        let uri = location.parse::<Uri>().ok()?;
        let scheme = if upstream_https { "https" } else { "http" };
        if !uri
            .scheme_str()
            .is_some_and(|value| value.eq_ignore_ascii_case(scheme))
        {
            return None;
        }
        let same_host = uri.authority().is_some_and(|authority| {
            strip_default_port(authority.as_str(), scheme)
                .eq_ignore_ascii_case(strip_default_port(upstream_host, scheme))
        });
        if !same_host {
            return None;
        }
        uri.path_and_query()?.as_str().to_owned()
    };
    if path.starts_with("//") || !needs_prefix(&path, prefix) {
        return None;
    }
    HeaderValue::from_str(&format!("{prefix}{path}")).ok()
}

/// Relays a `101 Switching Protocols` response, preserving the `Connection`
/// and `Upgrade` headers needed by the tunnel.
fn relay_upgrade_response(response: hyper::Response<hyper::body::Incoming>) -> Response {
    let (parts, _body) = response.into_parts();
    let mut response = Response::new(Body::empty());
    *response.status_mut() = parts.status;
    *response.version_mut() = parts.version;
    let headers = response.headers_mut();
    copy_headers(&parts.headers, headers);
    for name in [header::CONNECTION, header::UPGRADE] {
        if let Some(value) = parts.headers.get(&name) {
            headers.insert(name, value.clone());
        }
    }
    response
}

/// Drops the default port (`:443` for https, `:80` for http) from an
/// `authority`. qBittorrent compares host and port between `Origin`/`Referer`
/// and `X-Forwarded-Host`, and browsers never include the default port in those
/// headers, so a literal `Host: cow:443` would otherwise not match.
fn strip_default_port<'a>(host: &'a str, proto: &str) -> &'a str {
    let default = if proto == "https" { ":443" } else { ":80" };
    host.strip_suffix(default).unwrap_or(host)
}

/// Applies the same canonicalization to an `Origin` or `Referer` value, keeping
/// the rest of the URL (scheme, path, query) as the client sent it. The default
/// port is chosen from the URI's own scheme, not the listener's, so a value
/// that is already cross-scheme is not silently rewritten.
fn canonicalize_default_port(headers: &mut HeaderMap, name: HeaderName) {
    let Some(value) = headers.get(&name).and_then(|value| value.to_str().ok()) else {
        return;
    };
    let Ok(uri) = value.parse::<Uri>() else {
        return;
    };
    let Some(scheme) = uri.scheme_str() else {
        return;
    };
    let default = if scheme.eq_ignore_ascii_case("https") {
        443
    } else if scheme.eq_ignore_ascii_case("http") {
        80
    } else {
        return;
    };
    let Some(authority) = uri.authority() else {
        return;
    };
    if authority.port_u16() != Some(default) {
        return;
    }
    let suffix = format!(":{default}");
    let host = authority
        .as_str()
        .strip_suffix(suffix.as_str())
        .unwrap_or(authority.as_str());
    // Keep exactly what followed the authority: `Origin` normally has no path
    // at all, and `Uri` would otherwise report "/".
    let rest = value
        .get(scheme.len() + 3 + authority.as_str().len()..)
        .unwrap_or_default();
    if let Ok(value) = HeaderValue::from_str(&format!("{scheme}://{host}{rest}")) {
        headers.insert(name, value);
    }
}

/// Rewrites `Origin` and `Referer` to the upstream origin for same-origin
/// requests, so CSRF checks that compare them against the rewritten `Host`
/// header keep working. Cross-origin values are left untouched: rewriting
/// those would let any site bypass the upstream's CSRF protection.
fn rewrite_origin_headers(
    headers: &mut HeaderMap,
    route: &Route,
    public_host: Option<&str>,
    proto: &'static str,
) {
    let Some(public_host) = public_host else {
        return;
    };
    let scheme = if route.https { "https" } else { "http" };
    let origin = format!("{scheme}://{}", route.host);

    if let Some(value) = headers.get(header::ORIGIN)
        && value
            .to_str()
            .ok()
            .and_then(|value| value.parse::<Uri>().ok())
            .is_some_and(|uri| same_authority(&uri, public_host, proto))
    {
        match HeaderValue::from_str(&origin) {
            Ok(value) => {
                headers.insert(header::ORIGIN, value);
            }
            Err(_) => {
                headers.remove(header::ORIGIN);
            }
        }
    }

    if let Some(referer) = headers.get(header::REFERER).cloned()
        && let Some(uri) = referer
            .to_str()
            .ok()
            .and_then(|value| value.parse::<Uri>().ok())
        && same_authority(&uri, public_host, proto)
    {
        let path = uri.path_and_query().map_or("/", |pq| pq.as_str());
        match format!("{origin}{path}").parse::<HeaderValue>() {
            Ok(value) => {
                headers.insert(header::REFERER, value);
            }
            Err(_) => {
                headers.remove(header::REFERER);
            }
        }
    }
}

/// Whether `uri` points at the authority the client used to reach rpanel.
/// Browsers omit the default port from `Origin`/`Referer`, while `Host` may
/// still carry it, so both sides are canonicalized before comparing. A
/// different scheme is cross-origin even when host and port match: on a TLS
/// listener, `http://host` must not be treated as same-origin.
fn same_authority(uri: &Uri, public_host: &str, proto: &str) -> bool {
    let Some(authority) = uri.authority() else {
        return false;
    };
    // A relative `Referer` has no scheme and is treated as same-origin.
    if let Some(scheme) = uri.scheme_str()
        && !scheme.eq_ignore_ascii_case(proto)
    {
        return false;
    }
    strip_default_port(authority.as_str(), proto)
        .eq_ignore_ascii_case(strip_default_port(public_host, proto))
}

/// Redirects a bare prefix to its trailing-slash form when a wildcard route
/// exists for that prefix. This keeps relative asset and API URLs resolving
/// under the wildcard, even when no exact route was configured for the bare
/// prefix.
fn trailing_slash_redirect(routes: &[Route], path: &str, query: Option<&str>) -> Option<String> {
    if path.ends_with('/') {
        return None;
    }
    let with_slash = format!("{path}/");
    let wildcard = routes
        .iter()
        .any(|route| route.is_wildcard() && route.prefix() == with_slash);
    if !wildcard {
        return None;
    }
    let mut location = with_slash;
    if let Some(query) = query.filter(|query| !query.is_empty()) {
        location.push('?');
        location.push_str(query);
    }
    Some(location)
}

/// Copies request headers for a protocol upgrade, keeping `Connection` and
/// `Upgrade` (and the `Sec-WebSocket-*` handshake headers) that `copy_headers`
/// would strip as hop-by-hop.
fn copy_upgrade_headers(source: &HeaderMap, target: &mut HeaderMap) {
    for (name, value) in source {
        if name == header::CONNECTION || name == header::UPGRADE {
            target.append(name.clone(), value.clone());
            continue;
        }
        if is_hop_by_hop(name) {
            continue;
        }
        target.append(name.clone(), value.clone());
    }
}

fn copy_headers(source: &HeaderMap, target: &mut HeaderMap) {
    let connection_headers = connection_header_names(source);
    for (name, value) in source {
        if is_hop_by_hop(name) || connection_headers.iter().any(|header| header == name) {
            continue;
        }
        target.append(name, value.clone());
    }
}

fn connection_header_names(headers: &HeaderMap) -> Vec<HeaderName> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect()
}

fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "http2-settings"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

fn append_forwarded(headers: &mut HeaderMap, name: HeaderName, value: &str) {
    let value = match headers.get(&name).and_then(|value| value.to_str().ok()) {
        Some(existing) if !existing.is_empty() => format!("{existing}, {value}"),
        _ => value.to_owned(),
    };
    if let Ok(value) = HeaderValue::from_str(&value) {
        headers.insert(name, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_group(host: &str, https: bool) -> crate::config::Group {
        crate::config::Group {
            host: host.into(),
            https,
            paths: Default::default(),
            forwarded_prefix: false,
            rewrite: false,
            preserve_origin: false,
            cookie_namespace: false,
        }
    }

    #[test]
    fn redirects_bare_prefix_to_trailing_slash() {
        let group = crate::config::Group {
            host: "nastty.local:8080".into(),
            https: true,
            paths: [
                ("/qbittorrent".to_string(), "/".to_string()),
                ("/qbittorrent/*".to_string(), "/*".to_string()),
            ]
            .into_iter()
            .collect(),
            forwarded_prefix: false,
            rewrite: false,
            preserve_origin: false,
            cookie_namespace: false,
        };
        let routes =
            crate::route::build_routes(&indexmap::IndexMap::from([("qbit".to_string(), group)]));

        assert_eq!(
            trailing_slash_redirect(&routes, "/qbittorrent", None).as_deref(),
            Some("/qbittorrent/")
        );
        assert_eq!(
            trailing_slash_redirect(&routes, "/qbittorrent", Some("a=1")).as_deref(),
            Some("/qbittorrent/?a=1")
        );
        assert_eq!(
            trailing_slash_redirect(&routes, "/qbittorrent/", None),
            None
        );
        assert_eq!(trailing_slash_redirect(&routes, "/other", None), None);

        // A wildcard route is enough on its own: the bare prefix redirects
        // instead of 404ing.
        let only_wildcard = crate::route::build_routes(&indexmap::IndexMap::from([(
            "qbit".to_string(),
            crate::config::Group {
                host: "nastty.local:8080".into(),
                https: true,
                paths: [("/qbittorrent/*".to_string(), "/*".to_string())]
                    .into_iter()
                    .collect(),
                forwarded_prefix: false,
                rewrite: false,
                preserve_origin: false,
                cookie_namespace: false,
            },
        )]));
        assert_eq!(
            trailing_slash_redirect(&only_wildcard, "/qbittorrent", None).as_deref(),
            Some("/qbittorrent/")
        );
    }

    #[test]
    fn does_not_redirect_an_exact_route_shadowed_by_a_catch_all() {
        let group = |host: &str, from: &str, to: &str| crate::config::Group {
            host: host.into(),
            https: false,
            paths: [(from.to_string(), to.to_string())].into_iter().collect(),
            forwarded_prefix: false,
            rewrite: false,
            preserve_origin: false,
            cookie_namespace: false,
        };
        let routes = crate::route::build_routes(&indexmap::IndexMap::from([
            ("root".to_string(), group("root:1", "/*", "/root/*")),
            (
                "health".to_string(),
                group("health:1", "/health", "/health"),
            ),
        ]));

        assert_eq!(trailing_slash_redirect(&routes, "/health", None), None);
    }

    #[test]
    fn rewrites_origin_and_referer_to_upstream() {
        let group = empty_group("nastty.local:8080", true);
        let route = Route::new("qbit", &group, "/qbittorrent/*", "/*");
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, HeaderValue::from_static("https://cow"));
        headers.insert(
            header::REFERER,
            HeaderValue::from_static("https://cow/qbittorrent/"),
        );

        rewrite_origin_headers(&mut headers, &route, Some("cow"), "https");

        assert_eq!(headers[header::ORIGIN], "https://nastty.local:8080");
        assert_eq!(
            headers[header::REFERER],
            "https://nastty.local:8080/qbittorrent/"
        );
    }

    #[test]
    fn leaves_cross_origin_headers_untouched() {
        let group = empty_group("nastty.local:8080", true);
        let route = Route::new("qbit", &group, "/qbittorrent/*", "/*");
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.test"),
        );
        headers.insert(
            header::REFERER,
            HeaderValue::from_static("https://evil.test/qbittorrent/"),
        );

        rewrite_origin_headers(&mut headers, &route, Some("cow"), "https");

        assert_eq!(headers[header::ORIGIN], "https://evil.test");
        assert_eq!(headers[header::REFERER], "https://evil.test/qbittorrent/");
    }

    #[test]
    fn identifies_hop_by_hop_headers() {
        for name in [
            "connection",
            "http2-settings",
            "keep-alive",
            "proxy-authenticate",
            "proxy-authorization",
            "proxy-connection",
            "te",
            "trailer",
            "transfer-encoding",
            "upgrade",
        ] {
            assert!(is_hop_by_hop(&HeaderName::from_static(name)), "{name}");
        }
        assert!(!is_hop_by_hop(&header::CONTENT_TYPE));
    }

    #[test]
    fn copies_headers_except_connection_named_ones() {
        let mut source = HeaderMap::new();
        source.insert(header::CONNECTION, HeaderValue::from_static("x-drop"));
        source.insert("x-drop", HeaderValue::from_static("no"));
        source.insert("x-keep", HeaderValue::from_static("yes"));
        source.insert(
            header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );

        let mut target = HeaderMap::new();
        copy_headers(&source, &mut target);

        assert!(!target.contains_key("x-drop"));
        assert!(!target.contains_key(header::TRANSFER_ENCODING));
        assert_eq!(target["x-keep"], "yes");
    }

    #[test]
    fn appends_forwarded_for() {
        let mut headers = HeaderMap::new();
        headers.insert(X_FORWARDED_FOR, HeaderValue::from_static("10.0.0.1"));
        append_forwarded(&mut headers, X_FORWARDED_FOR, "10.0.0.2");
        assert_eq!(headers[X_FORWARDED_FOR], "10.0.0.1, 10.0.0.2");
    }

    #[test]
    fn prefixes_root_absolute_urls() {
        let html = r#"<link href="/css/style.css"><script src="/scripts/app.js"></script>"#;
        assert_eq!(
            rewrite_absolute_paths(html, "/app").unwrap(),
            r#"<link href="/app/css/style.css"><script src="/app/scripts/app.js"></script>"#
        );

        let css = "a { background: url(/images/x.png) } b { background: url( '/images/y.png' ) }";
        assert_eq!(
            rewrite_absolute_paths(css, "/app").unwrap(),
            "a { background: url(/app/images/x.png) } b { background: url( '/app/images/y.png' ) }"
        );
    }

    #[test]
    fn leaves_scripts_and_other_strings_alone() {
        // A vendored library: rewriting `"/` here corrupts the regex literal
        // and breaks every page that loads it.
        for script in [
            r#"return(""+t).replace(/&/g,"&amp;").replace(/"/g,"&quot;")"#,
            r#"gradient.to.replace(/\"/,"")"#,
            r#"fetch("/api/v2/x"); a.split("/"); const u = `/api/z`;"#,
            r#"var data="/not-an-attribute""#,
        ] {
            assert_eq!(rewrite_absolute_paths(script, "/app"), None, "{script}");
        }
    }

    #[test]
    fn rewrites_quoted_and_unquoted_css_urls() {
        assert_eq!(
            rewrite_absolute_paths("x { background: url( \"/a.png\" ) }", "/app").unwrap(),
            "x { background: url( \"/app/a.png\" ) }"
        );
        assert_eq!(
            rewrite_absolute_paths("@font-face { src: url(//cdn.test/f.woff) }", "/app"),
            None
        );
    }

    #[test]
    fn leaves_urls_that_do_not_need_a_prefix() {
        let mixed = r#"<a href="//cdn.test/x">a</a><a href="/app/keep">b</a>"#;
        assert_eq!(rewrite_absolute_paths(mixed, "/app"), None);
        assert_eq!(rewrite_absolute_paths("no urls here", "/app"), None);
        // An already-prefixed path with a query or fragment is left alone.
        assert_eq!(
            rewrite_absolute_paths(r#"<a href="/app?x=1">a</a>"#, "/app"),
            None
        );
        assert_eq!(
            rewrite_absolute_paths(r#"<a href="/app#top">a</a>"#, "/app"),
            None
        );
        // `/` is the app's own root, not the panel's, so it gets the prefix.
        assert_eq!(
            rewrite_absolute_paths(r#"<a href="/">c</a>"#, "/app").unwrap(),
            r#"<a href="/app/">c</a>"#
        );
    }

    #[test]
    fn accepts_whitespace_around_the_attribute_equals_sign() {
        let html = r#"<a href = "/x"><img src='/y'>"#;
        assert_eq!(
            rewrite_absolute_paths(html, "/app").unwrap(),
            r#"<a href = "/app/x"><img src='/app/y'>"#
        );
    }

    #[test]
    fn does_not_mistake_identifier_text_for_a_css_url() {
        assert_eq!(rewrite_absolute_paths("curl(/x)", "/app"), None);
        assert_eq!(
            rewrite_absolute_paths("background:url(/x)", "/app").unwrap(),
            "background:url(/app/x)"
        );
    }

    #[test]
    fn strips_only_the_default_port() {
        assert_eq!(strip_default_port("cow:443", "https"), "cow");
        assert_eq!(strip_default_port("cow:80", "http"), "cow");
        assert_eq!(strip_default_port("cow", "https"), "cow");
        assert_eq!(strip_default_port("cow:8080", "https"), "cow:8080");
        assert_eq!(strip_default_port("cow:443", "http"), "cow:443");
        assert_eq!(strip_default_port("[::1]:443", "https"), "[::1]");
    }

    #[test]
    fn canonicalizes_the_default_port_in_origin_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, HeaderValue::from_static("https://cow:443"));
        headers.insert(
            header::REFERER,
            HeaderValue::from_static("https://cow:443/qbittorrent/?x=1"),
        );
        canonicalize_default_port(&mut headers, header::ORIGIN);
        canonicalize_default_port(&mut headers, header::REFERER);

        assert_eq!(headers[header::ORIGIN], "https://cow");
        assert_eq!(headers[header::REFERER], "https://cow/qbittorrent/?x=1");

        // The default port is chosen from the value's own scheme.
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, HeaderValue::from_static("http://cow:80"));
        headers.insert(
            header::REFERER,
            HeaderValue::from_static("http://cow:443/x"),
        );
        canonicalize_default_port(&mut headers, header::ORIGIN);
        canonicalize_default_port(&mut headers, header::REFERER);
        assert_eq!(headers[header::ORIGIN], "http://cow");
        assert_eq!(headers[header::REFERER], "http://cow:443/x");

        // Non-default ports and cross-site origins are left alone.
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, HeaderValue::from_static("https://cow:8443"));
        headers.insert(
            header::REFERER,
            HeaderValue::from_static("https://evil.test:443/x"),
        );
        canonicalize_default_port(&mut headers, header::ORIGIN);
        canonicalize_default_port(&mut headers, header::REFERER);
        assert_eq!(headers[header::ORIGIN], "https://cow:8443");
        // Default ports are canonical everywhere; a cross-site origin stays
        // cross-site, so this does not weaken the check.
        assert_eq!(headers[header::REFERER], "https://evil.test/x");
    }

    #[test]
    fn namespaces_cookies_away_from_other_apps() {
        let mut headers = HeaderMap::new();
        headers.append(
            header::SET_COOKIE,
            HeaderValue::from_static("SID=abc123; path=/; HttpOnly"),
        );
        headers.append(
            header::SET_COOKIE,
            HeaderValue::from_static("theme=dark; path=/"),
        );
        namespace_response_cookies(&mut headers, "rp_qbittorrent_");
        let cookies: Vec<_> = headers
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect();
        assert_eq!(
            cookies,
            [
                "rp_qbittorrent_SID=abc123; path=/; HttpOnly",
                "rp_qbittorrent_theme=dark; path=/"
            ]
        );
    }

    #[test]
    fn restores_namespaced_cookies_and_drops_stale_ones() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("SID=stale; other=1; rp_qbittorrent_SID=fresh"),
        );
        namespace_request_cookies(&mut headers, "rp_qbittorrent_");
        assert_eq!(headers[header::COOKIE], "other=1; SID=fresh");

        // Without a namespaced cookie the header is left alone.
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_static("SID=x; a=b"));
        namespace_request_cookies(&mut headers, "rp_qbittorrent_");
        assert_eq!(headers[header::COOKIE], "SID=x; a=b");
    }

    #[test]
    fn rewrites_redirects_to_the_prefix() {
        let redirect = |location: &str| rewrite_location(location, "/app", "nas:8080", true);

        assert_eq!(redirect("/login").unwrap(), "/app/login");
        assert_eq!(
            redirect("https://nas:8080/login?x=1").unwrap(),
            "/app/login?x=1"
        );
        // URI schemes are case-insensitive.
        assert_eq!(redirect("HTTPS://nas:8080/login").unwrap(), "/app/login");
        assert!(redirect("/app/login").is_none());
        // An already-prefixed path with a query or fragment must not be
        // prefixed twice.
        assert!(redirect("/app?x=1").is_none());
        assert!(redirect("/app#top").is_none());
        assert!(redirect("https://nas:8080/app?x=1").is_none());
        assert!(redirect("https://elsewhere.test/login").is_none());
        assert!(redirect("relative/login").is_none());
        // The upstream's own default port is omitted from the comparison.
        let redirect_with_port =
            |location: &str| rewrite_location(location, "/app", "nas:443", true);
        assert_eq!(
            redirect_with_port("https://nas/login").unwrap(),
            "/app/login"
        );
    }

    #[test]
    fn compares_same_origin_without_the_default_port() {
        // A TLS listener proxying to an ordinary HTTP upstream, so the
        // listener scheme is used for same-origin checks and the upstream
        // scheme for the rewritten origin.
        let group = empty_group("127.0.0.1:8080", false);
        let route = Route::new("app", &group, "/app/*", "/*");
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, HeaderValue::from_static("https://cow"));
        headers.insert(
            header::REFERER,
            HeaderValue::from_static("https://cow/app/"),
        );

        // `Host: cow:443` while the browser omits `:443` from `Origin`.
        rewrite_origin_headers(&mut headers, &route, Some("cow:443"), "https");

        assert_eq!(headers[header::ORIGIN], "http://127.0.0.1:8080");
        assert_eq!(headers[header::REFERER], "http://127.0.0.1:8080/app/");
    }

    #[test]
    fn does_not_rewrite_a_cross_scheme_origin() {
        // Same host, different scheme: an http page must not be accepted as
        // same-origin by an https listener.
        let group = empty_group("127.0.0.1:8080", false);
        let route = Route::new("app", &group, "/app/*", "/*");
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, HeaderValue::from_static("http://cow"));
        headers.insert(header::REFERER, HeaderValue::from_static("http://cow/app/"));

        rewrite_origin_headers(&mut headers, &route, Some("cow"), "https");

        assert_eq!(headers[header::ORIGIN], "http://cow");
        assert_eq!(headers[header::REFERER], "http://cow/app/");
    }

    #[test]
    fn prefers_the_authority_over_the_host_header() {
        let group = empty_group("127.0.0.1:8080", false);
        let route = Route::new("app", &group, "/app/*", "/*");
        let request = Request::builder()
            .uri("https://cow:443/app/x")
            .header(header::HOST, "evil.test")
            .header(header::ORIGIN, "https://cow")
            .body(Body::empty())
            .unwrap();
        let (parts, _) = request.into_parts();

        let mut target = HeaderMap::new();
        copy_upstream_headers(&mut target, &parts, &route, None, "https", false).unwrap();

        // HTTP/2 carries the public host in `:authority`; a mismatched `Host`
        // header must not influence forwarding or same-origin checks.
        assert_eq!(target[X_FORWARDED_HOST], "cow");
        assert_eq!(target[header::ORIGIN], "http://127.0.0.1:8080");
    }
}
