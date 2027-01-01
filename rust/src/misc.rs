//! Settings, tags, uploads, keys for programs, and other small parts of the API.
use crate::db::{db, now};
use crate::http::{code, json, json_code, ok, text, Fail, Req, Res};
use crate::json::{obj, truthy, Obj, J};
use crate::util::{self, dirname, is_strict_sub_path, sanitize_filename, title_ignore_prefix};
use crate::{auth, covers, cron, files, html, info, items, libraries, library, log, p, settings, tasks, tools, users, warn, watch};
use anyhow::Result;
use base64::Engine;
use regex::Regex;
use serde_json::{json, Value};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub async fn tasks(req: Req) -> Res {
    let mut out = json!({ "tasks": tasks::list(req.user()) });
    if libraries::include_of(&req).iter().any(|i| i == "queue") && req.user().is_admin() {
        out["queuedTaskData"] = json!({ "embedMetadata": tools::queued() });
    }
    json(out)
}

pub async fn update_settings(req: Req) -> Res {
    req.need_admin()?;
    if !req.body.is_object() {
        return text(400, "Invalid settings update object");
    }
    let changes = req.fields();
    if changes.get("allowIframe").is_some_and(|v| !truthy(v)) && crate::cfg::env("ALLOW_IFRAME").as_deref() == Some("1") {
        return text(400, "Cannot disable iframe when ALLOW_IFRAME is enabled in environment");
    }
    if changes.b("allowedOrigins") && !changes["allowedOrigins"].is_array() {
        return text(400, "allowedOrigins must be an array");
    }
    if settings::patch_server(&changes)? {
        if changes.contains_key("backupSchedule") {
            cron::restart();
        }
        if changes.contains_key("scannerDisableWatcher") {
            watch::restart();
        }
    }
    json(json!({ "serverSettings": settings::server_for_browser() }))
}

/// Words like "the" that are passed over when titles are sorted
pub async fn update_sorting_prefixes(req: Req) -> Res {
    req.need_admin()?;
    if req.body.arr("sortingPrefixes").is_empty() {
        return text(400, "Invalid request body");
    }
    let mut prefixes: Vec<String> = vec![];
    for prefix in req.body.strings("sortingPrefixes").iter().map(|p| p.trim().to_lowercase()).filter(|p| !p.is_empty()) {
        if !prefixes.contains(&prefix) {
            prefixes.push(prefix);
        }
    }
    if prefixes.is_empty() {
        return text(400, "Invalid sortingPrefixes in request body");
    }
    settings::change_server(|s| {
        s.insert("sortingPrefixes".into(), prefixes.into());
    })?;
    let mut count = 0;
    db().transaction(|| {
        for (table, name, sort) in [("books", "title", "titleIgnorePrefix"), ("podcasts", "title", "titleIgnorePrefix"), ("series", "name", "nameIgnorePrefix")] {
            for row in db().all(&format!("SELECT id, {name} AS name, {sort} AS sort FROM {table}"), p![])? {
                let wanted = title_ignore_prefix(row.s("name"));
                if wanted != row.s("sort") {
                    db().update(table, row.s("id"), [(sort.to_string(), wanted.into())].into_iter().collect())?;
                    count += 1;
                }
            }
        }
        Ok(())
    })?;
    json(json!({ "rowsUpdated": count, "serverSettings": settings::server_for_browser() }))
}

// Tags and genres

fn all_of(what: &str) -> Result<Vec<String>> {
    let sql = format!("SELECT DISTINCT v.value FROM books b, json_each(b.{what}) v UNION SELECT DISTINCT v.value FROM podcasts p, json_each(p.{what}) v");
    Ok(db().texts(&sql, p![])?.into_iter().filter(|v| !v.is_empty()).collect())
}

/// Gives a tag or a genre another name, or removes it. Returns if the new name was there already, and how many items were changed.
fn rename(what: &str, old: &str, new: Option<&str>) -> Result<(bool, i64)> {
    let sql = format!(
        "SELECT li.id FROM libraryItems li LEFT JOIN books b ON b.id = li.mediaId LEFT JOIN podcasts p ON p.id = li.mediaId \
         WHERE EXISTS (SELECT 1 FROM json_each(coalesce(b.{what}, p.{what})) v WHERE v.value IN (?, ?))"
    );
    let (mut merged, mut count) = (false, 0);
    for item in db().texts(&sql, p![old, new.unwrap_or(old)])? {
        let Some(row) = db().get("libraryItems", &item)? else { continue };
        let table = if library::is_podcast(&row) { "podcasts" } else { "books" };
        let Some(media) = db().get(table, row.s("mediaId"))? else { continue };
        let mut list = media.strings(what);
        merged |= new.is_some_and(|n| list.iter().any(|v| v == n));
        if !list.iter().any(|v| v == old) {
            continue;
        }
        list.retain(|v| v != old);
        if let Some(new) = new.filter(|n| !list.iter().any(|v| v == n)) {
            list.push(new.to_string());
        }
        db().update(table, media.s("id"), [(what.to_string(), list.into())].into_iter().collect())?;
        items::item_changed(&item)?;
        count += 1;
    }
    Ok((merged, count))
}

