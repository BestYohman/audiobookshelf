//! People with an account. A `User` is a snapshot of the row in the database, and is replaced after every change.
use crate::db::{db, now};
use crate::json::{obj, to_f64, Obj, J};
use crate::{auth, p};
use anyhow::{bail, Context, Result};
use parking_lot::{Mutex, RwLock};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

pub struct User {
    pub row: Obj,
}

static CACHE: LazyLock<RwLock<HashMap<String, Arc<User>>>> = LazyLock::new(Default::default);
/// Users whose app still has a token without an end date
static OLD_TOKEN: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// Name in the sign-in provider's settings => name here
pub const PERMISSION_NAMES: &[(&str, &str)] = &[
    ("canDownload", "download"), ("canUpload", "upload"), ("canDelete", "delete"), ("canUpdate", "update"), ("canAccessExplicitContent", "accessExplicitContent"),
    ("canAccessAllLibraries", "accessAllLibraries"), ("canAccessAllTags", "accessAllTags"), ("canCreateEReader", "createEreader"), ("tagsAreDenylist", "selectedTagsNotAccessible"),
    ("allowedLibraries", "librariesAccessible"), ("allowedTags", "itemTagsSelected"),
];

pub fn sample_permissions() -> String {
    let mut out = Obj::new();
    for (name, _) in PERMISSION_NAMES {
        let value = match *name {
            "allowedLibraries" => json!(["5406ba8a-16e1-451d-96d7-4931b0a0d966", "918fd848-7c1d-4a02-818a-847435a879ca"]),
            "allowedTags" => json!(["ExampleTag", "AnotherTag", "ThirdTag"]),
            _ => json!(false),
        };
        out.insert(name.to_string(), value);
    }
    serde_json::to_string_pretty(&out).unwrap_or_default()
}

pub fn default_permissions(kind: &str) -> Value {
    let admin = kind == "root" || kind == "admin";
    json!({
        "download": true, "update": admin, "delete": kind == "root", "upload": admin, "createEreader": admin, "accessAllLibraries": true, "accessAllTags": true,
        "accessExplicitContent": admin, "selectedTagsNotAccessible": false, "librariesAccessible": [], "itemTagsSelected": []
    })
}

impl User {
    pub fn id(&self) -> &str {
        self.row.s("id")
    }
    pub fn name(&self) -> &str {
        self.row.s("username")
    }
    /// "root", "admin", "user" or "guest"
    pub fn kind(&self) -> &str {
        self.row.s("type")
    }
    pub fn is_root(&self) -> bool {
        self.kind() == "root"
    }
    pub fn is_admin(&self) -> bool {
        self.is_root() || self.kind() == "admin"
    }
    pub fn is_active(&self) -> bool {
        self.row.b("isActive")
    }
    fn permission(&self, name: &str) -> bool {
        self.row.g("permissions").b(name)
    }
    pub fn can_see_explicit(&self) -> bool {
        self.permission("accessExplicitContent") && self.is_active()
    }
    pub fn can_delete(&self) -> bool {
        self.permission("delete") && self.is_active()
    }
    pub fn can_update(&self) -> bool {
        self.permission("update") && self.is_active()
    }
    pub fn can_download(&self) -> bool {
        self.permission("download") && self.is_active()
    }
    pub fn can_upload(&self) -> bool {
        self.permission("upload") && self.is_active()
    }
    pub fn all_tags(&self) -> bool {
        self.permission("accessAllTags")
    }
    pub fn tags_are_excluded(&self) -> bool {
        self.permission("selectedTagsNotAccessible")
    }
    pub fn tags(&self) -> Vec<String> {
        self.row.g("permissions").strings("itemTagsSelected")
    }
    pub fn openid_sub(&self) -> Option<&str> {
        self.row.g("extraData").opt("authOpenIDSub")
    }

    pub fn can_see_library(&self, library_id: &str) -> bool {
        self.permission("accessAllLibraries") || self.row.g("permissions").arr("librariesAccessible").iter().any(|id| id == library_id)
    }

