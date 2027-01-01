//! The own account (/me), and accounts for admins (/users).
use crate::db::{db, now, sql_date};
use crate::http::{code, fail, json, ok, Fail, Req, Res};
use crate::json::{is_string_list, obj, to_f64, Obj, J};
use crate::users::{self, User};
use crate::util::is_uuid;
use crate::{auth, emails, info, library, p, parse, playback, settings, socket, stats, warn};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

fn me(req: &Req) -> Result<Value> {
    users::by_id(req.user().id())?.context("The user is gone")?.browser_json(false, false)
}

fn is_guest(req: &Req) -> bool {
    req.user().kind() == "guest"
}

pub async fn current(req: Req) -> Res {
    json(me(&req)?)
}

/// What an app asks for when it starts
pub async fn authorize(req: Req) -> Res {
    json(auth::login_payload(req.user())?)
}

/// Page number and size of a list
fn page(req: &Req) -> (i64, i64) {
    (req.number("page").unwrap_or(0), req.number("itemsPerPage").filter(|n| *n > 0).unwrap_or(10))
}

// Sign-ins on other devices

pub async fn sessions(req: Req) -> Res {
    let (page, size) = page(&req);
    if is_guest(&req) {
        return json(json!({ "sessions": [], "total": 0, "numPages": 0, "page": page, "itemsPerPage": size }));
    }
    let token = req.cookies.get("refresh_token").map_or_else(|| req.header("x-refresh-token"), String::as_str);
    let time = sql_date(now());
    let total = db().count("SELECT COUNT(*) FROM sessions WHERE userId = ? AND expiresAt > ?", p![req.user().id(), &time])?;
    let rows = db().all("SELECT * FROM sessions WHERE userId = ? AND expiresAt > ? ORDER BY updatedAt DESC LIMIT ? OFFSET ?", p![req.user().id(), &time, size, size * page])?;
    let sessions: Vec<Value> = rows
        .iter()
        .map(|s| {
            let device = parse::user_agent(s.s("userAgent"));
            json!({
                "id": s["id"], "ipAddress": s.g("ipAddress"), "userAgent": s.g("userAgent"), "deviceInfo": if device.is_empty() { Value::Null } else { device.into() }, "createdAt": s["createdAt"],
                "updatedAt": s["updatedAt"], "current": !token.is_empty() && (s.s("refreshToken") == token || s.s("lastRefreshToken") == token)
            })
        })
        .collect();
    json(json!({ "total": total, "numPages": (total + size - 1) / size, "page": page, "itemsPerPage": size, "sessions": sessions }))
}

pub async fn delete_session(req: Req) -> Res {
    if is_guest(&req) {
        return code(403);
    }
    if !is_uuid(req.p("id")) {
        return code(400);
    }
    let removed = db().exec("DELETE FROM sessions WHERE id = ? AND userId = ?", p![req.p("id"), req.user().id()])?;
    code(if removed > 0 { 200 } else { 404 })
}

// History

fn listening_sessions(req: &Req, user_id: &str, media_id: Option<&str>, owner: Option<&User>) -> Res {
    let (page, size) = page(req);
    let (filter, params) = match media_id {
        Some(id) => ("WHERE s.userId = ? AND s.mediaItemId = ?", p![user_id, id]),
        None => ("WHERE s.userId = ?", p![user_id]),
    };
    let total = db().count(&format!("SELECT COUNT(*) FROM playbackSessions s {filter}"), params.clone())?;
    let mut sessions = playback::history(&format!("{filter} ORDER BY s.updatedAt DESC LIMIT {size} OFFSET {}", size * page), params)?;
    if let Some(owner) = owner {
        for session in &mut sessions {
            session.insert("user".into(), json!({ "id": owner.id(), "username": owner.name() }));
        }
    }
    json(json!({ "total": total, "numPages": (total + size - 1) / size, "page": page, "itemsPerPage": size, "sessions": sessions }))
}

