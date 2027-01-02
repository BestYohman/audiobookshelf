//! Who is listening to what, and the history of it.
use crate::cfg::VERSION;
use crate::db::{db, list, marks, now};
use crate::http::{code, fail, json, ok, redirect, send_file, text, Fail, Req, Res};
use crate::json::{num, obj, to_f64, truthy, Obj, J};
use crate::stream::Stream;
use crate::users::{self, User};
use crate::util::{audio_mime_type, extname, is_uuid};
use crate::{debug, error, html, info, library, p, parse, share, socket};
use anyhow::{Context, Result};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

const DIRECT: i64 = 0;
const TRANSCODE: i64 = 2;

/// Somebody is listening now
#[derive(Clone)]
struct Open {
    /// The form in which a session is sent
    data: Obj,
    tracks: Vec<Value>,
    stream: Option<Arc<Stream>>,
}

static OPEN: LazyLock<Mutex<Vec<Open>>> = LazyLock::new(Default::default);
/// Old phone apps send ids that are no UUID
static OLD_IDS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);

fn find(id: &str) -> Option<Open> {
    OPEN.lock().iter().find(|s| s.data.s("id") == id).cloned()
}

fn change(id: &str, f: impl FnOnce(&mut Open)) -> Option<Obj> {
    let mut open = OPEN.lock();
    let session = open.iter_mut().find(|s| s.data.s("id") == id)?;
    f(session);
    Some(session.data.clone())
}

pub fn stream_of(id: &str) -> Option<Arc<Stream>> {
    find(id)?.stream
}

/// What a user is listening to
pub fn session_of_user(user_id: &str) -> Value {
    OPEN.lock().iter().find(|s| s.data.s("userId") == user_id).map_or(Value::Null, |s| client_json(s, None))
}

pub fn open_list() -> Vec<Obj> {
    OPEN.lock().iter().map(|s| s.data.clone()).collect()
}

/// Listened to in the last five minutes. An open page alone does not count.
pub fn is_playing_now(item_id: &str) -> bool {
    OPEN.lock().iter().any(|s| s.data.s("libraryItemId") == item_id && s.data.i("updatedAt") > now() - 5 * 60 * 1000)
}

/// The same book has another item now
pub fn item_replaced(old_item: &str, new_item: &str) {
    for session in OPEN.lock().iter_mut().filter(|s| s.data.s("libraryItemId") == old_item) {
        session.data["libraryItemId"] = new_item.into();
    }
}

fn client_json(session: &Open, item: Option<&Obj>) -> Value {
    let mut out = session.data.clone();
    out.insert("audioTracks".into(), session.tracks.clone().into());
    out.insert("libraryItem".into(), item.map(library::expanded_json).into());
    Value::Object(out)
}

// Devices

/// Name of a device for messages
pub fn device_description(device: &Value) -> String {
    if !device.is_object() {
        return "No Device Info".into();
    }
    let version = device.s("clientVersion");
    match (device.opt("model"), device.opt("sdkVersion")) {
        (Some(model), Some(sdk)) => format!("{model} SDK {sdk} / v{version}"),
        (Some(model), None) => format!("{model} / v{version}"),
        _ => format!("{} {} / {}", device.opt("osName").unwrap_or("null"), device.opt("osVersion").unwrap_or("null"), device.opt("browserName").unwrap_or("null")),
    }
}

fn device_json(row: &Obj) -> Value {
    let extra = row.g("extraData");
    let android = row.s("clientName") == "Abs Android";
    let version = row.g("deviceVersion");
    let mut out = obj(json!({
        "id": row["id"], "userId": row.g("userId"), "deviceId": row.g("deviceId"), "ipAddress": row.g("ipAddress"), "browserName": extra.g("browserName"),
        "browserVersion": if android { &Value::Null } else { version }, "osName": extra.g("osName"), "osVersion": extra.g("osVersion"), "clientVersion": row.g("clientVersion"),
        "manufacturer": extra.g("manufacturer"), "model": extra.g("model"), "sdkVersion": if android { version } else { &Value::Null }, "clientName": row.g("clientName"), "deviceName": row.g("deviceName")
    }));
    out.retain(|_, v| !v.is_null());
    Value::Object(out)
}