    pub fn can_see_tags(&self, tags: &[Value]) -> bool {
        if self.all_tags() {
            return true;
        }
        let permissions = self.row.g("permissions");
        let selected = permissions.arr("itemTagsSelected");
        if self.tags_are_excluded() {
            return !tags.iter().any(|t| selected.contains(t));
        }
        tags.iter().any(|t| selected.contains(t))
    }

    /// `item` needs "libraryId" and "media" with "explicit" and "tags"
    pub fn can_see_item(&self, item: &Obj) -> bool {
        let media = item.g("media");
        self.can_see_library(item.s("libraryId")) && (self.can_see_explicit() || !(media.b("explicit") || media.g("metadata").b("explicit"))) && self.can_see_tags(media.arr("tags"))
    }

    pub fn hidden_series(&self) -> Vec<String> {
        self.row.g("extraData").strings("seriesHideFromContinueListening")
    }

    pub fn default_library(&self) -> Result<Value> {
        let ids = db().texts("SELECT id FROM libraries ORDER BY displayOrder ASC", p![])?;
        Ok(ids.into_iter().find(|id| self.can_see_library(id)).map_or(Value::Null, Value::from))
    }

    /// For the list of people that are online
    pub fn public_json(&self) -> Value {
        json!({
            "id": self.id(), "username": self.name(), "type": self.kind(), "session": crate::playback::session_of_user(self.id()),
            "lastSeen": self.row.g("lastSeen"), "createdAt": self.row.g("createdAt")
        })
    }

    pub fn browser_json(&self, hide_root_token: bool, minimal: bool) -> Result<Value> {
        let r = &self.row;
        let mut permissions = r.g("permissions").as_object().cloned().unwrap_or_default();
        let libraries = permissions.remove("librariesAccessible").unwrap_or(json!([]));
        let tags = permissions.remove("itemTagsSelected").unwrap_or(json!([]));
        let mut out = json!({
            "id": r.g("id"), "username": r.g("username"), "email": r.g("email"), "type": r.g("type"),
            "token": if self.is_root() && hide_root_token { json!("") } else { r.g("token").clone() },
            "seriesHideFromContinueListening": self.hidden_series(),
            "isActive": r.g("isActive"), "isLocked": r.g("isLocked"), "lastSeen": r.g("lastSeen"), "createdAt": r.g("createdAt"),
            "permissions": permissions, "librariesAccessible": libraries, "itemTagsSelected": tags, "hasOpenIDLink": self.openid_sub().is_some(),
        });
        if OLD_TOKEN.lock().contains(self.id()) {
            out["isOldToken"] = true.into();
        }
        if !minimal {
            out["mediaProgress"] = progress_list(self.id())?.iter().map(progress_json).collect();
            out["bookmarks"] = r.arr("bookmarks").to_vec().into();
        }
        Ok(out)
    }

    /// The fields of a user that only change through `update`
    pub fn bookmarks(&self) -> Vec<Value> {
        self.row.arr("bookmarks").to_vec()
    }
}

pub fn mark_old_token(user_id: &str, old: bool) {
    let mut users = OLD_TOKEN.lock();
    if old {
        users.insert(user_id.to_string());
    } else {
        users.remove(user_id);
    }
}

pub fn clear_cache() {
    CACHE.write().clear();
}

fn keep(row: Option<Obj>) -> Option<Arc<User>> {
    let user = Arc::new(User { row: row? });
    CACHE.write().insert(user.id().to_string(), user.clone());
    Some(user)
}

pub fn by_id(id: &str) -> Result<Option<Arc<User>>> {
    if let Some(user) = CACHE.read().get(id) {
        return Ok(Some(user.clone()));
    }
    Ok(keep(db().get("users", id)?))
}

/// Ids had another form before version 2.3, and old apps may still send them
pub fn by_id_or_old_id(id: &str) -> Result<Option<Arc<User>>> {
    if let Some(user) = by_id(id)? {
        return Ok(Some(user));
    }
    Ok(keep(db().one("SELECT * FROM users WHERE extraData->>'$.oldUserId' = ?", p![id])?))
}

pub fn by_name(name: &str) -> Result<Option<Arc<User>>> {
    Ok(keep(db().one("SELECT * FROM users WHERE lower(username) = ?", p![name.to_lowercase()])?))
}