pub async fn my_listening_sessions(req: Req) -> Res {
    listening_sessions(&req, req.user().id(), None, None)
}

pub async fn item_listening_sessions(req: Req) -> Res {
    let item = visible_item(&req, req.p("libraryItemId"))?;
    let episode = req.p("episodeId");
    if library::is_podcast(&item) && !item["media"].arr("podcastEpisodes").iter().any(|e| e.s("id") == episode) {
        return code(404);
    }
    let media_id = if library::is_podcast(&item) { episode } else { item.s("mediaId") };
    listening_sessions(&req, req.user().id(), Some(media_id), None)
}

pub async fn my_listening_stats(req: Req) -> Res {
    json(stats::listening(req.user().id())?)
}

pub async fn my_year(req: Req) -> Res {
    match stats::year_of(&req) {
        Some(year) => json(stats::user_year(req.user().id(), year)?),
        None => fail(400, "Invalid year"),
    }
}

// Progress

fn visible_item(req: &Req, id: &str) -> Result<Obj, Fail> {
    let item = library::load_item(id)?.ok_or(Fail::Code(404))?;
    if req.user().can_see_item(&item) { Ok(item) } else { Err(Fail::Code(403)) }
}

pub async fn all_progress(req: Req) -> Res {
    json(json!({ "mediaProgress": users::progress_list(req.user().id())?.iter().map(users::progress_json).collect::<Vec<_>>() }))
}

pub async fn get_progress(req: Req) -> Res {
    let episode = Some(req.p("episodeId")).filter(|e| !e.is_empty());
    match users::item_progress(req.user().id(), req.p("id"), episode)? {
        Some(progress) => json(users::progress_json(&progress)),
        None => code(404),
    }
}

pub async fn remove_progress(req: Req) -> Res {
    if db().exec("DELETE FROM mediaProgresses WHERE id = ? AND userId = ?", p![req.p("id"), req.user().id()])? == 0 {
        return code(404);
    }
    socket::emit_user_updated(req.user().id());
    ok()
}

pub async fn update_progress(req: Req) -> Res {
    let mut payload = req.fields();
    payload.insert("libraryItemId".into(), req.p("libraryItemId").into());
    payload.remove("episodeId");
    if !req.p("episodeId").is_empty() {
        payload.insert("episodeId".into(), req.p("episodeId").into());
    }
    if let Err(refused) = users::save_progress(req.user(), &payload)? {
        return fail(refused.0, refused.1);
    }
    socket::emit_user_updated(req.user().id());
    ok()
}

pub async fn batch_update_progress(req: Req) -> Res {
    let Some(list) = req.body.as_array().filter(|l| !l.is_empty()) else { return fail(400, "Missing request payload") };
    let mut changed = false;
    for payload in list.iter().filter_map(Value::as_object) {
        match users::save_progress(req.user(), payload)? {
            Ok(_) => changed = true,
            Err(refused) => warn!("[MeController] batchUpdateMediaProgress: {}", refused.1),
        }
    }
    if changed {
        socket::emit_user_updated(req.user().id());
    }
    ok()
}

pub async fn items_in_progress(req: Req) -> Res {
    let limit = req.number("limit").filter(|l| *l > 0).unwrap_or(25) as usize;
    let user = req.user();
    let rows = db().all("SELECT * FROM mediaProgresses WHERE userId = ? AND isFinished = 0 AND (currentTime > 0 OR ebookProgress > 0) ORDER BY updatedAt DESC", p![user.id()])?;
    let ids: Vec<String> = rows.iter().map(|r| r.g("extraData").str("libraryItemId")).filter(|id| !id.is_empty()).collect();
    let items: HashMap<String, Obj> = library::light_items_by_id(&ids)?.into_iter().map(|i| (i.str("id"), i)).collect();
    let mut out = vec![];
    for row in rows {
        let Some(item) = items.get(row["extraData"].s("libraryItemId")).filter(|i| user.can_see_item(i)) else { continue };
        let mut one = library::minified(item);
        one.insert("progressLastUpdate".into(), row["updatedAt"].clone());
        if row.s("mediaItemType") == "podcastEpisode" {
            let Some(episode) = db().get("podcastEpisodes", row.s("mediaItemId"))? else { continue };
            one.insert("recentEpisode".into(), library::episode_json(&episode.into(), item.s("id")));
        }
        out.push(one);
        if out.len() == limit {
            break;
        }
    }
    json(json!({ "libraryItems": out }))
}