fn name_in_path(text: &str) -> String {
    let engine = base64::engine::general_purpose::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new().with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent).with_decode_allow_trailing_bits(true),
    );
    let text = util::decode_uri(text).replace('-', "+").replace('_', "/");
    String::from_utf8_lossy(&engine.decode(text).unwrap_or_default()).into_owned()
}

pub async fn tags(req: Req) -> Res {
    req.need_admin()?;
    let mut tags = all_of("tags")?;
    tags.sort_by(|a, b| util::natural_cmp(a, b));
    json(json!({ "tags": tags }))
}

pub async fn genres(req: Req) -> Res {
    req.need_admin()?;
    json(json!({ "genres": all_of("genres")? }))
}

pub async fn rename_tag(req: Req) -> Res {
    req.need_admin()?;
    let (Some(old), Some(new)) = (req.body.opt("tag"), req.body.opt("newTag")) else { return code(400) };
    let (merged, count) = rename("tags", old, Some(new))?;
    json(json!({ "tagMerged": merged, "numItemsUpdated": count }))
}

pub async fn rename_genre(req: Req) -> Res {
    req.need_admin()?;
    let (Some(old), Some(new)) = (req.body.opt("genre"), req.body.opt("newGenre")) else { return code(400) };
    let (merged, count) = rename("genres", old, Some(new))?;
    json(json!({ "genreMerged": merged, "numItemsUpdated": count }))
}

pub async fn delete_tag(req: Req) -> Res {
    req.need_admin()?;
    json(json!({ "numItemsUpdated": rename("tags", &name_in_path(req.p("tag")), None)?.1 }))
}

pub async fn delete_genre(req: Req) -> Res {
    req.need_admin()?;
    json(json!({ "numItemsUpdated": rename("genres", &name_in_path(req.p("genre")), None)?.1 }))
}

// The rest of the settings

pub async fn watcher_update(req: Req) -> Res {
    req.need_admin()?;
    let (Some(library), Some(path), Some(kind)) = (req.body.opt("libraryId"), req.body.opt("path"), req.body.opt("type")) else { return code(400) };
    let path = util::posix_str(path);
    match kind {
        "add" => watch::report(library, &path, false),
        "unlink" => watch::report(library, &path, true),
        "rename" if req.body.opt("oldPath").is_some() => watch::report(library, &path, false),
        _ => return code(400),
    }
    ok()
}

pub async fn validate_cron(req: Req) -> Res {
    match req.body.opt("expression") {
        None => code(400),
        Some(text_) if cron::is_valid(text_) => ok(),
        Some(_) => text(400, "Invalid cron expression"),
    }
}

pub async fn auth_settings(req: Req) -> Res {
    req.need_admin()?;
    json(settings::authentication())
}