/// The device of a request. `info` is what the app says about itself.
pub fn device_of(req: &Req, info: &Value) -> Result<Value> {
    let agent = parse::user_agent(req.header("user-agent"));
    let clean = |key: &str| Some(html::strip_tags(&info.g(key).as_i64().map_or_else(|| info.str(key), |n| n.to_string()))).filter(|t| !t.is_empty());
    let (model, maker, sdk) = (clean("model"), clean("manufacturer"), clean("sdkVersion"));
    let on_phone = format!("{} {}", maker.as_deref().unwrap_or("Unknown"), model.as_deref().unwrap_or(""));
    let (kind, name) = if sdk.is_some() {
        ("Abs Android", Some(on_phone))
    } else if model.is_some() {
        ("Abs iOS", Some(on_phone))
    } else if let (Some(os), Some(browser)) = (agent.opt("osName"), agent.opt("browserName")) {
        ("Abs Web", Some(format!("{os} {} {browser}", agent.opt("osVersion").unwrap_or("N/A"))))
    } else {
        ("Unknown", None)
    };
    let id = uuid::Uuid::new_v4().to_string();
    let wanted_id = info.opt("deviceId");
    let mut extra = Obj::new();
    for (key, value) in [("manufacturer", maker.as_deref()), ("model", model.as_deref()), ("osName", agent.opt("osName")), ("osVersion", agent.opt("osVersion")), ("browserName", agent.opt("browserName"))] {
        if let Some(value) = value {
            extra.insert(key.into(), value.into());
        }
    }
    let row = obj(json!({
        "deviceId": wanted_id.unwrap_or(&id), "userId": req.maybe_user().map(|u| u.id()), "clientName": clean("clientName").unwrap_or_else(|| kind.into()),
        "clientVersion": clean("clientVersion").unwrap_or_else(|| VERSION.into()), "ipAddress": req.ip, "deviceName": name, "deviceVersion": sdk.as_deref().or(agent.opt("browserVersion")), "extraData": extra
    }));
    if let Some(known) = wanted_id.map(|id| db().one("SELECT * FROM devices WHERE deviceId = ?", p![id])).transpose()?.flatten() {
        let changes: Obj = row.into_iter().filter(|(k, v)| known.g(k) != v && k != "deviceId").collect();
        if changes.is_empty() {
            return Ok(device_json(&known));
        }
        db().update("devices", known.s("id"), changes)?;
        return Ok(device_json(&db().get("devices", known.s("id"))?.context("The device is gone")?));
    }
    let mut row = row;
    row.insert("id".into(), id.into());
    Ok(device_json(&db().insert("devices", row)?))
}

// Saving

fn day_of(ms: i64) -> (String, String) {
    let date = chrono::DateTime::from_timestamp_millis(ms).unwrap_or_default().with_timezone(&chrono::Local);
    (date.format("%Y-%m-%d").to_string(), date.format("%A").to_string())
}

/// Writes a session to the history. Without any listening there is nothing to keep.
fn save(session: &Obj) -> Result<()> {
    if session.f("timeListening") == 0.0 {
        return Ok(());
    }
    let id = session.s("id");
    let episode = session.b("episodeId");
    let row = obj(json!({
        "mediaItemId": if episode { session.g("episodeId") } else { session.g("bookId") }, "mediaItemType": if episode { "podcastEpisode" } else { "book" }, "libraryId": session.g("libraryId"),
        "displayTitle": session.g("displayTitle"), "displayAuthor": session.g("displayAuthor"), "duration": session.g("duration"), "playMethod": session.g("playMethod"),
        "mediaPlayer": session.g("mediaPlayer"), "startTime": session.g("startTime"), "currentTime": session.g("currentTime"), "serverVersion": session.g("serverVersion"),
        "createdAt": session.g("startedAt"), "updatedAt": session.g("updatedAt"), "userId": session.g("userId"), "deviceId": session.g("deviceInfo").g("id"), "timeListening": session.g("timeListening"),
        "coverPath": session.g("coverPath"), "mediaMetadata": session.g("mediaMetadata"), "date": session.g("date"), "dayOfWeek": session.g("dayOfWeek"),
        "extraData": { "libraryItemId": session.g("libraryItemId") }
    }));
    if db().update_silent("playbackSessions", id, row.clone())? == 0 {
        let mut row = row;
        row.insert("id".into(), id.into());
        db().insert("playbackSessions", row)?;
    }
    Ok(())
}