pub async fn hide_item(req: Req) -> Res {
    let Some(progress) = db().get("mediaProgresses", req.p("id"))?.filter(|p| p.s("userId") == req.user().id()) else { return code(404) };
    if !progress.b("hideFromContinueListening") {
        db().update("mediaProgresses", req.p("id"), obj(json!({ "hideFromContinueListening": true })))?;
        socket::emit_user_updated(req.user().id());
    }
    json(me(&req)?)
}

fn hide_series(req: &Req, hide: bool) -> Res {
    let id = req.p("id").to_string();
    if !db().exists("series", &id)? {
        return code(404);
    }
    if req.user().hidden_series().contains(&id) != hide {
        users::change(req.user().id(), "extraData", |extra| {
            if !extra.is_object() {
                *extra = json!({});
            }
            let mut hidden = extra.strings("seriesHideFromContinueListening");
            hidden.retain(|s| *s != id);
            if hide {
                hidden.push(id.clone());
            }
            extra["seriesHideFromContinueListening"] = hidden.into();
        })?;
        socket::emit_user_updated(req.user().id());
    }
    json(me(req)?)
}

pub async fn hide_series_in_list(req: Req) -> Res {
    hide_series(&req, true)
}

pub async fn show_series_in_list(req: Req) -> Res {
    hide_series(&req, false)
}

// Bookmarks

pub async fn bookmarks(req: Req) -> Res {
    json(json!({ "bookmarks": req.user().bookmarks() }))
}

pub async fn item_bookmarks(req: Req) -> Res {
    let item = visible_item(&req, req.p("libraryItemId"))?;
    let bookmarks: Vec<Value> = req.user().bookmarks().into_iter().filter(|b| b["libraryItemId"] == item["id"]).collect();
    json(json!({ "bookmarks": bookmarks }))
}

fn same_place(bookmark: &Value, item_id: &str, time: f64) -> bool {
    bookmark.s("libraryItemId") == item_id && to_f64(bookmark.g("time")) == Some(time)
}

/// Sets the title of a bookmark, or adds it
fn write_bookmark(req: &Req, add: bool) -> Res {
    let item = visible_item(req, req.p("id"))?;
    let id = item.s("id");
    let Some(time) = to_f64(req.body.g("time")) else { return fail(400, "Invalid time") };
    let Some(title) = req.body.opt("title") else { return fail(400, "Invalid title") };
    if !add && !req.user().bookmarks().iter().any(|b| same_place(b, id, time)) {
        return code(404);
    }
    let mut written = Value::Null;
    users::change(req.user().id(), "bookmarks", |all| {
        if !all.is_array() {
            *all = json!([]);
        }
        let all = all.as_array_mut().expect("just made");
        if let Some(known) = all.iter_mut().find(|b| same_place(b, id, time)) {
            known["title"] = title.into();
            written = known.clone();
        } else {
            written = json!({ "libraryItemId": id, "time": req.body["time"], "title": title, "createdAt": now() });
            all.push(written.clone());
        }
    })?;
    socket::emit_user_updated(req.user().id());
    json(written)
}

pub async fn create_bookmark(req: Req) -> Res {
    write_bookmark(&req, true)
}

pub async fn update_bookmark(req: Req) -> Res {
    write_bookmark(&req, false)
}

