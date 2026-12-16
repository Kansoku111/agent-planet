//! HTTP on the loopback listener (the old server/http-routes.js): health and quit, attachments,
//! local images, the built UI and Claude Code's hooks. The team endpoints come with teams.

use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as Segment, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use flate2::{Compression, write::GzEncoder};
use percent_encoding::percent_decode_str;
use serde_json::json;

use crate::claude::hooks;
use crate::instance::APP_NAME;
use crate::server::Site;
use crate::ws;

pub fn routes(site: Arc<Site>) -> axum::Router {
    let mut router = axum::Router::new().route("/ws", any(ws::upgrade));
    // Agents on this PC only.
    if !site.remote {
        router = router.route("/mcp/{id}", any(mcp_endpoint));
    }
    router
        .fallback(handle)
        .layer(middleware::from_fn(security_headers))
        .with_state(site)
}

async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}

/// Only the listener's own names are answered, so a page cannot reach the app through a DNS
/// name it points at this PC: the loopback names, or for phones the tailnet address and this
/// PC's MagicDNS names.
pub fn host_ok(site: &Site, host: &str) -> bool {
    if site.remote {
        return site.app.ops.remote.host_ok(host);
    }
    host == format!("127.0.0.1:{}", site.port) || host == format!("localhost:{}", site.port)
}

/// A query parameter, decoded as `URLSearchParams` would.
pub(crate) fn query(uri: &Uri, name: &str) -> Option<String> {
    uri.query()?.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = value.replace('+', " ");
        (key == name).then(|| percent_decode_str(&value).decode_utf8_lossy().into_owned())
    })
}

/// Whether the request carries the token, compared without stopping at the first difference.
pub fn authorized(site: &Site, uri: &Uri) -> bool {
    let given = query(uri, "t").unwrap_or_default();
    if site.remote {
        return site.app.ops.remote.token_matches(&given);
    }
    let token = site.app.token.as_bytes();
    given.len() == token.len()
        && given
            .bytes()
            .zip(token)
            .fold(0, |difference, (a, b)| difference | (a ^ b))
            == 0
}

fn reply(
    status: StatusCode,
    content_type: &'static str,
    cache: Option<&'static str>,
    body: impl Into<Body>,
) -> Response {
    let mut response = Response::new(body.into());
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Some(cache) = cache {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    }
    response
}

fn text(status: StatusCode, body: &'static str) -> Response {
    reply(status, "text/plain; charset=utf-8", None, body)
}

/// MCP servers the app serves to agents (src/builtin_mcp.rs). Each address has a bearer token
/// of its own, not the window's.
async fn mcp_endpoint(
    State(site): State<Arc<Site>>,
    Segment(id): Segment<String>,
    request: Request,
) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !host_ok(&site, host) {
        return text(StatusCode::MISDIRECTED_REQUEST, "misdirected request");
    }
    let response = site.app.builtin_mcp.http.handle(&id, request).await;
    response.map(Body::new)
}

async fn handle(State(site): State<Arc<Site>>, request: Request) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !host_ok(&site, host) {
        return text(StatusCode::MISDIRECTED_REQUEST, "misdirected request");
    }
    // A Claude Code task's hooks, authenticated by the secret only that process knows.
    if hooks::is_hook_path(request.uri().path()) {
        return hooks::handle(&site, request).await;
    }
    let uri = request.uri();
    let path = uri.path();
    let app = &site.app;
    match path {
        "/api/ping" if !site.remote => {
            let status = json!({
                "app": APP_NAME, "version": env!("CARGO_PKG_VERSION"), "codeStamp": app.code_stamp,
                "busy": app.busy(), "clients": app.hub.count(),
                "remoteClients": app.hub.remote_count(),
            });
            reply(StatusCode::OK, "application/json", None, status.to_string())
        }
        // A newer launch asks this instance to make way; never while agents work.
        "/api/quit" if !site.remote => {
            if request.method() != Method::POST || !authorized(&site, uri) {
                text(StatusCode::FORBIDDEN, "forbidden")
            } else if app.busy() {
                text(StatusCode::CONFLICT, "busy")
            } else {
                // The graceful shutdown still sends this answer.
                app.shutdown.cancel();
                text(StatusCode::OK, "bye")
            }
        }
        // Lets a page tell a token that no longer works from a server that is down.
        "/api/auth" => {
            let (status, body) = if authorized(&site, uri) {
                (StatusCode::OK, "ok")
            } else {
                (StatusCode::FORBIDDEN, "forbidden")
            };
            reply(status, "text/plain; charset=utf-8", Some("no-store"), body)
        }
        _ if path.starts_with("/attachments/") => {
            if !authorized(&site, uri) {
                return text(StatusCode::FORBIDDEN, "forbidden");
            }
            attachment(&site, path.rsplit('/').next().unwrap_or("")).await
        }
        // Images an answer shows (`![](generated-images/cat.png)`), by absolute path.
        "/local-image" => {
            if !authorized(&site, uri) {
                return text(StatusCode::FORBIDDEN, "forbidden");
            }
            local_image(
                Path::new(&query(uri, "path").unwrap_or_default()),
                request.headers(),
            )
            .await
        }
        _ if request.method() != Method::GET && request.method() != Method::HEAD => {
            text(StatusCode::METHOD_NOT_ALLOWED, "method not allowed")
        }
        _ => static_file(&site.web_dist, path, accepts_gzip(request.headers())).await,
    }
}