/// A saved session in the form in which it is sent
fn saved_json(row: &Obj, device: Option<&Obj>) -> Obj {
    let episode = row.s("mediaItemType") == "podcastEpisode";
    let media = row.g("mediaItemId");
    obj(json!({
        "id": row["id"], "userId": row.g("userId"), "libraryId": row.g("libraryId"), "libraryItemId": row.g("extraData").g("libraryItemId"), "bookId": if episode { &Value::Null } else { media },
        "episodeId": if episode { media } else { &Value::Null }, "mediaType": if episode { "podcast" } else { "book" }, "mediaMetadata": row.g("mediaMetadata"), "chapters": [],
        "displayTitle": row.s("displayTitle"), "displayAuthor": row.s("displayAuthor"), "coverPath": row.g("coverPath"), "duration": row.g("duration"), "playMethod": row.g("playMethod"),
        "mediaPlayer": row.g("mediaPlayer"), "deviceInfo": device.map_or(json!({}), device_json), "serverVersion": row.g("serverVersion"), "date": row.g("date"), "dayOfWeek": row.g("dayOfWeek"),
        "timeListening": row.g("timeListening"), "startTime": num(row.f("startTime")), "currentTime": num(row.f("currentTime")), "startedAt": row.g("createdAt"), "updatedAt": row.g("updatedAt")
    }))
}

/// Sessions of the history. `filter` is a condition for `playbackSessions s`.
pub fn history(filter: &str, params: Vec<rusqlite::types::Value>) -> Result<Vec<Obj>> {
    let rows = db().all(&format!("SELECT s.* FROM playbackSessions s {filter}"), params)?;
    let mut devices: HashMap<String, Option<Obj>> = HashMap::new();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let id = row.str("deviceId");
        if !id.is_empty() && !devices.contains_key(&id) {
            devices.insert(id.clone(), db().get("devices", &id)?);
        }
        out.push(saved_json(&row, devices.get(&id).and_then(Option::as_ref)));
    }
    Ok(out)
}

pub fn history_one(id: &str) -> Result<Option<Obj>> {
    Ok(history("WHERE s.id = ?", p![id])?.pop())
}

// Starting

fn media_metadata(item: &Obj) -> Value {
    library::full_json(item)["media"]["metadata"].take()
}

/// A new session for an item, without tracks
pub fn new_session(item: &Obj, user_id: Option<&str>, player: &str, device: Value, start: f64, episode_id: Option<&str>) -> Obj {
    let media = &item["media"];
    let episode = episode_id.and_then(|id| media.arr("podcastEpisodes").iter().find(|e| e.s("id") == id));
    let (date, day) = day_of(now());
    let duration = episode.map_or_else(|| media.f("duration"), |e| e.g("audioFile").f("duration"));
    obj(json!({
        "id": uuid::Uuid::new_v4().to_string(), "userId": user_id, "libraryId": item["libraryId"], "libraryItemId": item["id"], "bookId": if episode.is_some() { &Value::Null } else { &media["id"] },
        "episodeId": episode_id, "mediaType": item["mediaType"], "mediaMetadata": media_metadata(item),
        "chapters": episode.map_or_else(|| media.arr("chapters"), |e| e.arr("chapters")), "displayTitle": episode.map_or_else(|| media.g("title"), |e| e.g("title")),
        "displayAuthor": if library::is_podcast(item) { media.str("author") } else { library::author_names(media) }, "coverPath": media.g("coverPath"), "duration": num(duration), "playMethod": DIRECT,
        "mediaPlayer": player, "deviceInfo": device, "serverVersion": VERSION, "date": date, "dayOfWeek": day, "timeListening": 0, "startTime": num(start), "currentTime": num(start),
        "startedAt": now(), "updatedAt": now()
    }))
}