pub async fn remove_bookmark(req: Req) -> Res {
    let item = visible_item(&req, req.p("id"))?;
    let Ok(time) = req.p("time").parse::<f64>() else { return fail(400, "Invalid time") };
    if !req.user().bookmarks().iter().any(|b| same_place(b, item.s("id"), time)) {
        return code(404);
    }
    users::change(req.user().id(), "bookmarks", |all| {
        if let Some(all) = all.as_array_mut() {
            all.retain(|b| !same_place(b, item.s("id"), time));
        }
    })?;
    socket::emit_user_updated(req.user().id());
    ok()
}

// Settings of the account

pub async fn change_password(req: Req) -> Res {
    if let Some(refused) = auth::PASSWORD_LIMIT.check(req.user().id()) {
        return refused;
    }
    if is_guest(&req) {
        return code(403);
    }
    let valid = |v: &Value| v.is_string() || v.is_null();
    if !req.body.as_object().is_some_and(|b| b.get("password").is_some_and(valid) && b.get("newPassword").is_some_and(valid)) {
        auth::PASSWORD_LIMIT.failed(req.user().id());
        return fail(400, "Missing or invalid password or new password");
    }
    if let Some(problem) = auth::change_password(req.user(), req.body.s("password"), req.body.s("newPassword"))? {
        auth::PASSWORD_LIMIT.failed(req.user().id());
        return fail(400, problem);
    }
    let tokens = auth::end_sessions(req.user(), &req)?;
    info!("[MeController] Invalidated other JWT sessions for user {} after password change", req.user().name());
    Ok(match tokens {
        Some(tokens) if !req.header("x-refresh-token").is_empty() => {
            auth::with_refresh_cookie(&req, json(json!({ "success": true, "user": { "accessToken": tokens.access, "refreshToken": tokens.refresh } }))?, &tokens)
        }
        Some(tokens) => auth::with_refresh_cookie(&req, ok()?, &tokens),
        None => ok()?,
    })
}

pub async fn update_ereader_devices(req: Req) -> Res {
    let user = req.user();
    if !user.row.g("permissions").b("createEreader") {
        return code(403);
    }
    let Some(own) = req.body["ereaderDevices"].as_array() else { return fail(400, "Invalid payload. ereaderDevices array required") };
    for device in own {
        if !device.b("name") || !device.b("email") {
            return fail(400, "Invalid payload. ereaderDevices array items must have name and email");
        }
        if device.s("availabilityOption") != "specificUsers" || device.strings("users") != [user.id()] {
            return fail(400, "Invalid payload. ereaderDevices array items must have availabilityOption \"specificUsers\" and only the current user");
        }
    }
    let mut all: Vec<Value> = settings::email().arr("ereaderDevices").iter().filter(|d| !settings::can_use_device(d, user) || d.arr("users").len() != 1).cloned().collect();
    all.extend(own.iter().cloned());
    let mut names: Vec<&str> = all.iter().map(|d| d.s("name")).collect();
    names.sort();
    if names.windows(2).any(|w| w[0] == w[1]) {
        return fail(400, "Invalid payload. Duplicate \"name\" field found.");
    }
    if emails::update_settings(&obj(json!({ "ereaderDevices": all })))? {
        socket::emit_user(user.id(), "ereader-devices-updated", json!({ "ereaderDevices": settings::ereader_devices(user) }));
    }
    json(json!({ "ereaderDevices": settings::ereader_devices(user) }))
}

// Accounts, for admins

fn user_of(req: &Req) -> Result<Arc<User>, Fail> {
    let may = req.user().is_admin() || (req.user().id() == req.p("id") && req.method == "GET");
    if !may {
        return Err(Fail::Code(403));
    }
    users::by_id(req.p("id"))?.ok_or(Fail::Code(404))
}

pub async fn list(req: Req) -> Res {
    req.need_admin()?;
    let with_session = req.q("include").split(',').any(|i| i.trim() == "latestSession");
    let mut out = vec![];
    for user in users::all()? {
        let mut one = user.browser_json(!req.user().is_root(), true)?;
        if with_session {
            one["latestSession"] = playback::history("WHERE s.userId = ? ORDER BY s.updatedAt DESC LIMIT 1", p![user.id()])?.pop().into();
        }
        out.push(one);
    }
    json(json!({ "users": out }))
}