pub async fn update_auth_settings(req: Req) -> Res {
    req.need_admin()?;
    if !req.body.is_object() {
        return text(400, "Invalid auth settings update object");
    }
    let address = Regex::new(r"(?i)^\w+://[\w.-]+(/[\w./-]*)*$")?;
    let mut current = settings::authentication();
    // It is left out as long as nobody has chosen it
    if let Some(current) = current.as_object_mut() {
        current.entry("authOpenIDSubfolderForRedirectURLs").or_insert(Value::Null);
    }
    let mut set = Obj::new();
    for (key, old) in current.as_object().into_iter().flatten() {
        let Some(new) = req.body.get(key) else { continue };
        match key.as_str() {
            "authOpenIDSamplePermissions" => {}
            "authActiveAuthMethods" => {
                let sorted = |list: Vec<String>| {
                    let mut list: Vec<String> = list.into_iter().filter(|m| m == "local" || m == "openid").collect();
                    list.sort();
                    list
                };
                let methods = sorted(req.body.strings(key));
                if methods.is_empty() {
                    warn!("[MiscController] Invalid value for authActiveAuthMethods");
                } else if methods != sorted(current.strings(key)) {
                    info!("[MiscController] Active auth methods are now {}", methods.join(", "));
                    set.insert(key.clone(), methods.into());
                }
            }
            "authOpenIDMobileRedirectURIs" => {
                let all_valid = new.as_array().is_some_and(|list| {
                    let any = list.iter().any(|u| u == "*");
                    !(any && list.len() > 1) && list.iter().all(|u| u == "*" || u.as_str().is_some_and(|u| address.is_match(u)))
                });
                if !all_valid {
                    warn!("[MiscController] Invalid value for authOpenIDMobileRedirectURIs");
                } else if new != old {
                    set.insert(key.clone(), new.clone());
                }
            }
            "authOpenIDAutoLaunch" | "authOpenIDAutoRegister" => {
                if !new.is_boolean() {
                    warn!("[MiscController] Invalid value for {key}. Expected boolean");
                } else if new != old {
                    set.insert(key.clone(), new.clone());
                }
            }
            _ if !new.is_null() && !new.is_string() => warn!("[MiscController] Invalid value for {key}. Expected string or null"),
            _ => {
                // An empty text has a meaning only for the subfolder
                let empty_is_null = |v: &Value| if v == "" && key != "authOpenIDSubfolderForRedirectURLs" { Value::Null } else { v.clone() };
                let mut new = empty_is_null(new);
                if key == "authLoginCustomMessage" && new.is_string() {
                    new = empty_is_null(&html::sanitize(new.as_str().unwrap_or("")).into());
                }
                if new != empty_is_null(old) {
                    set.insert(key.clone(), new);
                }
            }
        }
    }
    let updated = !set.is_empty();
    if updated {
        settings::change_server(|s| s.extend(set))?;
    }
    json(json!({ "updated": updated, "serverSettings": settings::server_for_browser() }))
}

pub async fn logger_data(req: Req) -> Res {
    req.need_admin()?;
    json(json!({ "currentDailyLogs": log::recent(5000) }))
}

pub async fn purge_cache(req: Req) -> Res {
    req.need_admin()?;
    covers::purge_all()?;
    ok()
}

pub async fn purge_items_cache(req: Req) -> Res {
    req.need_admin()?;
    covers::purge_items()?;
    ok()
}

// Choosing a folder

pub async fn paths(req: Req) -> Res {
    req.need_admin()?;
    let path = req.q("path");
    let level = req.number("level").unwrap_or(0);
    if !path.is_empty() && !(Path::new(path).is_absolute() && files::exists(path)) {
        return text(400, "Invalid \"path\" query string");
    }
    let mut folders = if cfg!(windows) && path.is_empty() {
        files::drives().into_iter().map(|d| json!({ "path": d, "dirname": d, "level": 0 })).collect()
    } else {
        files::folders_in(if path.is_empty() { "/" } else { path }, level)
    };
    let own = [crate::cfg::cfg().config.as_str(), crate::cfg::cfg().metadata.as_str(), "/proc", "/sys"];
    folders.retain(|f| !own.contains(&f.s("path")));
    json(json!({ "posix": !cfg!(windows), "directories": folders }))
}

// Uploads. The answer says exactly what is in the way.

fn refused(status: u16, error: &str, kind: &str, more: Value) -> Fail {
    let mut body = json!({ "code": kind, "error": error });
    for (key, value) in more.as_object().into_iter().flatten() {
        body[key] = value.clone();
    }
    Fail::Json(status, body)
}

fn path_exists() -> Fail {
    refused(409, "File already exists", "UPLOAD_PATH_EXISTS", Value::Null)
}

fn write_problem(err: std::io::Error) -> Fail {
    match err.kind() {
        ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem => refused(403, "Cannot write to this library folder", "UPLOAD_FOLDER_NOT_WRITABLE", Value::Null),
        ErrorKind::AlreadyExists | ErrorKind::NotADirectory => path_exists(),
        _ => Fail::Error(err.into()),
    }
}

/// Resolves "." and "..", also for folders that do not exist yet
fn resolve(path: &str) -> String {
    let mut out = PathBuf::new();
    for part in Path::new(path).components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => drop(out.pop()),
            other => out.push(other),
        }
    }
    util::posix(&out)
}

fn item_at(path: &str) -> Result<Option<Obj>> {
    let compare = if cfg!(windows) { "lower(path) = lower(?)" } else { "path = ?" };
    db().one(&format!("SELECT id, title FROM libraryItems WHERE {compare}"), p![path])
}

/// A book in a folder above would take in the new files
fn item_above(root: &str, path: &str) -> Result<Option<Obj>> {
    let mut parent = dirname(path);
    for _ in 0..2 {
        if !is_strict_sub_path(root, parent) {
            break;
        }
        if let Some(item) = item_at(parent)? {
            return Ok(Some(item));
        }
        parent = dirname(parent);
    }
    Ok(None)
}