fn can_play(tracks: &[Value], supported: &Value) -> bool {
    supported.as_array().is_some_and(|types| tracks.iter().all(|t| types.contains(t.g("mimeType"))))
}

pub async fn start(req: &Req, item: &Obj, episode_id: Option<&str>) -> Res {
    let user = req.user();
    let options = &req.body;
    let device = device_of(req, options.g("deviceInfo"))?;
    let same_device: Vec<String> = OPEN.lock().iter().filter(|s| s.data.s("userId") == user.id() && s.data["deviceInfo"]["id"] == device["id"]).map(|s| s.data.str("id")).collect();
    for id in same_device {
        info!("[PlaybackSessionManager] startSession: Closing open session for user \"{}\" (Device: {})", user.name(), device_description(&device));
        close_session(user, &id, None).await?;
    }
    let media = &item["media"];
    let progress = users::progress_of(user.id(), episode_id.unwrap_or(media.s("id")))?;
    let begin = progress.filter(|p| !p.b("isFinished")).map_or(0.0, |p| p.f("currentTime"));
    let mut data = new_session(item, Some(user.id()), options.opt("mediaPlayer").unwrap_or("unknown"), device, begin, episode_id);
    let mut tracks = library::tracks(item.s("id"), media, episode_id);
    if tracks.is_empty() {
        error!("[PlaybackSessionManager] There is nothing to play in item \"{}\"", item.s("id"));
        return code(404);
    }
    let direct = options.b("forceDirectPlay") || (!options.b("forceTranscode") && can_play(&tracks, options.g("supportedMimeTypes")));
    let mut stream = None;
    debug!("[PlaybackSessionManager] \"{}\" starting {} for item \"{}\"", user.name(), if direct { "direct play session" } else { "stream session" }, item.s("id"));
    if !direct {
        data["playMethod"] = TRANSCODE.into();
        let opened = Stream::open(data.s("id"), user.id(), item.s("id"), data.s("displayTitle"), data.f("duration"), tracks, begin)?;
        tracks = vec![opened.track()];
        stream = Some(opened);
    }
    let mut session = Open { data, tracks, stream };
    let answer = client_json(&session, Some(item));
    // Only what is needed to find the files again
    for track in &mut session.tracks {
        *track = json!({ "index": track.g("index"), "startOffset": track.g("startOffset"), "duration": track.g("duration"), "title": track.g("title"), "contentUrl": track.g("contentUrl"), "mimeType": track.g("mimeType"), "codec": track.g("codec"), "metadata": track.g("metadata") });
    }
    OPEN.lock().push(session);
    socket::emit_admins("user_stream_update", user.public_json());
    json(answer)
}

// Progress

/// Settings of the library that say when a book counts as finished
fn finish_rules(library_id: &str) -> Result<Option<(Value, Value)>> {
    Ok(crate::libraries::get(library_id)?.map(|l| (l["settings"].g("markAsFinishedPercentComplete").clone(), l["settings"].g("markAsFinishedTimeRemaining").clone())))
}

fn send_progress(user_id: &str, progress: &Obj, session: &Obj) {
    socket::emit_user(
        user_id,
        "user_item_progress_updated",
        json!({ "id": progress["id"], "sessionId": session["id"], "deviceDescription": device_description(session.g("deviceInfo")), "data": users::progress_json(progress) }),
    );
}

fn sync(user: &User, id: &str, data: &Value) -> Result<bool> {
    let Some(before) = find(id) else { return Ok(false) };
    let item_id = before.data.str("libraryItemId");
    let Some(item) = db().get("libraryItems", &item_id)? else {
        error!("[PlaybackSessionManager] syncSession Library Item not found \"{item_id}\"");
        return Ok(false);
    };
    let Some((percent, remaining)) = finish_rules(item.s("libraryId"))? else { return Ok(false) };
    // Some apps send only how long they have played. The position stays then.
    let position = to_f64(data.g("currentTime")).filter(|t| t.is_finite());
    let session = change(id, |s| {
        if let Some(position) = position {
            s.data["currentTime"] = num(position);
        }
        if let Some(seconds) = to_f64(data.g("timeListened")).filter(|t| *t != 0.0) {
            s.data["timeListening"] = num(s.data.f("timeListening") + seconds);
            s.data["updatedAt"] = now().into();
        }
    })
    .unwrap_or_default();
    let duration = session.f("duration");
    let part = if duration > 0.0 { (session.f("currentTime") / duration).clamp(0.0, 1.0) } else { 0.0 };
    let payload = obj(json!({
        "libraryItemId": item_id, "episodeId": session.g("episodeId"), "duration": num(to_f64(data.g("duration")).filter(|d| *d > 0.0).unwrap_or(duration)), "currentTime": session.g("currentTime"),
        "progress": num(part), "markAsFinishedPercentComplete": percent, "markAsFinishedTimeRemaining": remaining
    }));
    if position.is_some() {
        if let Ok(progress) = users::save_progress(user, &payload)? {
            send_progress(user.id(), &progress, &session);
        }
    }
    save(&session)?;
    Ok(true)
}