pub async fn one(req: Req) -> Res {
    req.need_admin()?;
    let user = user_of(&req)?;
    let mut out = user.browser_json(!req.user().is_root(), true)?;
    let rows = db().all(
        "SELECT mp.*, b.title AS bookTitle, b.coverPath AS bookCover, b.updatedAt AS bookUpdated, pe.title AS episodeTitle, p.title AS podcastTitle, p.coverPath AS podcastCover, p.updatedAt AS podcastUpdated \
         FROM mediaProgresses mp LEFT JOIN books b ON b.id = mp.mediaItemId LEFT JOIN podcastEpisodes pe ON pe.id = mp.mediaItemId LEFT JOIN podcasts p ON p.id = pe.podcastId WHERE mp.userId = ?",
        p![user.id()],
    )?;
    let progress: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut one = users::progress_json(r);
            let episode = r.s("mediaItemType") == "podcastEpisode";
            one["displayTitle"] = r.g(if episode { "episodeTitle" } else { "bookTitle" }).clone();
            one["coverPath"] = r.g(if episode { "podcastCover" } else { "bookCover" }).clone();
            one["mediaUpdatedAt"] = crate::db::iso(r.g(if episode { "podcastUpdated" } else { "bookUpdated" }));
            if episode {
                one["displaySubtitle"] = r.g("podcastTitle").clone();
            }
            one
        })
        .collect();
    out["mediaProgress"] = progress.into();
    out["bookmarks"] = user.bookmarks().into();
    json(out)
}

const KINDS: &[&str] = &["admin", "user", "guest"];

fn name_is_taken(name: &str) -> Result<bool> {
    Ok(db().count("SELECT COUNT(*) FROM users WHERE username = ?", p![name])? > 0)
}

/// Permissions after applying what a request asks for
fn merge_permissions(mut current: Obj, body: &Value, kind: &str) -> Obj {
    let defaults = obj(users::default_permissions(kind));
    for (key, value) in body.g("permissions").as_object().into_iter().flatten() {
        if value.is_boolean() && (current.contains_key(key) || defaults.contains_key(key)) {
            current.insert(key.clone(), value.clone());
        } else if !value.is_array() {
            warn!("[UserController] Invalid permission {key}");
        }
    }
    for key in ["librariesAccessible", "itemTagsSelected"] {
        for value in [body.g(key), body.g("permissions").g(key)] {
            if is_string_list(value) {
                current.insert(key.into(), value.clone());
                break;
            }
        }
    }
    current
}

pub async fn create(req: Req) -> Res {
    req.need_admin()?;
    let body = &req.body;
    let (Some(name), Some(password)) = (body.opt("username"), body.opt("password")) else { return fail(400, "Username and password are required") };
    let kind = body.opt("type").unwrap_or("user");
    if !KINDS.contains(&kind) {
        return fail(400, "Invalid account type");
    }
    if name_is_taken(name)? {
        return fail(400, "Username already taken");
    }
    let permissions = merge_permissions(obj(users::default_permissions(kind)), body, kind);
    let email = body["email"].as_str().map_or(Value::Null, Value::from);
    let user = users::create(kind, name, email, auth::hash_password(password)?.into(), permissions.into(), json!({ "seriesHideFromContinueListening": [] }))?;
    let user = users::update(user.id(), obj(json!({ "isActive": body.b("isActive") })))?;
    let out = user.browser_json(false, false)?;
    socket::emit_admins("user_added", out.clone());
    json(json!({ "user": out }))
}