pub fn by_email(email: &str) -> Result<Option<Arc<User>>> {
    Ok(keep(db().one("SELECT * FROM users WHERE lower(email) = ?", p![email.to_lowercase()])?))
}

pub fn by_openid_sub(sub: &str) -> Result<Option<Arc<User>>> {
    Ok(keep(db().one("SELECT * FROM users WHERE extraData->>'$.authOpenIDSub' = ?", p![sub])?))
}

pub fn all() -> Result<Vec<Arc<User>>> {
    Ok(db().all("SELECT * FROM users ORDER BY createdAt", p![])?.into_iter().map(|row| Arc::new(User { row })).collect())
}

pub fn has_root() -> Result<bool> {
    Ok(db().count("SELECT COUNT(*) FROM users WHERE type = 'root'", p![])? > 0)
}

pub fn update(id: &str, changes: Obj) -> Result<Arc<User>> {
    db().update("users", id, changes)?;
    reload(id)?.context("The user is gone")
}

/// Changes one field based on its current value, while nobody else can change it
pub fn change(id: &str, field: &str, f: impl FnOnce(&mut Value)) -> Result<Arc<User>> {
    db().transaction(|| {
        let mut row = db().get("users", id)?.context("The user is gone")?;
        let mut value = row.remove(field).unwrap_or(Value::Null);
        f(&mut value);
        db().update("users", id, obj(json!({ field: value })))?;
        Ok(())
    })?;
    reload(id)?.context("The user is gone")
}

pub fn reload(id: &str) -> Result<Option<Arc<User>>> {
    CACHE.write().remove(id);
    by_id(id)
}

pub fn create(kind: &str, username: &str, email: Value, pash: Value, permissions: Value, extra: Value) -> Result<Arc<User>> {
    let id = uuid::Uuid::new_v4().to_string();
    let token = auth::permanent_token(&id, username)?;
    let row = json!({
        "id": id, "type": kind, "username": username, "email": email, "pash": pash, "token": token, "isActive": true, "isLocked": false,
        "permissions": permissions, "bookmarks": [], "extraData": extra
    });
    db().insert("users", obj(row))?;
    reload(&id)?.context("The user was not saved")
}

pub fn create_root(username: &str, pash: &str) -> Result<Arc<User>> {
    if has_root()? {
        bail!("There is a root user already");
    }
    create("root", username, Value::Null, pash.into(), default_permissions("root"), json!({ "seriesHideFromContinueListening": [] }))
}

pub fn remove(id: &str) -> Result<()> {
    db().delete("users", id)?;
    CACHE.write().remove(id);
    Ok(())
}

// How far people are in books and episodes

pub fn progress_list(user_id: &str) -> Result<Vec<Obj>> {
    db().all("SELECT * FROM mediaProgresses WHERE userId = ?", p![user_id])
}

pub fn progress_of(user_id: &str, media_item_id: &str) -> Result<Option<Obj>> {
    db().one("SELECT * FROM mediaProgresses WHERE userId = ? AND mediaItemId = ?", p![user_id, media_item_id])
}

/// Progress of a library item, or of one of its episodes
pub fn item_progress(user_id: &str, item_id: &str, episode_id: Option<&str>) -> Result<Option<Obj>> {
    Ok(match episode_id {
        Some(episode) => progress_of(user_id, episode)?.filter(|p| p.g("extraData").s("libraryItemId") == item_id),
        None => db().one("SELECT * FROM mediaProgresses WHERE userId = ? AND extraData->>'$.libraryItemId' = ?", p![user_id, item_id])?,
    })
}

pub fn progress_json(p: &Obj) -> Value {
    let extra = p.g("extraData");
    json!({
        "id": p.g("id"), "userId": p.g("userId"), "libraryItemId": extra.g("libraryItemId"),
        "episodeId": if p.s("mediaItemType") == "podcastEpisode" { p.g("mediaItemId") } else { &Value::Null },
        "mediaItemId": p.g("mediaItemId"), "mediaItemType": p.g("mediaItemType"), "duration": p.g("duration"),
        "progress": if extra.b("progress") { extra["progress"].clone() } else { json!(0) },
        "currentTime": p.g("currentTime"), "isFinished": p.b("isFinished"), "hideFromContinueListening": p.b("hideFromContinueListening"),
        "ebookLocation": p.g("ebookLocation"), "ebookProgress": p.g("ebookProgress"), "lastUpdate": p.g("updatedAt"), "startedAt": p.g("createdAt"), "finishedAt": p.g("finishedAt"),
    })
}

