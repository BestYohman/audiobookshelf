//! Live updates for open web pages and phone apps, over Socket.IO.
use crate::db::now;
use crate::json::{to_f64, Obj, J};
use crate::users::{self, User};
use crate::{auth, cfg::cfg, debug, error, info, library, log, scan, warn};
use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, Response, StatusCode};
use parking_lot::RwLock;
use serde_json::{json, Value};
use socketioxide::extract::{Data, SocketRef, TryData};
use socketioxide::layer::SocketIoLayer;
use socketioxide::SocketIo;
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock};
use tower::ServiceExt;

struct Client {
    socket: SocketRef,
    user_id: Option<String>,
    connected_at: i64,
    log_level: Option<i64>,
}

static CLIENTS: LazyLock<RwLock<HashMap<String, Client>>> = LazyLock::new(Default::default);
/// The lowest level that an open log page wants. 99: no log page is open.
static LOG_PAGES: AtomicI64 = AtomicI64::new(99);

fn user_of(id: &str) -> Option<Arc<User>> {
    users::by_id(id).ok().flatten()
}

fn clients(filter: impl Fn(&User) -> bool) -> Vec<(SocketRef, Arc<User>)> {
    let all: Vec<(SocketRef, String)> = CLIENTS.read().values().filter_map(|c| Some((c.socket.clone(), c.user_id.clone()?))).collect();
    all.into_iter().filter_map(|(socket, id)| Some((socket, user_of(&id)?))).filter(|(_, user)| filter(user)).collect()
}

fn send(socket: &SocketRef, event: &str, data: &Value) {
    let _ = socket.emit(event, data);
}

/// If a page or an app is open at all
pub fn anybody() -> bool {
    !CLIENTS.read().is_empty()
}

/// To everyone who is signed in
pub fn emit(event: &str, data: Value) {
    emit_if(event, data, |_| true);
}

pub fn emit_if(event: &str, data: Value, filter: impl Fn(&User) -> bool) {
    for (socket, _) in clients(filter) {
        send(&socket, event, &data);
    }
}

pub fn emit_library(event: &str, data: Value, library_id: &str) {
    emit_if(event, data, |user| user.can_see_library(library_id));
}

pub fn emit_user(user_id: &str, event: &str, data: Value) {
    emit_if(event, data, |user| user.id() == user_id);
}

pub fn emit_admins(event: &str, data: Value) {
    emit_if(event, data, User::is_admin);
}

/// A book or podcast, to everyone who may see it
pub fn emit_item(event: &str, item: &Obj) {
    let receivers = clients(|user| user.can_see_item(item));
    if receivers.is_empty() {
        return;
    }
    let data = library::expanded_json(item);
    for (socket, _) in receivers {
        send(&socket, event, &data);
    }
}

pub fn emit_items(event: &str, items: &[Obj]) {
    for (socket, user) in clients(|_| true) {
        let visible: Vec<Value> = items.iter().filter(|i| user.can_see_item(i)).map(library::expanded_json).collect();
        if !visible.is_empty() {
            send(&socket, event, &Value::Array(visible));
        }
    }
}

/// The same item was changed: reads it again and sends it
pub fn emit_item_id(event: &str, item_id: &str) {
    if !anybody() {
        return;
    }
    if let Ok(Some(item)) = library::load_item(item_id) {
        emit_item(event, &item);
    }
}

/// The user itself, after progress or bookmarks have changed
pub fn emit_user_updated(user_id: &str) {
    if let Some(user) = user_of(user_id) {
        if let Ok(data) = user.browser_json(false, false) {
            emit_user(user_id, "user_updated", data);
        }
    }
}

pub fn users_online() -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for (_, user) in clients(|_| true) {
        match out.iter_mut().find(|u| u["id"] == user.id()) {
            Some(seen) => seen["connections"] = (seen.i("connections") + 1).into(),
            None => {
                let mut one = user.public_json();
                one["connections"] = 1.into();
                out.push(one);
            }
        }
    }
    out
}

/// Lines for the log page. Must not write to the log itself.
pub fn log_line(level: i64, line: Value) {
    if level < LOG_PAGES.load(Ordering::Relaxed) {
        return;
    }
    // Sending can not wait for a lock that the caller may have
    let Some(clients) = CLIENTS.try_read() else { return };
    for client in clients.values() {
        if client.log_level.is_some_and(|wanted| level >= wanted) {
            send(&client.socket, "log", &line);
        }
    }
}

fn set_log_level(socket: &SocketRef, level: Option<i64>) {
    let mut clients = CLIENTS.write();
    if let Some(client) = clients.get_mut(socket.id.as_str()) {
        client.log_level = level;
    }
    LOG_PAGES.store(clients.values().filter_map(|c| c.log_level).min().unwrap_or(99), Ordering::Relaxed);
}

fn user_of_socket(socket: &SocketRef) -> Option<Arc<User>> {
    let id = CLIENTS.read().get(socket.id.as_str()).and_then(|c| c.user_id.clone())?;
    user_of(&id)
}

fn is_admin(socket: &SocketRef, event: &str) -> bool {
    if user_of_socket(socket).is_some_and(|u| u.is_admin()) {
        return true;
    }
    warn!("[SocketAuthority] Unauthorized {event} socket event from socket {}", socket.id);
    false
}