pub async fn update(req: Req) -> Res {
    let user = user_of(&req)?;
    if user.is_root() && !req.user().is_root() {
        return code(403);
    }
    let body = &req.body;
    for key in ["id", "pash", "token", "extraData", "bookmarks"] {
        if body.get(key).is_some() {
            return fail(400, format!("Key \"{key}\" cannot be updated"));
        }
    }
    for (key, message) in [("email", "Invalid email"), ("username", "Invalid username")] {
        if body.b(key) && !body[key].is_string() {
            return fail(400, message);
        }
    }
    let kind = if user.is_root() { None } else { body.opt("type") };
    if kind.is_some_and(|k| !KINDS.contains(&k)) {
        return fail(400, "Invalid account type");
    }
    if body.b("permissions") && !body["permissions"].is_object() {
        return fail(400, "Invalid permissions");
    }
    let mut changes = Obj::new();
    let mut end_sessions = false;
    if let Some(name) = body.opt("username").filter(|n| *n != user.name()) {
        if name_is_taken(name)? {
            return fail(400, "Username already taken");
        }
        changes.insert("username".into(), name.into());
        changes.insert("token".into(), auth::permanent_token(user.id(), name)?.into());
        end_sessions = true;
    }
    if let Some(password) = body.opt("password") {
        changes.insert("pash".into(), auth::hash_password(password)?.into());
        end_sessions = true;
    }
    let current = obj(user.row.g("permissions").clone());
    changes.insert("permissions".into(), merge_permissions(current, body, kind.unwrap_or(user.kind())).into());
    if let Some(email) = body.opt("email") {
        changes.insert("email".into(), email.into());
    }
    if let Some(kind) = kind {
        changes.insert("type".into(), kind.into());
    }
    if body.get("isActive").is_some() {
        changes.insert("isActive".into(), body.b("isActive").into());
    }
    if body["lastSeen"].is_number() {
        changes.insert("lastSeen".into(), body["lastSeen"].clone());
    }
    changes.retain(|key, value| user.row.g(key) != value);
    let mut tokens = None;
    let mut user = user;
    if !changes.is_empty() {
        user = users::update(user.id(), changes)?;
        if end_sessions {
            tokens = auth::end_sessions(&user, &req)?;
            info!("[UserController] Invalidated JWT sessions for user {}", user.name());
        }
        socket::emit_user(req.user().id(), "user_updated", user.browser_json(false, false)?);
    }
    let response = json(json!({ "success": true, "user": user.browser_json(false, false)? }))?;
    Ok(match tokens {
        Some(tokens) => auth::with_refresh_cookie(&req, response, &tokens),
        None => response,
    })
}

pub async fn delete(req: Req) -> Res {
    let user = user_of(&req)?;
    if req.user().id() == user.id() {
        return code(400);
    }
    if user.is_root() {
        return code(403);
    }
    db().exec("DELETE FROM playlists WHERE userId = ?", p![user.id()])?;
    db().exec("UPDATE playbackSessions SET userId = NULL WHERE userId = ?", p![user.id()])?;
    let out = user.browser_json(false, false)?;
    users::remove(user.id())?;
    socket::emit_admins("user_removed", out);
    json(json!({ "success": true }))
}

pub async fn unlink_openid(req: Req) -> Res {
    let user = user_of(&req)?;
    if user.is_root() && !req.user().is_root() {
        return code(403);
    }
    if user.openid_sub().is_some() {
        let user = users::change(user.id(), "extraData", |extra| extra["authOpenIDSub"] = Value::Null)?;
        socket::emit_user(req.user().id(), "user_updated", user.browser_json(false, false)?);
    }
    ok()
}

pub async fn user_listening_sessions(req: Req) -> Res {
    let user = user_of(&req)?;
    listening_sessions(&req, user.id(), None, Some(&user))
}

pub async fn user_listening_stats(req: Req) -> Res {
    json(stats::listening(user_of(&req)?.id())?)
}

pub async fn online(req: Req) -> Res {
    req.need_admin()?;
    json(json!({ "usersOnline": socket::users_online(), "openSessions": playback::open_list() }))
}