/// Attachment files are named by the server: a hex id and an image extension.
async fn attachment(site: &Site, name: &str) -> Response {
    let valid = name.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty()
            && stem
                .chars()
                .all(|c| matches!(c, 'a'..='f' | '0'..='9' | '-'))
            && matches!(extension, "png" | "jpg" | "gif" | "webp")
    });
    if !valid {
        return text(StatusCode::NOT_FOUND, "not found");
    }
    let file = site.app.paths.attachments.join(name);
    match tokio::fs::read(&file).await {
        Ok(bytes) => reply(
            StatusCode::OK,
            content_type(&file),
            Some("private, max-age=86400"),
            bytes,
        ),
        Err(_) => text(StatusCode::NOT_FOUND, "not found"),
    }
}

async fn local_image(file: &Path, headers: &HeaderMap) -> Response {
    let content_type = content_type(file);
    // The page only asks for files `file.stat` found, which are never shares or devices; this
    // keeps any other request from reaching one too.
    if !content_type.starts_with("image/")
        || !file.is_absolute()
        || crate::file_refs::names_another_place(file)
    {
        return text(StatusCode::NOT_FOUND, "not found");
    }
    // The file can change under the same path, so the page asks each time, and a phone does not
    // download an unchanged picture again (`304`).
    let Ok(meta) = tokio::fs::metadata(file).await else {
        return text(StatusCode::NOT_FOUND, "not found");
    };
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_nanos());
    let etag = format!("\"{:x}-{modified:x}\"", meta.len());
    let known = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(',').any(|tag| tag.trim() == etag));
    if known {
        let mut response = reply(
            StatusCode::NOT_MODIFIED,
            content_type,
            Some("private, no-cache"),
            Body::empty(),
        );
        if let Ok(value) = HeaderValue::from_str(&etag) {
            response.headers_mut().insert(header::ETAG, value);
        }
        return response;
    }
    match tokio::fs::read(file).await {
        Ok(bytes) => {
            let mut response = reply(
                StatusCode::OK,
                content_type,
                Some("private, no-cache"),
                bytes,
            );
            if let Ok(value) = HeaderValue::from_str(&etag) {
                response.headers_mut().insert(header::ETAG, value);
            }
            // An SVG may carry script; as an <img> it never runs, opened directly it must not either.
            if content_type == "image/svg+xml" {
                let policy = HeaderValue::from_static(
                    "default-src 'none'; style-src 'unsafe-inline'; sandbox",
                );
                response
                    .headers_mut()
                    .insert(header::CONTENT_SECURITY_POLICY, policy);
            }
            response
        }
        Err(_) => text(StatusCode::NOT_FOUND, "not found"),
    }
}

fn content_type(file: &Path) -> &'static str {
    let extension = file
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match extension.as_str() {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "json" => "application/json",
        "webmanifest" => "application/manifest+json",
        _ => "application/octet-stream",
    }
}

