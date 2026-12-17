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
use futures_util::{StreamExt, stream};
use hyper_util::rt::TokioIo;
use tracing::{debug, info, warn};

use crate::{route::Route, state::AppState};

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

mod rewrite;

use rewrite::{DocumentKind, is_root_relative, needs_prefix};

pub async fn handler(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let method = req.method().clone();
    let path = req.uri().path();
    let matched = state
        .routes
        .iter()
        .find(|route| route.capture(path).is_some());
    if matched.is_none_or(Route::is_wildcard)
        && let Some(location) = trailing_slash_redirect(&state.routes, path, req.uri().query())
    {
        return (
            StatusCode::PERMANENT_REDIRECT,
            [(header::LOCATION, location)],
        )
            .into_response();
    }
    let Some(route) = matched else {
        info!(%method, %path, "no route");
        return (StatusCode::NOT_FOUND, "not found\n").into_response();
    };

    let Some(uri) = route.upstream_uri(path, req.uri().query()) else {
        warn!(group = %route.group, %path, "could not build upstream URI");
        return (StatusCode::BAD_GATEWAY, "bad gateway\n").into_response();
    };
    let path = path.to_owned();

    // Captured before the request is forwarded, for the access log: enough to
    // tell why an upstream rejected a request (CSRF headers, session cookie).
    // Only built when debug logging is enabled. Cookie values are never logged.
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

    let mut req = req;
    let downstream = is_protocol_upgrade(req.headers()).then(|| hyper::upgrade::on(&mut req));
    let (parts, body) = req.into_parts();
    let mut request = Request::new(body);
    if let Err(error) = copy_upstream_headers(
        request.headers_mut(),
        &parts,
        route,
        client_ip,
        proto,
        downstream.is_some(),
    ) {
        warn!(group = %route.group, %error, "building upstream request");
        return (StatusCode::BAD_GATEWAY, "bad gateway\n").into_response();
    }
    *request.method_mut() = parts.method;
    *request.uri_mut() = uri;

    let mut upstream =
        match tokio::time::timeout(UPSTREAM_TIMEOUT, state.client.request(request)).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                warn!(group = %route.group, %error, "upstream request failed");
                return (StatusCode::BAD_GATEWAY, "bad gateway\n").into_response();
            }
            Err(_) => {
                warn!(group = %route.group, "upstream request timed out");
                return (StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n").into_response();
            }
        };

    let response = if upstream.status() == StatusCode::SWITCHING_PROTOCOLS {
        let Some(downstream) = downstream.filter(|_| is_protocol_upgrade(upstream.headers()))
        else {
            warn!(group = %route.group, "invalid upstream protocol switch");
            return (StatusCode::BAD_GATEWAY, "bad gateway\n").into_response();
        };
        tunnel(downstream, hyper::upgrade::on(&mut upstream));
        relay_upgrade_response(upstream, route)
    } else {
        relay_response(upstream, route, method == http::Method::HEAD).await
    };

    if let Some(access) = access {
        debug!(
            group = %route.group,
            %method,
            %path,
            status = response.status().as_u16(),
            origin = %access.origin,
            credentials = access.credentials,
            cookie_names = %access.cookies,
            set_cookie = %set_cookie_description(response.headers()),
            "proxied"
        );
    }
    response
}

#[derive(Debug)]
struct AccessLog {
    origin: String,
    credentials: &'static str,
    cookies: String,
}