fn authenticate(socket: &SocketRef, token: &Value) {
    let refuse = |message: &str| {
        error!("Cannot validate socket - {message}");
        send(socket, "auth_failed", &json!({ "message": message }));
    };
    let user = match auth::check_token(token.as_str().unwrap_or("")) {
        Ok(Ok(user)) => user,
        Ok(Err(reason)) => return refuse(reason),
        Err(error) => return refuse(&error.to_string()),
    };
    if !user.is_active() {
        return refuse("Invalid user");
    }
    match CLIENTS.write().get_mut(socket.id.as_str()) {
        Some(client) => client.user_id = Some(user.id().to_string()),
        None => return,
    }
    let user = match users::update(user.id(), crate::json::obj(json!({ "lastSeen": now() }))) {
        Ok(user) => user,
        Err(error) => return error!("[SocketAuthority] Failed to save the last visit: {error:#}"),
    };
    debug!("[SocketAuthority] Authenticated socket of user \"{}\"", user.name());
    emit_admins("user_online", user.public_json());
    let mut first = json!({ "userId": user.id(), "username": user.name() });
    if user.is_admin() {
        first["usersOnline"] = users_online().into();
    }
    send(socket, "init", &first);
}

fn disconnected(socket: &SocketRef) {
    set_log_level(socket, None);
    let client = CLIENTS.write().remove(socket.id.as_str());
    let Some(client) = client else { return };
    match client.user_id.as_deref().and_then(user_of) {
        Some(user) => {
            emit_admins("user_offline", user.public_json());
            info!("[SocketAuthority] Socket {} disconnected from client \"{}\" after {}ms", socket.id, user.name(), now() - client.connected_at);
        }
        None => info!("[SocketAuthority] Unauth socket {} disconnected", socket.id),
    }
}

async fn connected(socket: SocketRef) {
    info!("[SocketAuthority] Socket Connected {}", socket.id);
    CLIENTS.write().insert(socket.id.to_string(), Client { socket: socket.clone(), user_id: None, connected_at: now(), log_level: None });

    socket.on("auth", |socket: SocketRef, TryData(token): TryData<Value>| async move { authenticate(&socket, &token.unwrap_or_default()) });
    socket.on("cancel_scan", |socket: SocketRef, TryData(id): TryData<Value>| async move {
        if is_admin(&socket, "cancel_scan") {
            scan::cancel(id.unwrap_or_default().as_str().unwrap_or(""));
        }
    });
    socket.on("search_covers", |socket: SocketRef, TryData(payload): TryData<Value>| async move {
        let payload = payload.unwrap_or_default();
        if user_of_socket(&socket).is_none() {
            return send(&socket, "cover_search_error", &json!({ "requestId": payload["requestId"], "error": "Unauthorized" }));
        }
        if !payload.b("requestId") || !payload.b("title") {
            return send(&socket, "cover_search_error", &json!({ "requestId": payload["requestId"], "error": "Invalid request parameters" }));
        }
        crate::find::search_covers_live(payload, move |event, data| send(&socket, event, &data)).await;
    });
    socket.on("cancel_cover_search", |socket: SocketRef, TryData(id): TryData<Value>| async move {
        let id = id.unwrap_or_default();
        if user_of_socket(&socket).is_some() && crate::find::cancel_cover_search(id.as_str().unwrap_or("")) {
            send(&socket, "cover_search_cancelled", &json!({ "requestId": id }));
        }
    });
    socket.on("set_log_listener", |socket: SocketRef, TryData(level): TryData<Value>| async move {
        let level = level.ok().as_ref().and_then(to_f64).unwrap_or(-1.0) as i64;
        if is_admin(&socket, "set_log_listener") && (0..=log::NOTE).contains(&level) {
            set_log_level(&socket, Some(level));
        }
    });
    socket.on("remove_log_listener", |socket: SocketRef| async move { set_log_level(&socket, None) });
    socket.on("message_all_users", |socket: SocketRef, Data(payload): Data<Value>| async move {
        if is_admin(&socket, "message_all_users") {
            emit("admin_message", payload.g("message").clone());
        }
    });
    socket.on("ping", |socket: SocketRef| async move { send(&socket, "pong", &Value::Null) });
    socket.on_disconnect(|socket: SocketRef| async move { disconnected(&socket) });
}

/// Apps connect to /socket.io, the web page to <base>/socket.io
pub fn layers() -> (SocketIoLayer, SocketIoLayer) {
    let build = |path: String| {
        let (layer, io) = SocketIo::builder().req_path(path).build_layer();
        io.ns("/", connected);
        layer
    };
    (build("/socket.io".into()), build(format!("{}/socket.io", if cfg().base.is_empty() { "/-" } else { &cfg().base })))
}

/// Web pages of other addresses may connect as well, as they still have to log in
pub async fn with_cors<S, B>(app: S, request: Request<Body>) -> Result<Response<Body>, S::Error>
where
    S: tower::Service<Request<Body>, Response = Response<B>>,
    B: hyper::body::Body<Data = bytes::Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let is_socket = request.uri().path().contains("/socket.io");
    let any = HeaderValue::from_static("*");
    if is_socket && request.method() == Method::OPTIONS {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NO_CONTENT;
        let headers = response.headers_mut();
        headers.insert("access-control-allow-origin", any);
        headers.insert("access-control-allow-methods", HeaderValue::from_static("GET,POST"));
        headers.insert("vary", HeaderValue::from_static("Access-Control-Request-Headers"));
        if let Some(wanted) = request.headers().get("access-control-request-headers") {
            headers.insert("access-control-allow-headers", wanted.clone());
        }
        return Ok(response);
    }
    let mut response = app.oneshot(request).await?.map(Body::new);
    if is_socket {
        response.headers_mut().insert("access-control-allow-origin", any);
    }
    Ok(response)
}

/// Tells every page that the server stops
pub fn close() {
    let clients: Vec<SocketRef> = CLIENTS.read().values().map(|c| c.socket.clone()).collect();
    for socket in clients {
        let _ = socket.disconnect();
    }
}