async fn close_session(user: &User, id: &str, data: Option<&Value>) -> Result<()> {
    match data {
        Some(data) => drop(sync(user, id, data)?),
        None => save(&find(id).map(|s| s.data).unwrap_or_default())?,
    }
    let owner = find(id).map(|s| s.data.str("userId")).unwrap_or_default();
    remove(id).await;
    socket::emit_admins("user_stream_update", user.public_json());
    socket::emit_user(&owner, "user_session_closed", id.into());
    Ok(())
}

async fn remove(id: &str) {
    let removed = {
        let mut open = OPEN.lock();
        open.iter().position(|s| s.data.s("id") == id).map(|at| open.remove(at))
    };
    if let Some(stream) = removed.and_then(|s| s.stream) {
        stream.close(None).await;
    }
}

/// Sessions without a sign of life for a day and a half
pub async fn close_stale() {
    let limit = now() - 36 * 3600 * 1000;
    let stale: Vec<String> = OPEN.lock().iter().filter(|s| s.data.i("updatedAt") < limit).map(|s| s.data.str("id")).collect();
    for id in stale {
        info!("[PlaybackSessionManager] Closing stale session {id}");
        remove(&id).await;
    }
}

pub async fn close_all() {
    let all: Vec<String> = OPEN.lock().iter().map(|s| s.data.str("id")).collect();
    for id in all {
        if let Some(session) = find(&id) {
            let _ = save(&session.data);
        }
        remove(&id).await;
    }
}