/// The file in `root` a request path names. The error is the status to answer with: 400 for a
/// path that does not decode, 403 for one that would leave `root`.
fn within(root: &Path, request_path: &str) -> Result<PathBuf, StatusCode> {
    // `percent_decode_str` keeps a broken escape such as `%zz` as it is; the old app refused it.
    let broken_escape = request_path.split('%').skip(1).any(|rest| {
        !matches!(rest.as_bytes(), [a, b, ..] if a.is_ascii_hexdigit() && b.is_ascii_hexdigit())
    });
    if broken_escape {
        return Err(StatusCode::BAD_REQUEST);
    }
    let decoded = percent_decode_str(request_path)
        .decode_utf8()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let relative = Path::new(decoded.trim_start_matches('/'));
    // Only plain names: no `..`, drive, root or (on Windows) a backslash that starts one.
    let plain = relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)));
    if plain {
        Ok(root.join(relative))
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

/// Minimum body size worth gzip-compressing over Tailscale.
const GZIP_MIN_BYTES: usize = 1024;

fn accepts_gzip(headers: &HeaderMap) -> bool {
    let Some(value) = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    value.split(',').any(|entry| {
        let mut parts = entry.split(';').map(str::trim);
        let Some(coding) = parts.next() else {
            return false;
        };
        if !coding.eq_ignore_ascii_case("gzip") {
            return false;
        }
        !parts.any(|param| {
            param
                .strip_prefix("q=")
                .or_else(|| param.strip_prefix("Q="))
                .is_some_and(|q| q.trim().parse::<f32>().is_ok_and(|weight| weight <= 0.0))
        })
    })
}

fn compressible(content_type: &str) -> bool {
    content_type.starts_with("text/")
        || matches!(
            content_type,
            "application/json" | "application/manifest+json" | "image/svg+xml"
        )
}

fn static_reply(
    content_type: &'static str,
    cache: &'static str,
    bytes: Vec<u8>,
    gzip: bool,
) -> Response {
    if gzip && bytes.len() >= GZIP_MIN_BYTES && compressible(content_type) {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        if encoder.write_all(&bytes).is_ok()
            && let Ok(compressed) = encoder.finish()
            && compressed.len() < bytes.len()
        {
            let mut response = reply(StatusCode::OK, content_type, Some(cache), compressed);
            let headers = response.headers_mut();
            headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
            return response;
        }
    }
    let mut response = reply(StatusCode::OK, content_type, Some(cache), bytes);
    if compressible(content_type) {
        response
            .headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    response
}

async fn static_file(web_dist: &Path, path: &str, gzip: bool) -> Response {
    let file = match within(web_dist, path) {
        Ok(file) => file,
        Err(StatusCode::FORBIDDEN) => return text(StatusCode::FORBIDDEN, "forbidden"),
        Err(status) => return text(status, "bad request"),
    };
    if file.is_file()
        && let Ok(bytes) = tokio::fs::read(&file).await
    {
        // Vite puts a content hash in the names under assets/.
        let cache = if path.starts_with("/assets/") {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };
        return static_reply(content_type(&file), cache, bytes, gzip);
    }
    // Single-page app: unknown paths get index.html.
    match tokio::fs::read(web_dist.join("index.html")).await {
        Ok(bytes) => static_reply("text/html; charset=utf-8", "no-cache", bytes, gzip),
        Err(_) => text(
            StatusCode::INTERNAL_SERVER_ERROR,
            "UI がビルドされていません。`npm run build` を実行してください。",
        )
        .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_paths_cannot_leave_the_ui_folder() {
        let root = Path::new("/ui");
        assert_eq!(
            within(root, "/assets/a.js"),
            Ok(root.join("assets").join("a.js"))
        );
        assert_eq!(within(root, "/"), Ok(root.join("")));
        for path in [
            "/../secret",
            "/assets/%2e%2e/%2e%2e/secret",
            "/%2Fetc/passwd/..",
            "/a/%2e%2e",
        ] {
            assert_eq!(within(root, path), Err(StatusCode::FORBIDDEN), "{path}");
        }
        if cfg!(windows) {
            for path in [
                "/..%5Csecret",
                "/C:/Windows/win.ini",
                "/C:%5CWindows",
                "/%5C%5Chost%5Cshare",
            ] {
                assert_eq!(within(root, path), Err(StatusCode::FORBIDDEN), "{path}");
            }
        }
        for path in ["/%zz", "/a%2", "/%", "/%ff%fe"] {
            assert_eq!(within(root, path), Err(StatusCode::BAD_REQUEST), "{path}");
        }
    }
}