fn ratio(p: &Obj) -> f64 {
    if p.f("duration") == 0.0 {
        return 0.0;
    }
    (p.f("currentTime") / p.f("duration")).clamp(0.0, 1.0)
}

/// Why progress could not be saved
pub struct Refused(pub u16, pub &'static str);

/// Changes the progress of a user in a book or an episode. `payload` has "libraryItemId", maybe "episodeId", and what to change.
pub fn save_progress(user: &User, payload: &Obj) -> Result<Result<Obj, Refused>> {
    let item_id = payload.s("libraryItemId");
    let (media_id, podcast_id, item) = match payload.opt("episodeId") {
        Some(episode_id) => {
            let Some(episode) = db().one("SELECT id, podcastId FROM podcastEpisodes WHERE id = ?", p![episode_id])? else { return Ok(Err(Refused(404, "Episode not found"))) };
            let found = db().one(
                "SELECT li.id, li.libraryId, li.mediaType, p.explicit, p.tags FROM libraryItems li, podcasts p WHERE li.mediaId = ? AND p.id = li.mediaId",
                p![episode.s("podcastId")],
            )?;
            let Some(item) = found else { return Ok(Err(Refused(404, "Library item not found"))) };
            if !item_id.is_empty() && item.s("id") != item_id {
                return Ok(Err(Refused(400, "Episode does not belong to library item")));
            }
            (episode.str("id"), episode["podcastId"].clone(), item)
        }
        None => {
            let found = db().one(
                "SELECT li.id, li.libraryId, li.mediaId, li.mediaType, b.explicit, b.tags FROM libraryItems li LEFT JOIN books b ON b.id = li.mediaId WHERE li.id = ?",
                p![item_id],
            )?;
            let Some(item) = found else { return Ok(Err(Refused(404, "Library item not found"))) };
            if item.s("mediaType") != "book" {
                return Ok(Err(Refused(400, "Library item is not a book")));
            }
            (item.str("mediaId"), Value::Null, item)
        }
    };
    let mut access = item;
    let media = json!({ "explicit": access.g("explicit"), "tags": access.g("tags") });
    access.insert("media".into(), media);
    if !user.can_see_item(&access) {
        return Ok(Err(Refused(403, "User does not have access to this library item")));
    }
    db().transaction(|| {
        if let Some(progress) = progress_of(user.id(), &media_id)? {
            return apply_progress(progress, payload).map(Ok);
        }
        let number = |key: &str| to_f64(payload.g(key)).unwrap_or(0.0);
        let finished = payload.b("isFinished");
        let row = json!({
            "userId": user.id(), "mediaItemId": media_id, "podcastId": podcast_id, "mediaItemType": if payload.b("episodeId") { "podcastEpisode" } else { "book" },
            "duration": number("duration"), "currentTime": number("currentTime"), "isFinished": finished, "hideFromContinueListening": payload.b("hideFromContinueListening"),
            "ebookLocation": payload.opt("ebookLocation"), "ebookProgress": number("ebookProgress"),
            "finishedAt": if !finished { Value::Null } else if payload.b("finishedAt") { payload["finishedAt"].clone() } else { now().into() },
            "createdAt": if payload.b("createdAt") { payload["createdAt"].clone() } else { now().into() },
            "extraData": { "libraryItemId": payload.g("libraryItemId"), "progress": if finished { 1.0 } else { number("progress") } }
        });
        db().insert("mediaProgresses", obj(row)).map(Ok)
    })
}

fn apply_progress(before: Obj, payload: &Obj) -> Result<Obj> {
    let mut p = before.clone();
    if !p["extraData"].is_object() {
        p["extraData"] = json!({});
    }
    let mut skip: Vec<&str> = Vec::new();
    if payload.contains_key("isFinished") {
        if payload.b("isFinished") && !p.b("isFinished") {
            p["finishedAt"] = if payload.b("finishedAt") { payload["finishedAt"].clone() } else { now().into() };
            p["extraData"]["progress"] = 1.into();
            skip.push("finishedAt");
        } else if !payload.b("isFinished") && p.b("isFinished") {
            p["finishedAt"] = Value::Null;
            p["extraData"]["progress"] = 0.into();
            p["currentTime"] = 0.into();
            skip.extend(["finishedAt", "currentTime"]);
        }
    } else if let Some(progress) = to_f64(payload.g("progress")).filter(|v| *v != ratio(&p)) {
        p["extraData"]["progress"] = crate::json::num(progress.clamp(0.0, 1.0));
    }
    for field in ["duration", "currentTime", "isFinished", "hideFromContinueListening", "ebookLocation", "ebookProgress", "finishedAt"] {
        let Some(value) = payload.get(field).filter(|_| !skip.contains(&field)) else { continue };
        p[field] = match field {
            // What is not a number would lose the position
            "duration" | "currentTime" | "ebookProgress" => match to_f64(value).filter(|v| v.is_finite()) {
                Some(number) => crate::json::num(number),
                None => continue,
            },
            "isFinished" | "hideFromContinueListening" => crate::json::truthy(value).into(),
            _ => value.clone(),
        };
    }
    let moved = p.f("currentTime") != before.f("currentTime");
    if moved && !payload.b("hideFromContinueListening") {
        p["hideFromContinueListening"] = false.into();
    }
    let mut at_end = false;
    if p.f("duration") != 0.0 {
        let percent = to_f64(payload.g("markAsFinishedPercentComplete")).filter(|v| *v > 0.0);
        let remaining = p.f("duration") - p.f("currentTime");
        at_end = match percent {
            Some(percent) => percent / 100.0 < ratio(&p),
            None => remaining < to_f64(payload.g("markAsFinishedTimeRemaining")).unwrap_or(10.0),
        };
        if at_end {
            crate::info!("[MediaProgress] Marking media progress as finished at {}% with {remaining} seconds left (media item {})", ratio(&p) * 100.0, p.s("mediaItemId"));
        }
    }
    if !p.b("isFinished") && at_end {
        p["isFinished"] = true.into();
        if !p.b("finishedAt") {
            p["finishedAt"] = now().into();
        }
        p["extraData"]["progress"] = 1.into();
    } else if p.b("isFinished") && moved && !at_end {
        p["isFinished"] = false.into();
        p["finishedAt"] = Value::Null;
    }
    let id = p.str("id");
    let changes: Obj = p.iter().filter(|(k, v)| !crate::json::same(before.g(k), v)).map(|(k, v)| (k.clone(), v.clone())).collect();
    if !changes.is_empty() {
        db().update("mediaProgresses", &id, changes)?;
    }
    if payload.b("lastUpdate") {
        let time = to_f64(&payload["lastUpdate"]).map(|v| v as i64).or_else(|| crate::db::foreign_date(payload.s("lastUpdate")));
        match time {
            Some(time) => db().update_silent("mediaProgresses", &id, obj(json!({ "updatedAt": time })))?,
            None => {
                crate::warn!("[MediaProgress] Invalid date provided for lastUpdate: {} (media item {})", payload["lastUpdate"], p.s("mediaItemId"));
                0
            }
        };
    }
    db().get("mediaProgresses", &id)?.context("The progress is gone")
}

/// Removes what belongs to books that are gone. Done at the start.
pub fn clean_up() -> Result<()> {
    let removed = db().exec(
        "DELETE FROM mediaProgresses WHERE mediaItemId IS NULL OR (mediaItemId NOT IN (SELECT id FROM books) AND mediaItemId NOT IN (SELECT id FROM podcastEpisodes))",
        p![],
    )?;
    if removed > 0 {
        crate::info!("[Server] Removed {removed} media progress for media items that no longer exist in db");
    }
    for user in all()? {
        let hidden = user.hidden_series();
        let mut kept = Vec::new();
        for id in &hidden {
            if db().exists("series", id)? {
                kept.push(id.clone());
            }
        }
        if kept.len() != hidden.len() {
            change(user.id(), "extraData", |extra| extra["seriesHideFromContinueListening"] = kept.into())?;
        }
    }
    Ok(())
}
