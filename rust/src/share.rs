//! Links with which somebody without an account can listen to one book.
use crate::cfg::cfg;
use crate::db::{db, iso, now};
use crate::http::{attachment, code, content, fail, json, json_code, send_file, set_cookie, text, Cookie, Fail, Req, Res};
use crate::json::{num, obj, to_f64, Obj, J};
use crate::util::{audio_mime_type, basename, extname, is_uuid};
use crate::{files, info, library, p, playback, socket, warn};
use anyhow::Result;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::LazyLock;

/// A visitor that listens now
#[derive(Clone)]
struct Visitor {
    /// In the cookie of the browser
    id: String,
    share_id: String,
    data: Obj,
    tracks: Vec<Value>,
    aspect: Value,
}

static VISITORS: LazyLock<Mutex<Vec<Visitor>>> = LazyLock::new(Default::default);

impl Visitor {
    fn client_json(&self) -> Value {
        let mut out = self.data.clone();
        out.insert("audioTracks".into(), self.tracks.clone().into());
        out.insert("libraryItem".into(), Value::Null);
        out.insert("coverAspectRatio".into(), self.aspect.clone());
        Value::Object(out)
    }
}

pub fn open_sessions() -> Vec<Obj> {
    VISITORS.lock().iter().map(|v| v.data.clone()).collect()
}

fn share_json(share: &Obj) -> Value {
    json!({
        "id": share["id"], "mediaItemId": share.g("mediaItemId"), "mediaItemType": share.g("mediaItemType"), "slug": share.g("slug"), "expiresAt": iso(share.g("expiresAt")),
        "createdAt": iso(share.g("createdAt")), "updatedAt": iso(share.g("updatedAt")), "isDownloadable": share.g("isDownloadable")
    })
}

/// The open link of a book, or null
pub fn of_media(media_id: &str) -> Result<Value> {
    Ok(db().one("SELECT * FROM mediaItemShares WHERE mediaItemId = ?", p![media_id])?.as_ref().map_or(Value::Null, share_json))
}

fn close(share: &Obj) -> Result<()> {
    VISITORS.lock().retain(|v| v.share_id != share.s("id"));
    db().delete("mediaItemShares", share.s("id"))?;
    socket::emit_admins("share_closed", share_json(share));
    Ok(())
}

/// Links that have come to their end, and visitors that are gone. Done every minute.
pub fn close_expired() -> Result<()> {
    for share in db().all("SELECT * FROM mediaItemShares WHERE expiresAt IS NOT NULL AND expiresAt < ?", p![crate::db::sql_date(now())])? {
        info!("[ShareManager] Removing expired media item share \"{}\"", share.s("id"));
        close(&share)?;
    }
    let limit = now() - 24 * 3600 * 1000;
    VISITORS.lock().retain(|v| v.data.i("updatedAt") >= limit);
    Ok(())
}

/// The book of a link moved to another item with a better copy
pub fn media_replaced(old_item: &str) {
    VISITORS.lock().retain(|v| v.data.s("libraryItemId") != old_item);
}

fn share_of(req: &Req) -> Result<Obj, Fail> {
    let Some(share) = db().one("SELECT * FROM mediaItemShares WHERE slug = ?", p![req.p("slug")])? else { return Err(Fail::Code(404)) };
    if share.b("expiresAt") && share.i("expiresAt") < now() {
        close(&share)?;
        return fail(404, "Media item share not found");
    }
    Ok(share)
}

fn cookie_of(req: &Req) -> Option<&str> {
    req.cookies.get("share_session_id").map(String::as_str).filter(|c| is_uuid(c))
}

pub async fn open(req: Req) -> Res {
    let share = share_of(&req)?;
    let mut start = to_f64(&req.q("t").into()).unwrap_or(0.0).max(0.0).trunc();
    let mut out = share_json(&share);
    if let Some(id) = cookie_of(&req) {
        let mut visitors = VISITORS.lock();
        if let Some(visitor) = visitors.iter_mut().find(|v| v.id == id) {
            if visitor.share_id == share.s("id") {
                if start > 0.0 && start < visitor.data.f("duration") {
                    visitor.data["currentTime"] = num(start);
                }
                out["playbackSession"] = visitor.client_json();
                return json(out);
            }
            visitors.retain(|v| v.id != id);
        }
    }
    let item = if share.s("mediaItemType") == "book" { library::load_one("li.mediaId = ?", p![share.s("mediaItemId")])? } else { None };
    let Some(item) = item else { return fail(404, "Media item not found") };
    let mut total = 0.0;
    let tracks: Vec<Value> = library::used_files(&item["media"])
        .into_iter()
        .map(|f| {
            let track = json!({
                "index": f["index"], "startOffset": num(total), "duration": f.g("duration"), "title": f["metadata"].s("filename"),
                "contentUrl": format!("{}/public/share/{}/track/{}", cfg().base, req.p("slug"), f["index"]), "mimeType": f.g("mimeType"), "codec": f.g("codec"), "metadata": f["metadata"]
            });
            total += f.f("duration");
            track
        })
        .collect();
    if start > total {
        warn!("[ShareController] Start time {start} is greater than total duration {total}");
        start = 0.0;
    }
    let id = cookie_of(&req).map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string);
    let device = playback::device_of(&req, &json!({ "clientName": "Abs Web Share", "deviceId": id }))?;
    let data = playback::new_session(&item, None, "web-share", device, start, None);
    let aspect = crate::libraries::get(item.s("libraryId"))?.map_or(Value::Null, |l| l["settings"].g("coverAspectRatio").clone());
    let visitor = Visitor { id: id.clone(), share_id: share.str("id"), data, tracks, aspect };
    out["playbackSession"] = visitor.client_json();
    VISITORS.lock().push(visitor);
    Ok(set_cookie(json(out)?, Cookie { name: "share_session_id", value: &id, age: 30 * 24 * 3600, extra: "; HttpOnly" }))
}