pub async fn path_exists_check(req: Req) -> Res {
    if !req.user().can_upload() {
        return code(403);
    }
    let (Some(directory), Some(folder_path)) = (req.body.opt("directory"), req.body.opt("folderPath")) else { return json_code(400, json!({ "error": "Invalid request body" })) };
    let Some(folder) = db().one("SELECT * FROM libraryFolders WHERE path = ?", p![folder_path])? else { return code(404) };
    if !req.user().can_see_library(folder.s("libraryId")) {
        return code(403);
    }
    let path = resolve(&util::join(folder.s("path"), directory));
    if !util::is_same_or_sub_path(folder.s("path"), &path) {
        return code(400);
    }
    if files::exists(&path) {
        return json(json!({ "exists": true }));
    }
    match item_above(folder.s("path"), &path)? {
        Some(item) => json(json!({ "exists": true, "libraryItemTitle": item.s("title") })),
        None => json(json!({ "exists": false })),
    }
}

/// Folders that are missing above a path, the deepest last
fn missing_folders(path: &str) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut at = Some(Path::new(path));
    while let Some(path) = at.filter(|p| !p.exists()) {
        out.insert(0, path.to_path_buf());
        at = path.parent();
    }
    out
}

pub async fn upload(mut req: Req) -> Res {
    if !req.user().can_upload() {
        warn!("User \"{}\" attempted to upload without permission", req.user().name());
        return code(403);
    }
    let (body, uploads) = files::read_form(&mut req).await?;
    let user = req.user();
    if uploads.is_empty() {
        return code(400);
    }
    let (Some(library_id), Some(folder_id), Some(title)) = (body.opt("library"), body.opt("folder"), body.opt("title")) else { return text(400, "Invalid request body") };
    let overwrite = ["true", "1"].contains(&body.s("overwrite"));
    if overwrite && !(user.can_update() && user.can_delete()) {
        return code(403);
    }
    let Some(library) = libraries::get(library_id)? else { return text(404, "Library not found") };
    if !user.can_see_library(library_id) {
        return code(403);
    }
    let Some(folder) = library.arr("folders").iter().find(|f| f.s("id") == folder_id) else { return text(404, "Folder not found") };
    let root = util::posix_str(folder.s("path"));
    let title = sanitize_filename(title);
    if title.is_empty() {
        return text(400, "Invalid upload path");
    }
    let mut target = root.clone();
    if !libraries::is_podcast(&library) {
        for part in [body.s("author"), body.s("series")].map(sanitize_filename) {
            if !part.is_empty() {
                target = util::join(&target, &part);
            }
        }
    }
    target = resolve(&util::join(&target, &title));
    if !is_strict_sub_path(&root, &target) {
        return text(400, "Invalid upload path");
    }
    let names: Vec<String> = uploads.iter().map(|u| sanitize_filename(&u.name)).collect();
    for (i, name) in names.iter().enumerate() {
        if name.is_empty() {
            return text(400, "Invalid file name");
        }
        if names[..i].iter().any(|n| n.eq_ignore_ascii_case(name)) {
            return Err(refused(409, "Duplicate file name in upload", "UPLOAD_DUPLICATE_FILENAME", Value::Null));
        }
    }
    if let Some(item) = item_above(&root, &target)? {
        let title = item.s("title");
        return Err(refused(409, &format!("Library item exists: {title}"), "UPLOAD_LIBRARY_ITEM_EXISTS", json!({ "libraryItemTitle": title })));
    }
    let existing = std::fs::symlink_metadata(&target);
    let is_new = match &existing {
        Err(err) if err.kind() == ErrorKind::NotFound => true,
        Err(err) => return Err(write_problem(err.kind().into())),
        Ok(meta) if !meta.is_dir() => return Err(path_exists()),
        Ok(_) => false,
    };
    if !is_new {
        let known = match item_at(&target)? {
            Some(item) => library::load_item(item.s("id"))?,
            None => None,
        };
        if !user.can_update() || known.is_some_and(|item| !user.can_see_item(&item)) {
            return text(403, "Forbidden");
        }
        for name in &names {
            match std::fs::symlink_metadata(util::join(&target, name)) {
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => return Err(write_problem(err)),
                Ok(meta) if meta.is_dir() || meta.is_symlink() || !overwrite => return Err(path_exists()),
                Ok(_) => {}
            }
        }
    }
    info!("Uploading {} files to {target}", uploads.len());
    let folders = missing_folders(&target);
    let mut made = vec![];
    let result = tokio::task::block_in_place(|| {
        std::fs::create_dir_all(&target).map_err(write_problem)?;
        for (upload, name) in uploads.iter().zip(&names) {
            let path = util::join(&target, name);
            let is_new = !files::exists(&path);
            if is_new {
                // Fails if somebody else was faster
                std::fs::OpenOptions::new().write(true).create_new(true).open(&path).map_err(write_problem)?;
                made.push(path.clone());
            }
            files::move_file(&upload.temp, &path).map_err(write_problem)?;
        }
        Ok(())
    });
    if let Err(problem) = result {
        made.iter().for_each(|path| drop(std::fs::remove_file(path)));
        // Only folders that are empty go
        folders.iter().rev().for_each(|folder| drop(std::fs::remove_dir(folder)));
        return Err(problem);
    }
    ok()
}