fn access_log(headers: &HeaderMap) -> AccessLog {
    AccessLog {
        origin: headers
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<Uri>().ok())
            .and_then(|uri| {
                Some(format!(
                    "{}://{}",
                    uri.scheme_str()?,
                    uri.authority()?.host()
                ))
            })
            .unwrap_or_default(),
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
            let (name, _) = pair.split_once('=')?;
            let name = name.trim();
            (!name.is_empty()).then_some(name)
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// `name[attributes]` for each `Set-Cookie`, with the value redacted.
fn set_cookie_description(headers: &HeaderMap) -> String {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(|value| {
            let mut parts = value.split(';').map(str::trim);
            let name = parts
                .next()
                .and_then(|pair| pair.split_once('='))
                .map_or("", |(name, _)| name);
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
            format!("{name}[{attributes}]")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether the request asks to switch protocols (a WebSocket handshake, or any
/// other `Connection: Upgrade` request).
fn is_protocol_upgrade(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::UPGRADE)
        .iter()
        .any(|value| value.to_str().is_ok_and(|value| !value.trim().is_empty()))
        && headers
            .get_all(header::CONNECTION)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
}

/// Tunnel the upgraded connections once the 101 handshake is sent.
fn tunnel(downstream: hyper::upgrade::OnUpgrade, upstream: hyper::upgrade::OnUpgrade) {
    tokio::spawn(async move {
        let (down, up) = match tokio::try_join!(downstream, upstream) {
            Ok(connections) => connections,
            Err(error) => {
                warn!(%error, "connection upgrade failed");
                return;
            }
        };
        let mut down = TokioIo::new(down);
        let mut up = TokioIo::new(up);
        // Copy until both write halves close so a half-close does not truncate
        // the other side's response.
        if let Err(error) = tokio::io::copy_bidirectional(&mut down, &mut up).await {
            warn!(%error, "upgraded connection copy failed");
        }
    });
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
    copy_headers(source, target, upgrade);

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

    for name in [X_REAL_IP, X_FORWARDED_HOST, X_FORWARDED_PREFIX] {
        target.remove(name);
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
        && let Some(kind) = rewrite_candidate(parts.status, &parts.headers)
    {
        match buffer_body(Body::new(body), REWRITE_BODY_LIMIT, REWRITE_BUFFER_TIMEOUT).await {
            Ok(RewriteBody::Streamed(body)) => {
                debug!(
                    group = %route.group,
                    prefix,
                    "response too large or slow to rewrite; streaming"
                );
                return relay(parts, body, location, route);
            }
            Ok(RewriteBody::Complete(bytes)) => {
                if let Some(text) = std::str::from_utf8(&bytes)
                    .ok()
                    .and_then(|text| kind.rewrite(text, prefix))
                {
                    debug!(
                        group = %route.group,
                        prefix,
                        bytes = text.len(),
                        "rewrote response body"
                    );
                    let length = text.len();
                    let mut response = relay(parts, Body::from(text), location, route);
                    let headers = response.headers_mut();
                    // Values describing the original representation are stale.
                    for name in [
                        "etag",
                        "last-modified",
                        "accept-ranges",
                        "content-location",
                        "content-md5",
                        "content-digest",
                        "repr-digest",
                        "digest",
                    ] {
                        headers.remove(name);
                    }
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
    copy_headers(&parts.headers, response.headers_mut(), false);
    if let Some(namespace) = route.cookie_prefix() {
        namespace_response_cookies(response.headers_mut(), namespace);
    }
    if let Some(location) = location
        && let Some(value) = response.headers_mut().get_mut(header::LOCATION)
    {
        *value = location;
    }
    response
}

/// A body buffered for rewriting, or replayed as a stream when it is too large
/// or takes too long.
enum RewriteBody {
    Complete(Vec<u8>),
    Streamed(Body),
}

/// Read data up to either bound and replay already-read bytes on fallback.
/// The rewriting path does not forward hop-specific trailers.
async fn buffer_body(
    body: Body,
    limit: usize,
    timeout: Duration,
) -> Result<RewriteBody, axum::Error> {
    let mut chunks = Vec::<Bytes>::new();
    let mut size = 0usize;
    let mut body = body.into_data_stream();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match tokio::time::timeout_at(deadline, body.next()).await {
            Ok(Some(chunk)) => {
                let chunk = chunk?;
                size = size.saturating_add(chunk.len());
                chunks.push(chunk);
                if size > limit {
                    break;
                }
            }
            Ok(None) => {
                let mut bytes = Vec::with_capacity(size);
                for chunk in chunks {
                    bytes.extend_from_slice(&chunk);
                }
                return Ok(RewriteBody::Complete(bytes));
            }
            Err(_) => break,
        }
    }
    let replay = stream::iter(chunks.into_iter().map(Ok::<_, axum::Error>));
    Ok(RewriteBody::Streamed(Body::from_stream(replay.chain(body))))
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

/// A plain 200 HTML/CSS response can be rewritten. A known oversized body
/// can skip buffering altogether; an unknown size is checked while buffering.
fn rewrite_candidate(status: StatusCode, headers: &HeaderMap) -> Option<DocumentKind> {
    if status != StatusCode::OK
        || headers.contains_key(header::CONTENT_ENCODING)
        || headers.contains_key(header::CONTENT_RANGE)
        || headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse::<usize>().ok())
            .is_some_and(|length| length > REWRITE_BODY_LIMIT)
    {
        return None;
    }
    let mime = headers
        .get(header::CONTENT_TYPE)?
        .to_str()
        .ok()?
        .split(';')
        .next()?
        .trim();
    if mime.eq_ignore_ascii_case("text/html") {
        Some(DocumentKind::Html)
    } else if mime.eq_ignore_ascii_case("application/xhtml+xml") {
        Some(DocumentKind::Xhtml)
    } else if mime.eq_ignore_ascii_case("text/css") {
        Some(DocumentKind::Css)
    } else {
        None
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
    if location.starts_with('/') {
        return needs_prefix(location, prefix)
            .then(|| HeaderValue::from_str(&format!("{prefix}{location}")).ok())
            .flatten();
    }

    let (url, fragment) = location.split_once('#').unwrap_or((location, ""));
    let uri = url.parse::<Uri>().ok()?;
    let scheme = if upstream_https { "https" } else { "http" };
    if !same_authority(&uri, upstream_host, scheme) || !is_root_relative(uri.path()) {
        return None;
    }
    let path = uri.path();
    let base = if needs_prefix(path, prefix) {
        prefix
    } else {
        ""
    };
    let mut target = format!("{base}{path}");
    if let Some(query) = uri.query() {
        target.push('?');
        target.push_str(query);
    }
    if location.contains('#') {
        target.push('#');
        target.push_str(fragment);
    }
    HeaderValue::from_str(&target).ok()
}

/// Relays a `101 Switching Protocols` response, preserving the `Connection`
/// and `Upgrade` headers needed by the tunnel.
fn relay_upgrade_response(
    response: hyper::Response<hyper::body::Incoming>,
    route: &Route,
) -> Response {
    let (parts, _) = response.into_parts();
    let mut response = Response::new(Body::empty());
    *response.status_mut() = parts.status;
    *response.version_mut() = parts.version;
    let headers = response.headers_mut();
    copy_headers(&parts.headers, headers, true);
    if let Some(namespace) = route.cookie_prefix() {
        namespace_response_cookies(headers, namespace);
    }
    response
}

/// Drops the default port (`:443` for https, `:80` for http) from an
/// `authority`. qBittorrent compares host and port between `Origin`/`Referer`
/// and `X-Forwarded-Host`, and browsers never include the default port in those
/// headers, so a literal `Host: cow:443` would otherwise not match.
fn strip_default_port<'a>(host: &'a str, proto: &str) -> &'a str {
    let default = if proto.eq_ignore_ascii_case("https") {
        443
    } else if proto.eq_ignore_ascii_case("http") {
        80
    } else {
        return host;
    };
    match host.rsplit_once(':') {
        Some((name, port))
            if (!name.contains(':') || name.ends_with(']'))
                && port.parse::<u16>() == Ok(default) =>
        {
            name
        }
        _ => host,
    }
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
    let Some(authority) = uri.authority() else {
        return;
    };
    let host = strip_default_port(authority.as_str(), scheme);
    if host == authority.as_str() {
        return;
    }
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
    if !uri
        .scheme_str()
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case(proto))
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
    if path.ends_with('/') || !is_root_relative(path) {
        return None;
    }
    let wildcard = routes
        .iter()
        .any(|route| route.is_wildcard() && route.prefix().strip_suffix('/') == Some(path));
    if !wildcard {
        return None;
    }
    let mut location = format!("{path}/");
    if let Some(query) = query {
        location.push('?');
        location.push_str(query);
    }
    Some(location)
}

/// Copy end-to-end headers, plus the pair needed for a protocol switch.
fn copy_headers(source: &HeaderMap, target: &mut HeaderMap, upgrade: bool) {
    let connection_headers = connection_header_names(source);
    for (name, value) in source {
        if upgrade && name == header::UPGRADE
            || !is_hop_by_hop(name) && !connection_headers.contains(name)
        {
            target.append(name, value.clone());
        }
    }
    if upgrade {
        target.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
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
    let value = headers
        .get_all(&name)
        .iter()
        .filter_map(|entry| entry.to_str().ok())
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .chain(std::iter::once(value))
        .collect::<Vec<_>>()
        .join(", ");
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
        copy_headers(&source, &mut target, false);

        assert!(!target.contains_key("x-drop"));
        assert!(!target.contains_key(header::TRANSFER_ENCODING));
        assert_eq!(target["x-keep"], "yes");
    }

    #[tokio::test]
    async fn replays_buffered_and_later_bytes_when_rewrite_times_out() {
        let first = stream::iter([Ok::<_, axum::Error>(axum::body::Bytes::from_static(
            b"first",
        ))]);
        let (release, pending) = tokio::sync::oneshot::channel();
        let second = stream::once(async {
            pending.await.unwrap();
            Ok::<_, axum::Error>(axum::body::Bytes::from_static(b"second"))
        });
        let body = Body::from_stream(first.chain(second));
        let RewriteBody::Streamed(body) = buffer_body(body, 100, Duration::from_millis(10))
            .await
            .unwrap()
        else {
            panic!("slow body should be streamed");
        };
        release.send(()).unwrap();
        assert_eq!(
            axum::body::to_bytes(body, 100).await.unwrap(),
            "firstsecond"
        );
    }

    #[test]
    fn appends_forwarded_for() {
        let mut headers = HeaderMap::new();
        headers.insert(X_FORWARDED_FOR, HeaderValue::from_static("10.0.0.1"));
        headers.append(X_FORWARDED_FOR, HeaderValue::from_static("10.0.0.2"));
        append_forwarded(&mut headers, X_FORWARDED_FOR, "10.0.0.3");
        assert_eq!(headers[X_FORWARDED_FOR], "10.0.0.1, 10.0.0.2, 10.0.0.3");
        assert_eq!(headers.get_all(X_FORWARDED_FOR).iter().count(), 1);
    }

    #[test]
    fn strips_only_the_default_port() {
        assert_eq!(strip_default_port("cow:443", "https"), "cow");
        assert_eq!(strip_default_port("cow:80", "http"), "cow");
        assert_eq!(strip_default_port("cow", "https"), "cow");
        assert_eq!(strip_default_port("cow:8080", "https"), "cow:8080");
        assert_eq!(strip_default_port("cow:443", "http"), "cow:443");
        assert_eq!(strip_default_port("[::1]:443", "https"), "[::1]");
        assert_eq!(strip_default_port("cow:0443", "https"), "cow");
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
        assert_eq!(redirect("https://nas:8080/app?x=1").unwrap(), "/app?x=1");
        assert_eq!(
            redirect("https://nas:8080?x=1#top").unwrap(),
            "/app/?x=1#top"
        );
        assert_eq!(
            redirect("https://nas:8080/login#top").unwrap(),
            "/app/login#top"
        );
        assert!(redirect("https://nas:8080//foo").is_none());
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
