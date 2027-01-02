//! Requests, answers and the list of addresses. Answers have the same form as those of the original.
use crate::cfg::cfg;
use crate::json::J;
use crate::users::User;
use crate::{auth, error, info, settings, util};
use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, Response, StatusCode};
use bytes::Bytes;
use futures_util::future::BoxFuture;
use futures_util::StreamExt;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

pub type Res = Result<Response<Body>, Fail>;

/// An answer that ends a request early
pub enum Fail {
    Code(u16),
    Text(u16, String),
    Json(u16, Value),
    Error(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for Fail {
    fn from(error: E) -> Self {
        Fail::Error(error.into())
    }
}

pub fn fail<T>(code: u16, text: impl Into<String>) -> Result<T, Fail> {
    Err(Fail::Text(code, text.into()))
}

pub struct Req {
    pub method: Method,
    /// Without the base path
    pub path: String,
    /// As the browser sent it
    pub params: HashMap<&'static str, String>,
    pub query: HashMap<String, String>,
    pub headers: HeaderMap,
    pub cookies: HashMap<String, String>,
    pub ip: String,
    /// "http://host/audiobookshelf"
    pub prefix: String,
    pub origin: String,
    pub secure: bool,
    /// JSON and form fields
    pub body: Value,
    /// Other content, not read yet
    pub stream: parking_lot::Mutex<Option<Body>>,
    user: Option<Arc<User>>,
}

impl Req {
    pub fn user(&self) -> &Arc<User> {
        self.user.as_ref().expect("checked before the handler")
    }
    pub fn maybe_user(&self) -> Option<&Arc<User>> {
        self.user.as_ref()
    }
    pub fn p(&self, name: &str) -> &str {
        self.params.get(name).map_or("", String::as_str)
    }
    pub fn q(&self, name: &str) -> &str {
        self.query.get(name).map_or("", String::as_str)
    }
    pub fn flag(&self, name: &str) -> bool {
        self.q(name) == "1"
    }
    /// A whole number of the query. Negative numbers and other text count as missing.
    pub fn number(&self, name: &str) -> Option<i64> {
        let text = self.q(name).trim();
        let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    }
    pub fn header(&self, name: &str) -> &str {
        header_text(&self.headers, name)
    }
    pub fn need_admin(&self) -> Result<(), Fail> {
        if self.user().is_admin() {
            return Ok(());
        }
        error!("Non-admin user \"{}\" attempted to access {} {}", self.user().name(), self.method, self.path);
        Err(Fail::Code(403))
    }
    pub fn fields(&self) -> Map<String, Value> {
        self.body.as_object().cloned().unwrap_or_default()
    }
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("")
}

// Answers

fn build(code: u16, kind: &'static str, body: impl Into<Body>) -> Response<Body> {
    let mut response = Response::new(body.into());
    *response.status_mut() = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    response
}

pub fn json(value: impl serde::Serialize) -> Res {
    json_code(200, value)
}

/// For what is JSON already
pub fn json_text(text: impl Into<Body>) -> Res {
    Ok(build(200, "application/json; charset=utf-8", text))
}

pub fn json_code(code: u16, value: impl serde::Serialize) -> Res {
    Ok(build(code, "application/json; charset=utf-8", serde_json::to_vec(&value)?))
}

pub fn code(code: u16) -> Res {
    Ok(build(code, "text/plain; charset=utf-8", StatusCode::from_u16(code).ok().and_then(|s| s.canonical_reason()).unwrap_or("").to_string()))
}

/// Done. "OK" in words, like the original.
pub fn ok() -> Res {
    code(200)
}

pub fn text(code: u16, text: impl Into<String>) -> Res {
    Ok(build(code, "text/html; charset=utf-8", text.into()))
}

pub fn content(kind: &'static str, body: impl Into<Body>) -> Response<Body> {
    build(200, kind, body)
}

pub fn redirect(code: u16, to: &str) -> Res {
    let mut response = build(code, "text/plain; charset=utf-8", format!("Found. Redirecting to {to}"));
    response.headers_mut().insert(header::LOCATION, HeaderValue::from_str(&safe_header(to))?);
    Ok(response)
}

/// Characters that are not allowed in a header are written as %XX
pub fn safe_header(text: &str) -> String {
    text.chars().map(|c| if c.is_ascii_graphic() || c == ' ' { c.to_string() } else { util::encode_uri(&c.to_string()) }).collect()
}

pub fn with(mut response: Response<Body>, name: &str, value: &str) -> Response<Body> {
    if let (Ok(name), Ok(value)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(value)) {
        response.headers_mut().append(name, value);
    }
    response
}

/// Like `with`, but in place of a header of the same name
pub fn replace_header(mut response: Response<Body>, name: &'static str, value: &str) -> Response<Body> {
    if let Ok(value) = HeaderValue::from_str(value) {
        response.headers_mut().insert(name, value);
    }
    response
}

/// The name of a download, also with letters outside of English
pub fn attachment(response: Response<Body>, name: &str) -> Response<Body> {
    let ascii: String = name.chars().map(|c| if c.is_ascii() && !c.is_ascii_control() && c != '"' && c != '\\' { c } else { '?' }).collect();
    let value = if ascii == name { format!("attachment; filename=\"{ascii}\"") } else { format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{}", util::encode_uri(name)) };
    with(response, "content-disposition", &value)
}

pub struct Cookie<'a> {
    pub name: &'a str,
    pub value: &'a str,
    /// Seconds. 0 removes the cookie.
    pub age: i64,
    pub extra: &'a str,
}

pub fn set_cookie(response: Response<Body>, cookie: Cookie) -> Response<Body> {
    let expires = chrono::DateTime::from_timestamp_millis(if cookie.age == 0 { 0 } else { crate::db::now() + cookie.age * 1000 }).unwrap_or_default().format("%a, %d %b %Y %H:%M:%S GMT");
    let age = if cookie.age == 0 { String::new() } else { format!("Max-Age={}; ", cookie.age) };
    with(response, "set-cookie", &format!("{}={}; {age}Path=/; Expires={expires}{}", cookie.name, util::encode_uri(cookie.value), cookie.extra))
}

fn http_date(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).unwrap_or_default().format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

/// "bytes=0-99" for a file of `size` bytes. None: no or an unusable header. Some(Err): outside of the file.
fn range(header: &str, size: u64) -> Option<Result<(u64, u64), ()>> {
    let ranges = header.strip_prefix("bytes=")?;
    if ranges.contains(',') {
        return None;
    }
    let (start, end) = ranges.trim().split_once('-')?;
    let (start, end) = match (start.trim().parse::<u64>(), end.trim().parse::<u64>()) {
        (Ok(start), Ok(end)) => (start, end.min(size.saturating_sub(1))),
        (Ok(start), Err(_)) if end.trim().is_empty() => (start, size.saturating_sub(1)),
        (Err(_), Ok(last)) if start.trim().is_empty() => (size.saturating_sub(last), size.saturating_sub(1)),
        _ => return None,
    };
    Some(if start > end || start >= size { Err(()) } else { Ok((start, end)) })
}

/// Sends a file, or the part that the player asked for
pub async fn send_file(req: &Req, path: &str, kind: Option<&str>) -> Res {
    if let Some(x_accel) = &cfg().x_accel {
        let encoded = util::posix_str(path).split('/').map(util::encode_uri).collect::<Vec<_>>().join("/");
        return Ok(with(build(200, "text/plain", ""), "x-accel-redirect", &format!("{x_accel}{encoded}")));
    }
    let Ok(mut file) = tokio::fs::File::open(path).await else { return code(404) };
    let meta = file.metadata().await?;
    if !meta.is_file() {
        return code(404);
    }
    let size = meta.len();
    let modified = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as i64);
    let etag = format!("W/\"{size:x}-{modified:x}\"");
    let base = |code: u16, body: Body| {
        let mut response = build(code, "application/octet-stream", body);
        if let Ok(kind) = HeaderValue::from_str(kind.unwrap_or_else(|| util::mime_type(path))) {
            response.headers_mut().insert(header::CONTENT_TYPE, kind);
        }
        let response = with(with(response, "etag", &etag), "last-modified", &http_date(modified));
        with(with(response, "accept-ranges", "bytes"), "cache-control", "public, max-age=0")
    };
    if req.header("if-none-match").split(',').any(|t| t.trim() == etag) {
        return Ok(base(304, Body::empty()));
    }
    let if_range = req.header("if-range");
    let wanted = if if_range.is_empty() || if_range == etag || if_range == http_date(modified) { range(req.header("range"), size) } else { None };
    let (status, start, length) = match wanted {
        Some(Err(())) => return Ok(with(build(416, "text/plain; charset=utf-8", "Range Not Satisfiable"), "content-range", &format!("bytes */{size}"))),
        Some(Ok((start, end))) => (206, start, end - start + 1),
        None => (200, 0, size),
    };
    let body = if req.method == Method::HEAD {
        Body::empty()
    } else {
        if start > 0 {
            file.seek(std::io::SeekFrom::Start(start)).await?;
        }
        Body::from_stream(tokio_util::io::ReaderStream::with_capacity(file.take(length), 64 * 1024))
    };
    let mut response = with(base(status, body), "content-length", &length.to_string());
    if status == 206 {
        response = with(response, "content-range", &format!("bytes {start}-{}/{size}", start + length - 1));
    }
    Ok(response)
}

// Addresses

type Handler = Box<dyn Fn(Req) -> BoxFuture<'static, Res> + Send + Sync>;

struct Route {
    method: Method,
    parts: Vec<&'static str>,
    open: bool,
    handler: Handler,
}

#[derive(Default)]
pub struct Routes {
    list: Vec<Route>,
}

impl Routes {
    fn add<F, Fut>(&mut self, method: Method, path: &'static str, open: bool, f: F)
    where
        F: Fn(Req) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Res> + Send + 'static,
    {
        self.list.push(Route { method, parts: path.split('/').filter(|p| !p.is_empty()).collect(), open, handler: Box::new(move |req| Box::pin(f(req))) });
    }
    /// Without signing in
    pub fn open<F, Fut>(&mut self, method: Method, path: &'static str, f: F)
    where
        F: Fn(Req) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Res> + Send + 'static,
    {
        self.add(method, path, true, f);
    }
    pub fn get<F, Fut>(&mut self, path: &'static str, f: F)
    where
        F: Fn(Req) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Res> + Send + 'static,
    {
        self.add(Method::GET, path, false, f);
    }
    pub fn post<F, Fut>(&mut self, path: &'static str, f: F)
    where
        F: Fn(Req) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Res> + Send + 'static,
    {
        self.add(Method::POST, path, false, f);
    }
    pub fn patch<F, Fut>(&mut self, path: &'static str, f: F)
    where
        F: Fn(Req) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Res> + Send + 'static,
    {
        self.add(Method::PATCH, path, false, f);
    }
    pub fn delete<F, Fut>(&mut self, path: &'static str, f: F)
    where
        F: Fn(Req) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Res> + Send + 'static,
    {
        self.add(Method::DELETE, path, false, f);
    }

    /// The first address that fits, as in the original. ":name" is one part, "*" is the rest.
    fn find(&self, method: &Method, path: &str) -> Option<(&Route, HashMap<&'static str, String>)> {
        let method = if method == Method::HEAD { &Method::GET } else { method };
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        'routes: for route in self.list.iter().filter(|r| r.method == *method) {
            let mut params = HashMap::new();
            for (i, part) in route.parts.iter().enumerate() {
                if *part == "*" {
                    params.insert("*", parts.get(i..).unwrap_or(&[]).iter().map(|p| util::decode_uri(p)).collect::<Vec<_>>().join("/"));
                    return Some((route, params));
                }
                let optional = part.ends_with('?');
                match (part.strip_prefix(':'), parts.get(i)) {
                    (Some(name), Some(value)) => {
                        params.insert(name.trim_end_matches('?'), util::decode_uri(value));
                    }
                    (None, Some(value)) if part.eq_ignore_ascii_case(value) => {}
                    (Some(_), None) if optional => {}
                    _ => continue 'routes,
                }
            }
            if parts.len() <= route.parts.len() {
                return Some((route, params));
            }
        }
        None
    }
}

fn parse_query(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (key, value) in url::form_urlencoded::parse(text.as_bytes()) {
        // The first one counts
        out.entry(key.into_owned()).or_insert_with(|| value.into_owned());
    }
    out
}

fn parse_cookies(headers: &HeaderMap) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for header in headers.get_all(header::COOKIE) {
        for cookie in header.to_str().unwrap_or("").split(';') {
            if let Some((name, value)) = cookie.split_once('=') {
                out.entry(name.trim().to_string()).or_insert_with(|| util::decode_uri(value.trim().trim_matches('"')));
            }
        }
    }
    out
}

/// The address of the listener, also behind a proxy
fn client_ip(headers: &HeaderMap, remote: Option<SocketAddr>) -> String {
    let is_ip = |text: &str| text.parse::<std::net::IpAddr>().is_ok();
    if is_ip(header_text(headers, "x-client-ip")) {
        return header_text(headers, "x-client-ip").to_string();
    }
    for part in header_text(headers, "x-forwarded-for").split(',') {
        let part = part.trim();
        let host = if part.matches(':').count() == 1 { part.split(':').next().unwrap_or("") } else { part };
        if is_ip(host) {
            return host.to_string();
        }
    }
    for name in ["cf-connecting-ip", "fastly-client-ip", "true-client-ip", "x-real-ip", "x-cluster-client-ip", "x-forwarded", "forwarded-for", "forwarded"] {
        if is_ip(header_text(headers, name)) {
            return header_text(headers, name).to_string();
        }
    }
    remote.map_or(String::new(), |addr| addr.ip().to_canonical().to_string())
}

pub async fn read_all(body: Body, limit: usize) -> Result<Bytes, Fail> {
    let mut stream = body.into_data_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if out.len() + chunk.len() > limit {
            return Err(Fail::Code(413));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out.into())
}

fn cors_allowed(path: &str, origin: &str) -> bool {
    if cfg().allow_cors {
        return true;
    }
    let allowed = settings::server();
    let allowed = allowed.arr("allowedOrigins");
    let for_apps = path.split_once("/api/items/").is_some_and(|(_, rest)| {
        let mut parts = rest.split('/');
        parts.next().is_some_and(|id| id.len() == 36) && matches!(parts.next(), Some("ebook" | "cover"))
    });
    (for_apps || !allowed.is_empty()) && (origin == "capacitor://localhost" || origin == "http://localhost" || allowed.iter().any(|o| o == origin))
}

/// What a person waits for. It is noted if it takes long.
const PAGES: [&str; 7] = ["GET /api/libraries", "GET /api/items", "GET /api/me", "GET /api/authors", "GET /api/series", "GET /api/collections", "GET /api/playlists"];

pub async fn handle(routes: Arc<Routes>, request: axum::http::Request<Body>, remote: Option<SocketAddr>) -> Response<Body> {
    let origin = header_text(request.headers(), "origin").to_string();
    let path = request.uri().path().to_string();
    let mut response = if cors_allowed(&path, &origin) && request.method() == Method::OPTIONS {
        code(200).unwrap_or_default()
    } else {
        let what = format!("{} {path}", request.method());
        // On its own, so that changes are finished if the browser does not wait for the answer
        let begun = std::time::Instant::now();
        let answer = crate::work::spawn(route(routes, request, remote)).await;
        let seconds = begun.elapsed().as_secs_f64();
        if seconds > 1.0 && PAGES.iter().any(|start| what.starts_with(start)) {
            info!("[Server] {what} took {seconds:.1} seconds");
        }
        match answer.unwrap_or_else(|_| fail(500, "Internal Server Error")) {
            Ok(response) => response,
            Err(Fail::Code(n)) => code(n).unwrap_or_default(),
            Err(Fail::Text(n, message)) => text(n, message).unwrap_or_default(),
            Err(Fail::Json(n, body)) => json_code(n, body).unwrap_or_default(),
            Err(Fail::Error(err)) => {
                error!("[Server] {what} failed: {err:#}");
                code(500).unwrap_or_default()
            }
        }
    };
    if !settings::server().b("allowIframe") {
        response = with(response, "content-security-policy", "frame-ancestors 'self'");
    }
    response = with(response, "referrer-policy", "no-referrer");
    if cors_allowed(&path, &origin) {
        response = with(response, "access-control-allow-origin", &origin);
        response = with(response, "access-control-allow-methods", "GET, POST, PATCH, PUT, DELETE, OPTIONS");
        response = with(response, "access-control-allow-headers", "*");
        response = with(response, "access-control-allow-credentials", "true");
    }
    response
}

async fn route(routes: Arc<Routes>, request: axum::http::Request<Body>, remote: Option<SocketAddr>) -> Res {
    let (parts, body) = request.into_parts();
    let base = &cfg().base;
    let full = parts.uri.path();
    let inner = full.strip_prefix(base.as_str()).filter(|rest| rest.is_empty() || rest.starts_with('/'));
    let path = inner.unwrap_or(full);
    let path = if path.is_empty() { "/" } else { path }.to_string();

    let secure = header_text(&parts.headers, "x-forwarded-proto").to_lowercase().split(',').any(|p| p.trim() == "https");
    let host = header_text(&parts.headers, "host");
    let origin = format!("{}://{host}", if secure { "https" } else { "http" });
    let prefix = format!("{origin}{}", if inner.is_some() { base } else { "" });

    let Some((route, params)) = routes.find(&parts.method, &path) else {
        return crate::pages::serve(&parts.method, &path, parts.uri.path_and_query().map_or("", |p| p.as_str()), &parts.headers);
    };
    let mut req = Req {
        params,
        query: parse_query(parts.uri.query().unwrap_or("")),
        cookies: parse_cookies(&parts.headers),
        ip: client_ip(&parts.headers, remote),
        prefix,
        origin,
        secure,
        body: Value::Object(Map::new()),
        stream: parking_lot::Mutex::new(None),
        user: None,
        method: parts.method,
        path,
        headers: parts.headers,
    };
    if !route.open {
        let Some(user) = auth::user_of_request(&req)? else {
            // A browser that is in the middle of an upload sees the answer only if everything was taken
            let _ = tokio::time::timeout(Duration::from_secs(300), body.into_data_stream().for_each(|_| std::future::ready(()))).await;
            return code(401);
        };
        req.user = Some(user);
    }
    let kind = req.header("content-type").split(';').next().unwrap_or("").trim().to_lowercase();
    if kind == "application/json" {
        let bytes = read_all(body, 10 * 1024 * 1024).await?;
        if !bytes.is_empty() {
            req.body = match serde_json::from_slice(&bytes) {
                Ok(value) => value,
                Err(_) => return code(400),
            };
        }
    } else if kind == "application/x-www-form-urlencoded" {
        let bytes = read_all(body, 5 * 1024 * 1024).await?;
        req.body = Value::Object(url::form_urlencoded::parse(&bytes).map(|(k, v)| (k.into_owned(), Value::from(v.into_owned()))).collect());
    } else {
        *req.stream.get_mut() = Some(body);
    }
    (route.handler)(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(range("bytes=0-99", 1000), Some(Ok((0, 99))));
        assert_eq!(range("bytes=900-", 1000), Some(Ok((900, 999))));
        assert_eq!(range("bytes=-100", 1000), Some(Ok((900, 999))));
        assert_eq!(range("bytes=1000-", 1000), Some(Err(())));
        assert_eq!(range("items=0-1", 1000), None);
    }

    #[test]
    fn routes_match_in_order() {
        let mut routes = Routes::default();
        routes.get("/api/items/batch/get", |_| async { ok() });
        routes.get("/api/items/:id/:what", |_| async { ok() });
        routes.get("/library/:library/series/:id?", |_| async { ok() });
        routes.get("/feed/:slug/item/:episode/*", |_| async { ok() });
        let find = |path: &str| routes.find(&Method::GET, path).map(|(_, p)| p);
        assert!(find("/api/items/batch/get").unwrap().is_empty());
        assert_eq!(find("/api/items/a%20b/cover/").unwrap()["id"], "a b");
        assert!(find("/library/x/series").is_some() && find("/library/x/series/y").is_some());
        assert_eq!(find("/feed/s/item/e/a/b.mp3").unwrap()["*"], "a/b.mp3");
        assert!(find("/api/items/x").is_none() && find("/library/x/series/y/z").is_none());
    }
}