fn visitor_of(req: &Req) -> Result<(Obj, Visitor), Fail> {
    let Some(id) = cookie_of(req) else { return fail(404, "Share session not set") };
    let share = share_of(req)?;
    let visitor = VISITORS.lock().iter().find(|v| v.id == id && v.share_id == share.s("id")).cloned();
    match visitor {
        Some(visitor) => Ok((share, visitor)),
        None => fail(404, "Share session not found"),
    }
}

pub async fn cover(req: Req) -> Res {
    let (_, visitor) = visitor_of(&req)?;
    match visitor.data.opt("coverPath") {
        Some(path) => send_file(&req, path, None).await,
        None => fail(404, "Cover image not found"),
    }
}

pub async fn track(req: Req) -> Res {
    let (_, visitor) = visitor_of(&req)?;
    let index = req.p("index").parse::<i64>().unwrap_or(-1);
    let Some(track) = visitor.tracks.iter().find(|t| t.i("index") == index) else { return fail(404, "Track not found") };
    let path = track["metadata"].s("path");
    send_file(&req, path, audio_mime_type(extname(path))).await
}

pub async fn download(req: Req) -> Res {
    let (share, visitor) = visitor_of(&req)?;
    if !share.b("isDownloadable") {
        return fail(403, "Download is not allowed for this item");
    }
    let Some(item) = db().get("libraryItems", visitor.data.s("libraryItemId"))? else { return fail(404, "Library item not found") };
    let (path, title) = (item.s("path"), visitor.data.s("displayTitle"));
    info!("[ShareController] Requested download for book \"{title}\" at \"{path}\"");
    if !files::exists(path) {
        return text(500, "Failed to download the item");
    }
    if item.b("isFile") {
        return Ok(attachment(send_file(&req, path, audio_mime_type(extname(path))).await?, basename(item.s("relPath"))));
    }
    Ok(attachment(content("application/zip", files::zip_folder(path)), &format!("{title}.zip")))
}

pub async fn progress(req: Req) -> Res {
    let (_, visitor) = visitor_of(&req)?;
    let Some(time) = to_f64(req.body.g("currentTime")).filter(|t| *t >= 0.0) else { return fail(400, "Invalid current time") };
    if let Some(visitor) = VISITORS.lock().iter_mut().find(|v| v.id == visitor.id) {
        visitor.data["currentTime"] = num(time.min(visitor.data.f("duration")));
        visitor.data["updatedAt"] = now().into();
    }
    code(204)
}

pub async fn create(req: Req) -> Res {
    req.need_admin()?;
    let body = &req.body;
    let (slug, kind, media_id) = (body.s("slug"), body.s("mediaItemType"), body.s("mediaItemId"));
    if slug.trim().is_empty() || kind.is_empty() || media_id.is_empty() {
        return fail(400, "Missing or invalid required fields");
    }
    let Some(expires) = to_f64(body.g("expiresAt")).filter(|t| *t >= 0.0) else { return fail(400, "Invalid expiration date") };
    let table = match kind {
        "book" => "books",
        "podcastEpisode" => "podcastEpisodes",
        _ => return fail(400, "Invalid media item type"),
    };
    if let Some(known) = db().one("SELECT * FROM mediaItemShares WHERE slug = ? OR mediaItemId = ?", p![slug, media_id])? {
        return fail(409, if known.s("mediaItemId") == media_id { "Item is already shared" } else { "Slug is already in use" });
    }
    if !db().exists(table, media_id)? {
        return fail(404, "Media item not found");
    }
    let expires = if expires > 0.0 { json!(expires as i64) } else { Value::Null };
    let share = db().insert("mediaItemShares", obj(json!({ "slug": slug, "expiresAt": expires, "mediaItemId": media_id, "mediaItemType": kind, "userId": req.user().id(), "isDownloadable": body.b("isDownloadable") })))?;
    let out = share_json(&share);
    socket::emit_admins("share_open", out.clone());
    json_code(201, out)
}

pub async fn delete(req: Req) -> Res {
    req.need_admin()?;
    let Some(share) = db().get("mediaItemShares", req.p("id"))? else { return fail(404, "Media item share not found") };
    close(&share)?;
    code(204)
}