// Keys for other programs

fn key_json(key: &Obj) -> Result<Value> {
    let person = |id: &str| -> Result<Value> { Ok(db().one("SELECT id, username, type FROM users WHERE id = ?", p![id])?.map_or(Value::Null, Value::Object)) };
    let mut out = Value::Object(key.clone());
    for date in ["expiresAt", "lastUsedAt", "createdAt", "updatedAt"] {
        out[date] = crate::db::iso(key.g(date));
    }
    out["user"] = person(key.s("userId"))?;
    out["createdByUser"] = person(key.s("createdByUserId"))?;
    Ok(out)
}

/// The user of a new or changed key
fn user_for_key(req: &Req, id: &Value) -> Result<String, Fail> {
    let user = users::by_id(id.as_str().unwrap_or(""))?.ok_or(Fail::Code(400))?;
    if user.is_root() && !req.user().is_root() { Err(Fail::Code(403)) } else { Ok(user.id().to_string()) }
}

fn key_of(req: &Req) -> Result<Obj, Fail> {
    req.need_admin()?;
    let key = db().get("apiKeys", req.p("id"))?.ok_or(Fail::Code(404))?;
    let of_root = users::by_id(key.s("userId"))?.is_some_and(|u| u.is_root());
    if of_root && !req.user().is_root() { Err(Fail::Code(403)) } else { Ok(key) }
}

pub async fn keys(req: Req) -> Res {
    req.need_admin()?;
    let keys = db().all("SELECT * FROM apiKeys", p![])?.iter().map(key_json).collect::<Result<Vec<_>>>()?;
    json(json!({ "apiKeys": keys }))
}

pub async fn create_key(req: Req) -> Res {
    req.need_admin()?;
    let Some(name) = req.body.opt("name") else { return code(400) };
    let expires = req.body.g("expiresIn");
    if truthy(expires) && !expires.as_f64().is_some_and(|e| e > 0.0) {
        return code(400);
    }
    let seconds = expires.as_f64().filter(|e| *e > 0.0).map(|e| e as i64);
    let user_id = user_for_key(&req, req.body.g("userId"))?;
    let id = uuid::Uuid::new_v4().to_string();
    let token = auth::api_key_token(&id, name, seconds)?;
    let row = json!({
        "id": id, "name": name, "expiresAt": seconds.map(|s| now() + s * 1000), "userId": user_id, "isActive": req.body.b("isActive"), "createdByUserId": req.user().id()
    });
    let key = db().insert("apiKeys", obj(row))?;
    info!("[ApiKeyController] Created API key \"{name}\"");
    let mut out = json!({ "apiKey": token });
    for (k, v) in key_json(&key)?.as_object().into_iter().flatten() {
        out[k] = v.clone();
    }
    json(json!({ "apiKey": out }))
}

pub async fn update_key(req: Req) -> Res {
    let key = key_of(&req)?;
    let mut set = Obj::new();
    if let Some(id) = req.body.get("userId") {
        set.insert("userId".into(), user_for_key(&req, id)?.into());
    }
    if let Some(active) = req.body.get("isActive") {
        if !active.is_boolean() {
            return code(400);
        }
        set.insert("isActive".into(), active.clone());
    }
    set.retain(|k, v| key.g(k) != v);
    if !set.is_empty() {
        db().update("apiKeys", key.s("id"), set)?;
        info!("[ApiKeyController] Updated API key \"{}\"", key.s("name"));
    }
    json(json!({ "apiKey": key_json(&db().get("apiKeys", key.s("id"))?.unwrap_or_default())? }))
}

pub async fn delete_key(req: Req) -> Res {
    let key = key_of(&req)?;
    db().delete("apiKeys", key.s("id"))?;
    info!("[ApiKeyController] Deleted API key \"{}\"", key.s("name"));
    ok()
}