/// What a phone has played while it was offline
fn sync_local(user: &User, sent: &Value, device: &Value) -> Result<Value> {
    let mut sent = sent.as_object().cloned().unwrap_or_default();
    let refused = |id: &Value, status: u16, error: &str| json!({ "id": id, "success": false, "statusCode": status, "error": error });
    let id = sent.g("id").clone();
    let item = library::load_item(sent.s("libraryItemId"))?;
    let episode = match &item {
        Some(item) if library::is_podcast(item) => item["media"].arr("podcastEpisodes").iter().find(|e| e.s("id") == sent.s("episodeId")).cloned(),
        _ => None,
    };
    let Some(item) = item.filter(|i| !library::is_podcast(i) || episode.is_some()) else {
        error!("[PlaybackSessionManager] syncLocalSession: Media item not found for session \"{}\" ({id})", sent.s("displayTitle"));
        return Ok(refused(&id, 500, "Media item not found"));
    };
    let Some((percent, remaining)) = finish_rules(item.s("libraryId"))? else { return Ok(refused(&id, 500, "Library not found")) };
    if !user.can_see_item(&item) {
        return Ok(refused(&id, 403, "User does not have access to this library item"));
    }
    if sent.s("id").starts_with("play_local_") {
        sent["id"] = OLD_IDS.lock().entry(sent.str("id")).or_insert_with(|| uuid::Uuid::new_v4().to_string()).clone().into();
    }
    let media = &item["media"];
    let session_id = sent.str("id");
    let (currently, updated) = (sent.g("currentTime").clone(), to_f64(sent.g("updatedAt")).map(|v| v as i64));
    let (date, day) = day_of(updated.unwrap_or_else(now));
    let session = match history_one(&session_id)? {
        Some(known) if known.s("userId") != user.id() && !user.is_admin() => return Ok(refused(&session_id.into(), 403, "Unauthorized")),
        Some(mut known) => {
            known["currentTime"] = currently;
            known["timeListening"] = sent.g("timeListening").clone();
            known["updatedAt"] = sent.g("updatedAt").clone();
            known["date"] = date.into();
            known["dayOfWeek"] = day.into();
            known
        }
        None => {
            let mut new = new_session(&item, Some(user.id()), sent.s("mediaPlayer"), device.clone(), 0.0, episode.as_ref().map(|e| e.s("id")));
            new["id"] = session_id.clone().into();
            for key in ["displayTitle", "displayAuthor", "coverPath", "playMethod", "mediaPlayer", "timeListening", "startTime", "currentTime", "startedAt", "updatedAt", "date", "dayOfWeek"] {
                if truthy(sent.g(key)) {
                    new[key] = sent[key].clone();
                }
            }
            for (key, value) in sent.g("mediaMetadata").as_object().into_iter().flatten() {
                new["mediaMetadata"][key] = value.clone();
            }
            if !sent.b("date") {
                new["date"] = date.into();
                new["dayOfWeek"] = day.into();
            }
            new
        }
    };
    // Also without listening time, as the phone does not send it again
    if session.f("timeListening") == 0.0 {
        let mut session = session.clone();
        session["timeListening"] = 0.001.into();
        save(&session)?;
        db().exec("UPDATE playbackSessions SET timeListening = 0 WHERE id = ?", p![&session_id])?;
    } else {
        save(&session)?;
    }
    let mut result = json!({ "id": session_id, "success": true, "progressSynced": false });
    let media_id = episode.as_ref().map_or_else(|| media.s("id"), |e| e.s("id"));
    if let Some(newer) = users::progress_of(user.id(), media_id)?.filter(|p| p.i("updatedAt") > session.i("updatedAt")) {
        info!("[PlaybackSessionManager] Not updating progress for \"{}\" because it has been updated more recently ({})", session.s("displayTitle"), newer.i("updatedAt"));
        return Ok(result);
    }
    let duration = session.f("duration");
    let part = if duration > 0.0 { (session.f("currentTime") / duration).clamp(0.0, 1.0) } else { 0.0 };
    let payload = obj(json!({
        "libraryItemId": item["id"], "episodeId": session.g("episodeId"), "duration": num(duration), "currentTime": session.g("currentTime"), "progress": num(part), "lastUpdate": session.g("updatedAt"),
        "markAsFinishedPercentComplete": percent, "markAsFinishedTimeRemaining": remaining
    }));
    if let Ok(progress) = users::save_progress(user, &payload)? {
        result["progressSynced"] = true.into();
        send_progress(user.id(), &progress, &session);
    }
    Ok(result)
}

// Addresses

fn open_session_of(req: &Req) -> Result<Open, Fail> {
    let Some(session) = find(req.p("id")) else { return Err(Fail::Code(404)) };
    if session.data.s("userId") != req.user().id() && !req.user().is_admin() {
        return Err(Fail::Code(403));
    }
    Ok(session)
}

pub async fn get_open(req: Req) -> Res {
    let session = open_session_of(&req)?;
    let item = library::load_item(session.data.s("libraryItemId"))?;
    json(client_json(&session, item.as_ref()))
}

pub async fn sync_open(req: Req) -> Res {
    let session = open_session_of(&req)?;
    code(if sync(req.user(), session.data.s("id"), &req.body)? { 200 } else { 500 })
}

pub async fn close_open(req: Req) -> Res {
    let session = open_session_of(&req)?;
    let data = req.body.as_object().is_some_and(|b| !b.is_empty()).then_some(&req.body);
    close_session(req.user(), session.data.s("id"), data).await?;
    ok()
}

pub async fn sync_one_local(req: Req) -> Res {
    let device = device_of(&req, req.body.g("deviceInfo"))?;
    let result = sync_local(req.user(), &req.body, &device)?;
    match result.opt("error") {
        Some(error) => text(result.i("statusCode") as u16, error),
        None => ok(),
    }
}

pub async fn sync_all_local(req: Req) -> Res {
    let device = device_of(&req, req.body.g("deviceInfo"))?;
    let results: Vec<Value> = req.body.arr("sessions").iter().map(|s| sync_local(req.user(), s, &device)).collect::<Result<_>>()?;
    json(json!({ "results": results }))
}

pub async fn list_all(req: Req) -> Res {
    if !req.user().is_admin() {
        return code(404);
    }
    let user_id = Some(req.q("user")).filter(|u| is_uuid(u));
    let sort = ["displayTitle", "duration", "playMethod", "startTime", "currentTime", "timeListening", "updatedAt", "createdAt"].into_iter().find(|s| *s == req.q("sort")).unwrap_or("updatedAt");
    let dir = if req.flag("desc") { "DESC" } else { "ASC" };
    let size = req.number("itemsPerPage").filter(|n| *n > 0).unwrap_or(10);
    let page = req.number("page").unwrap_or(0);
    let filter = if user_id.is_some() { "WHERE s.userId = ?" } else { "" };
    let params = user_id.map_or(p![], |u| p![u]);
    let total = db().count(&format!("SELECT COUNT(*) FROM playbackSessions s {filter}"), params.clone())?;
    let mut sessions = history(&format!("{filter} ORDER BY s.`{sort}` {dir} LIMIT {size} OFFSET {}", size * page), params)?;
    for session in &mut sessions {
        if let Some(user) = users::by_id(session.s("userId"))? {
            session.insert("user".into(), json!({ "id": user.id(), "username": user.name() }));
        }
    }
    let mut out = json!({ "total": total, "numPages": (total + size - 1) / size, "page": page, "itemsPerPage": size, "sessions": sessions });
    if let Some(user) = user_id {
        out["userId"] = user.into();
    }
    json(out)
}

pub async fn list_open(req: Req) -> Res {
    if !req.user().is_admin() {
        return code(404);
    }
    let mut sessions: Vec<Obj> = OPEN.lock().iter().map(|s| s.data.clone()).collect();
    for session in &mut sessions {
        let user = users::by_id(session.s("userId"))?;
        session.insert("user".into(), user.map_or(Value::Null, |u| json!({ "id": u.id(), "username": u.name() })));
    }
    json(json!({ "sessions": sessions, "shareSessions": share::open_sessions() }))
}

pub async fn delete(req: Req) -> Res {
    let Some(session) = db().get("playbackSessions", req.p("id"))? else { return code(404) };
    let user = req.user();
    if (session.s("userId") != user.id() && !user.is_admin()) || !user.can_delete() {
        return code(403);
    }
    remove(req.p("id")).await;
    db().delete("playbackSessions", req.p("id"))?;
    ok()
}

pub async fn batch_delete(req: Req) -> Res {
    req.need_admin()?;
    let ids = req.body.strings("sessions");
    if ids.is_empty() || ids.len() != req.body.arr("sessions").len() || ids.iter().any(|id| !is_uuid(id)) {
        return fail(400, "Invalid request body. \"sessions\" array of session id strings is required.");
    }
    for id in &ids {
        remove(id).await;
    }
    for part in ids.chunks(500) {
        db().exec(&format!("DELETE FROM playbackSessions WHERE id IN ({})", marks(part.len())), list(part))?;
    }
    info!("[SessionController] {} playback sessions removed by \"{}\"", ids.len(), req.user().name());
    ok()
}

/// /public/session/:id/track/:index, for devices such as a Chromecast that can not sign in
pub async fn track(req: Req) -> Res {
    let Ok(index) = req.p("index").parse::<i64>() else { return code(400) };
    let Some(session) = find(req.p("id")) else { return code(404) };
    let track = session.tracks.iter().find(|t| to_f64(t.g("index")).unwrap_or(1.0) as i64 == index);
    let Some(track) = track.or_else(|| session.tracks.first().filter(|_| index == 0 && session.data.s("mediaType") == "podcast")) else { return code(404) };
    if session.data.i("playMethod") == TRANSCODE && track.b("contentUrl") {
        return redirect(302, track.s("contentUrl"));
    }
    let Some(path) = track.g("metadata").opt("path") else { return code(500) };
    send_file(&req, path, audio_mime_type(extname(path))).await
}
