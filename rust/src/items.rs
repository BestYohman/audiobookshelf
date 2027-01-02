//! One book or podcast: showing, editing, files, removing.
use crate::db::{db, list, marks};
use crate::http::{attachment, code, content, fail, json, ok, send_file, text, Fail, Req, Res};
use crate::json::{is_string_list, num, obj, same, Obj, J};
use crate::util::{self, audio_mime_type, extname, file_type, format_of};
use crate::{audio, cfg, collections, covers, cron, debug, error, feeds, ffmpeg, files, find, html, info, library, p, playback, podcasts, scan, settings, share, socket, tools, upgrade, users, warn};
use anyhow::{Context, Result};
use serde_json::{json, Value};

/// The item of the address, if this user may see it and do this
pub fn item_of(req: &Req) -> Result<Obj, Fail> {
    let Some(item) = library::load_item(req.p("id"))? else { return Err(Fail::Code(404)) };
    let user = req.user();
    if !user.can_see_item(&item) {
        return Err(Fail::Code(403));
    }
    let allowed = match req.method.as_str() {
        _ if req.path.contains("/play") => true,
        "DELETE" => user.can_delete(),
        "PATCH" | "POST" => user.can_update(),
        _ => true,
    };
    if allowed { Ok(item) } else { Err(Fail::Code(403)) }
}

fn file_of<'a>(req: &Req, item: &'a Obj) -> Result<&'a Value, Fail> {
    item.arr("libraryFiles").iter().find(|f| f.s("ino") == req.p("fileid")).ok_or(Fail::Code(404))
}

fn path_of(file: &Value) -> &str {
    file.g("metadata").s("path")
}

fn is_ebook(file: &Value) -> bool {
    file_type(&format_of(&format!("x{}", file.g("metadata").s("ext")))) == "ebook"
}

/// Writes metadata.json for an item, as the backup of its details
pub fn save_metadata_file(item_id: &str) -> Result<()> {
    let Some(mut item) = library::load_item(item_id)? else { return Ok(()) };
    let with_item = settings::server().b("storeMetadataWithItem") && !item.b("isFile");
    let folder = if with_item { item.str("path") } else { cfg::metadata_path(&["items", item_id]) };
    let path = format!("{folder}/metadata.json");
    let text = serde_json::to_string_pretty(&library::metadata_json(&item["media"], library::is_podcast(&item)))?;
    if let Err(err) = files::write_text(&path, &text) {
        error!("Failed to save json file at \"{path}\": {err:#}");
        return Ok(());
    }
    if with_item {
        // The next scan must not take this for a change
        let Value::Array(list) = item.remove("libraryFiles").unwrap_or_default() else { return Ok(()) };
        let mut list = list;
        match list.iter_mut().find(|f| path_of(f) == path) {
            Some(file) => {
                let stat = files::stat(&path)?;
                file["ino"] = stat.ino.into();
                file["metadata"]["mtimeMs"] = stat.mtime.into();
                file["metadata"]["ctimeMs"] = stat.ctime.into();
                file["metadata"]["size"] = stat.size.into();
            }
            None => list.push(files::library_file(&path, "metadata.json")?),
        }
        let folder = files::stat(&folder)?;
        let size: f64 = list.iter().map(|f| f.g("metadata").f("size")).sum();
        db().update("libraryItems", item_id, obj(json!({ "libraryFiles": list, "mtime": folder.mtime, "ctime": folder.ctime, "size": num(size) })))?;
    }
    debug!("[LibraryItem] Saved metadata for \"{}\" file to \"{path}\"", item["media"].s("title"));
    Ok(())
}

// Removing

/// Removes an item with progress, playlist entries, feed, pictures. `media_ids`: the book or the episodes.
pub fn remove_item(item_id: &str, media_ids: &[String], library_id: &str) -> Result<()> {
    if !media_ids.is_empty() {
        db().exec(&format!("DELETE FROM mediaProgresses WHERE mediaItemId IN ({})", marks(media_ids.len())), list(media_ids))?;
    }
    collections::forget_media(media_ids)?;
    feeds::close_of(item_id)?;
    covers::purge_cover(item_id);
    let folder = cfg::metadata_path(&["items", item_id]);
    if files::exists(&folder) {
        files::remove(&folder);
    }
    if let Some(row) = db().get("libraryItems", item_id)? {
        db().transaction(|| {
            db().delete("libraryItems", item_id)?;
            db().delete(if row.s("mediaType") == "podcast" { "podcasts" } else { "books" }, row.s("mediaId"))
        })?;
    }
    socket::emit_library("item_removed", json!({ "id": item_id, "libraryId": library_id }), library_id);
    Ok(())
}

pub fn remove_empty_series(ids: &[String]) -> Result<()> {
    let mut removed = vec![];
    for id in ids {
        if let Some(row) = db().one("SELECT id, name, libraryId FROM series s WHERE id = ? AND NOT EXISTS (SELECT 1 FROM bookSeries bs WHERE bs.seriesId = s.id)", p![id])? {
            db().delete("series", id)?;
            info!("[ApiRouter] Series \"{}\" is now empty. Removing series", row.s("name"));
            socket::emit_library("series_removed", json!({ "id": id, "libraryId": row["libraryId"] }), row.s("libraryId"));
            removed.push(id);
        }
    }
    for id in removed {
        feeds::close_of(id)?;
    }
    Ok(())
}

/// Authors without books go, unless somebody has given them a picture or a description
pub fn remove_empty_authors(ids: &[String]) -> Result<()> {
    for id in ids {
        let sql = "SELECT id, name, libraryId FROM authors a WHERE id = ? AND coalesce(asin, '') = '' AND coalesce(description, '') = '' AND coalesce(imagePath, '') = '' \
            AND NOT EXISTS (SELECT 1 FROM bookAuthors ba WHERE ba.authorId = a.id)";
        if let Some(row) = db().one(sql, p![id])? {
            db().delete("authors", id)?;
            socket::emit_library("author_removed", json!({ "id": id, "libraryId": row["libraryId"] }), row.s("libraryId"));
            info!("[ApiRouter] Removed author \"{}\" with no books", row.s("name"));
        }
    }
    Ok(())
}

fn ids_of(list: &[Value]) -> Vec<String> {
    list.iter().map(|v| v.str("id")).collect()
}

fn remove_with_files(item: &Obj, hard: bool) -> Result<()> {
    let media = &item["media"];
    let media_ids = if library::is_podcast(item) { ids_of(media.arr("podcastEpisodes")) } else { vec![media.str("id")] };
    info!("[LibraryItemController] ({}) deleting Library Item \"{}\" with id \"{}\"", if hard { "Hard" } else { "Soft" }, media.s("title"), item.s("id"));
    remove_item(item.s("id"), &media_ids, item.s("libraryId"))?;
    if hard {
        info!("[LibraryItemController] Deleting library item from file system at \"{}\"", item.s("path"));
        files::remove(item.s("path"));
    }
    remove_empty_series(&ids_of(media.arr("series")))?;
    remove_empty_authors(&ids_of(media.arr("authors")))
}

pub async fn delete(req: Req) -> Res {
    remove_with_files(&item_of(&req)?, req.flag("hard"))?;
    ok()
}

// Showing

pub async fn one(req: Req) -> Res {
    let item = item_of(&req)?;
    if !req.flag("expanded") {
        return json(library::full_json(&item));
    }
    let include: Vec<&str> = req.q("include").split(',').collect();
    let id = item.s("id");
    let mut out = library::expanded_json(&item);
    if include.contains(&"progress") {
        let episode = Some(req.q("episode")).filter(|e| !e.is_empty());
        out["userMediaProgress"] = users::item_progress(req.user().id(), id, episode)?.as_ref().map_or(Value::Null, users::progress_json);
    }
    if include.contains(&"rssfeed") {
        out["rssFeed"] = feeds::minified_of(id)?.unwrap_or_default();
    }
    if library::is_podcast(&item) {
        if include.contains(&"downloads") {
            let (queued, current) = podcasts::downloads_of(id);
            out["episodeDownloadsQueued"] = queued.into();
            if let Some(current) = current {
                out["episodesDownloading"] = json!([current]);
            }
        }
    } else if req.user().is_admin() && include.contains(&"share") {
        out["mediaItemShare"] = share::of_media(item.s("mediaId"))?;
    }
    json(out)
}

// Editing

fn text_or_null(value: &Value) -> Option<Value> {
    match value {
        Value::Number(n) => Some(n.to_string().into()),
        Value::String(_) | Value::Null => Some(value.clone()),
        _ => None,
    }
}

/// Changes details of a book or podcast. Returns if something is different now.
pub fn update_details(media: &Value, payload: &Value, podcast: bool) -> Result<bool> {
    let mut changes = Obj::new();
    let fields: &[(&str, &str)] = if podcast {
        &[
            ("title", "title"), ("author", "author"), ("releaseDate", "releaseDate"), ("feedUrl", "feedURL"), ("imageUrl", "imageURL"), ("description", "description"),
            ("itunesPageUrl", "itunesPageURL"), ("itunesId", "itunesId"), ("itunesArtistId", "itunesArtistId"), ("language", "language"), ("type", "podcastType"),
        ]
    } else {
        &[
            ("title", "title"), ("subtitle", "subtitle"), ("publishedYear", "publishedYear"), ("publishedDate", "publishedDate"), ("publisher", "publisher"), ("description", "description"),
            ("isbn", "isbn"), ("asin", "asin"), ("language", "language"),
        ]
    };
    if let Some(details) = payload["metadata"].as_object() {
        for (name, column) in fields {
            let Some(value) = details.get(*name).and_then(text_or_null) else { continue };
            let value = match value.as_str() {
                Some("") | None => Value::Null,
                Some(text) if *name == "description" => html::sanitize(text).into(),
                Some(_) => value,
            };
            changes.insert(column.to_string(), value);
        }
        for name in if podcast { &["explicit"][..] } else { &["explicit", "abridged"] } {
            if details.contains_key(*name) {
                changes.insert(name.to_string(), details.b(name).into());
            }
        }
        for name in if podcast { &["genres"][..] } else { &["narrators", "genres"] } {
            if let Some(value) = details.get(*name).filter(|v| is_string_list(v)) {
                changes.insert(name.to_string(), value.clone());
            }
        }
    }
    if is_string_list(payload.g("tags")) {
        changes.insert("tags".into(), payload["tags"].clone());
    }
    if podcast {
        if payload.has("autoDownloadEpisodes") {
            changes.insert("autoDownloadEpisodes".into(), payload.b("autoDownloadEpisodes").into());
        }
        if payload.g("autoDownloadSchedule").is_string() {
            changes.insert("autoDownloadSchedule".into(), payload["autoDownloadSchedule"].clone());
        }
        for key in ["lastEpisodeCheck", "maxEpisodesToKeep", "maxNewEpisodesToDownload"] {
            if payload.g(key).is_number() {
                changes.insert(key.into(), payload[key].clone());
            }
        }
    }
    changes.retain(|key, value| !same(media.g(key), value));
    if let Some(title) = changes.get("title") {
        let sort = util::title_ignore_prefix(title.as_str().unwrap_or(""));
        changes.insert("titleIgnorePrefix".into(), sort.into());
    }
    if changes.is_empty() {
        return Ok(false);
    }
    db().update(if podcast { "podcasts" } else { "books" }, media.s("id"), changes)?;
    Ok(true)
}

#[derive(Default)]
pub struct Linked {
    pub removed: Vec<String>,
    pub changed: bool,
}

/// Gives a book these authors, by name
pub fn set_authors(book: &Value, names: &[String], library_id: &str) -> Result<Linked> {
    let names = crate::names::dedupe(names);
    let book_id = book.s("id");
    let mut out = Linked::default();
    let same_name = |a: &str, b: &str| a.to_lowercase() == b.to_lowercase();
    for author in book.arr("authors").iter().filter(|a| !names.iter().any(|n| same_name(n, a.s("name")))) {
        db().exec("DELETE FROM bookAuthors WHERE authorId = ? AND bookId = ?", p![author.s("id"), book_id])?;
        send_author(author.as_object().context("an author")?)?;
        out.removed.push(author.str("id"));
        out.changed = true;
    }
    for name in names.iter().filter(|n| !book.arr("authors").iter().any(|a| same_name(n, a.s("name")))) {
        let (author, created) = library::find_or_create_author(name, library_id)?;
        if db().count("SELECT COUNT(*) FROM bookAuthors WHERE authorId = ? AND bookId = ?", p![author.s("id"), book_id])? > 0 {
            continue;
        }
        db().insert("bookAuthors", obj(json!({ "bookId": book_id, "authorId": author["id"] })))?;
        if created {
            socket::emit_library("author_added", library::author_json(&author), library_id);
        } else {
            send_author(&author)?;
        }
        out.changed = true;
    }
    Ok(out)
}

/// Tells open pages how many books an author has now
fn send_author(author: &Obj) -> Result<()> {
    let data = library::author_json_with_count(author)?;
    if data.b("numBooks") {
        socket::emit_library("author_updated", data, author.s("libraryId"));
    }
    Ok(())
}

/// Gives a book these series: objects with "name" and "sequence"
pub fn set_series(book: &Value, wanted: &[Value], library_id: &str) -> Result<Linked> {
    let mut out = Linked::default();
    if wanted.iter().any(|s| s.opt("name").is_none()) {
        return Ok(out);
    }
    let book_id = book.s("id");
    let same_name = |a: &Value, b: &Value| a.s("name").to_lowercase() == b.s("name").to_lowercase();
    for entry in wanted {
        let sequence = entry["sequence"].as_str();
        let series_id = match book.arr("series").iter().find(|s| same_name(s, entry)) {
            Some(series) => series.str("id"),
            None => {
                let (series, is_new) = library::find_or_create_series(entry.s("name"), library_id)?;
                if is_new {
                    socket::emit_library("series_added", library::series_json(&series), library_id);
                }
                series.str("id")
            }
        };
        match db().one("SELECT id, sequence FROM bookSeries WHERE bookId = ? AND seriesId = ?", p![book_id, &series_id])? {
            Some(link) if link["sequence"].as_str() == sequence => {}
            Some(link) => {
                db().exec("UPDATE bookSeries SET sequence = ? WHERE id = ?", p![sequence, link.s("id")])?;
                out.changed = true;
            }
            None => {
                db().insert("bookSeries", obj(json!({ "bookId": book_id, "seriesId": series_id, "sequence": sequence })))?;
                out.changed = true;
            }
        }
    }
    for series in book.arr("series").iter().filter(|s| !wanted.iter().any(|w| same_name(w, s))) {
        db().exec("DELETE FROM bookSeries WHERE seriesId = ? AND bookId = ?", p![series.s("id"), book_id])?;
        out.removed.push(series.str("id"));
        out.changed = true;
    }
    Ok(out)
}

/// Marks an item as changed, writes its file and tells everybody. Returns it as it is now.
pub fn item_changed(id: &str) -> Result<Obj> {
    db().update("libraryItems", id, Obj::new())?;
    save_metadata_file(id)?;
    let item = library::load_item(id)?.context("The item is gone")?;
    socket::emit_item("item_updated", &item);
    Ok(item)
}

/// Applies what the edit window sends. Returns if something changed.
fn apply_edit(item: &Obj, payload: &Value) -> Result<bool> {
    let podcast = library::is_podcast(item);
    let media = &item["media"];
    let library_id = item.s("libraryId");
    let mut changed = update_details(media, payload, podcast)?;
    if podcast {
        return Ok(changed);
    }
    if let Some(series) = payload["metadata"]["series"].as_array() {
        let result = set_series(media, series, library_id)?;
        remove_empty_series(&result.removed)?;
        changed |= result.changed;
    }
    if let Some(authors) = payload["metadata"]["authors"].as_array() {
        let names: Vec<String> = authors.iter().filter_map(|a| a["name"].as_str()).map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect();
        let result = set_authors(media, &names, library_id)?;
        remove_empty_authors(&result.removed)?;
        changed |= result.changed;
    }
    Ok(changed)
}

pub async fn update_media(req: Req) -> Res {
    let item = item_of(&req)?;
    let id = item.s("id");
    let payload = &req.body;
    let url = payload.opt("url");
    if let Some(url) = url {
        if !req.user().can_upload() {
            return code(403);
        }
        match covers::download(url, id, covers::item_folder(&item), false).await {
            Ok(path) => db().update(media_table(&item), item.s("mediaId"), obj(json!({ "coverPath": path })))?,
            Err(message) => return fail(400, message),
        };
    }
    let schedule = payload.opt("autoDownloadSchedule");
    if library::is_podcast(&item) && schedule.is_some_and(|s| !cron::is_valid(s)) {
        return fail(400, "Invalid auto download schedule cron expression");
    }
    let changed = apply_edit(&item, payload)? || url.is_some();
    let item = if changed { item_changed(id)? } else { item };
    if changed && library::is_podcast(&item) {
        cron::restart();
    }
    json(json!({ "updated": changed, "libraryItem": library::full_json(&item) }))
}

fn media_table(item: &Obj) -> &'static str {
    if library::is_podcast(item) { "podcasts" } else { "books" }
}

fn set_cover(item: &Obj, path: Option<&str>) -> Result<()> {
    db().update(media_table(item), item.s("mediaId"), obj(json!({ "coverPath": path })))?;
    db().update("libraryItems", item.s("id"), Obj::new())?;
    socket::emit_item_id("item_updated", item.s("id"));
    Ok(())
}

pub async fn upload_cover(mut req: Req) -> Res {
    let item = item_of(&req)?;
    if !req.user().can_upload() {
        return code(403);
    }
    let result = if let Some(url) = req.body.opt("url") {
        covers::download(url, item.s("id"), covers::item_folder(&item), false).await
    } else if req.header("content-type").starts_with("multipart/") {
        let (_, uploads) = files::read_form(&mut req).await?;
        match uploads.iter().find(|u| u.field == "cover") {
            Some(upload) => covers::save_upload(&item, upload),
            None => return fail(400, "Invalid request no file or url"),
        }
    } else {
        return fail(400, "Invalid request no file or url");
    };
    match result {
        Ok(path) => {
            set_cover(&item, Some(&path))?;
            json(json!({ "success": true, "cover": path }))
        }
        Err(message) => fail(400, message),
    }
}

pub async fn update_cover(req: Req) -> Res {
    let item = item_of(&req)?;
    if !req.body.b("cover") {
        return fail(400, "Invalid request no cover path");
    }
    match covers::choose(req.body.s("cover"), &item) {
        Ok((path, changed)) => {
            if changed {
                set_cover(&item, Some(&path))?;
            }
            json(json!({ "success": true, "cover": path }))
        }
        Err(message) => fail(500, message),
    }
}

pub async fn remove_cover(req: Req) -> Res {
    let item = item_of(&req)?;
    if item["media"].b("coverPath") {
        covers::purge_cover(item.s("id"));
        set_cover(&item, None)?;
    }
    ok()
}

pub async fn update_tracks(req: Req) -> Res {
    let item = item_of(&req)?;
    let order = req.body.arr("orderedFileData");
    let known = item["media"].arr("audioFiles");
    let find = |ino: &str| known.iter().find(|f| f.s("ino") == ino);
    if library::is_podcast(&item) || order.is_empty() || order.iter().any(|f| find(f.s("ino")).is_none()) {
        return code(400);
    }
    let mut index = 0;
    let mut sorted: Vec<Value> = order
        .iter()
        .filter_map(|wanted| {
            let mut file = find(wanted.s("ino"))?.clone();
            let exclude = wanted.b("exclude");
            index += !exclude as i64;
            file["manuallyVerified"] = true.into();
            file["exclude"] = exclude.into();
            file["index"] = if exclude { -1 } else { index }.into();
            Some(file)
        })
        .collect();
    sorted.sort_by_key(|f| f.i("index"));
    // The original leaves the length as it was, which is wrong if files are left out now
    let duration = audio::duration_of(&sorted);
    db().update("books", item.s("mediaId"), obj(json!({ "audioFiles": sorted, "duration": num(duration) })))?;
    crate::upgrade::update_progress_of_book(item.s("mediaId"), duration)?;
    let item = library::load_item(item.s("id"))?.context("The item is gone")?;
    socket::emit_item("item_updated", &item);
    json(library::full_json(&item))
}

pub async fn update_chapters(req: Req) -> Res {
    if !req.user().can_update() {
        return code(403);
    }
    let item = item_of(&req)?;
    if item.b("isMissing") || library::is_podcast(&item) || library::used_files(&item["media"]).is_empty() {
        return code(500);
    }
    let Some(wanted) = req.body["chapters"].as_array().filter(|c| c.iter().all(|c| c.opt("title").is_some() && c["start"].is_number() && c["end"].is_number())) else { return code(400) };
    let chapters: Vec<Value> = wanted.iter().enumerate().map(|(i, c)| json!({ "id": i, "title": c["title"], "start": c["start"], "end": c["end"] })).collect();
    let current = item["media"].arr("chapters");
    let changed = chapters.len() != current.len() || chapters.iter().zip(current).any(|(a, b)| ["title", "start", "end"].iter().any(|k| !same(a.g(k), b.g(k))));
    if changed {
        db().update("books", item.s("mediaId"), obj(json!({ "chapters": chapters })))?;
        save_metadata_file(item.s("id"))?;
        socket::emit_item_id("item_updated", item.s("id"));
    }
    json(json!({ "success": true, "updated": changed }))
}

// Many at once

/// Items of a request. Err if this user may not see one of them.
fn items_by_ids(req: &Req, ids: &Value) -> Result<Vec<Obj>, Fail> {
    let ids: Vec<String> = ids.as_array().into_iter().flatten().filter_map(|i| i.as_str().map(str::to_string)).collect();
    let items = library::load_items_by_id(&ids)?;
    if items.iter().any(|i| !req.user().can_see_item(i)) {
        return Err(Fail::Code(403));
    }
    Ok(items)
}

pub async fn batch_delete(req: Req) -> Res {
    if !req.user().can_delete() {
        return code(403);
    }
    if req.body.arr("libraryItemIds").is_empty() {
        return fail(400, "Invalid request body");
    }
    let items = items_by_ids(&req, &req.body["libraryItemIds"])?;
    if items.is_empty() {
        return code(404);
    }
    for item in &items {
        remove_with_files(item, req.flag("hard"))?;
    }
    ok()
}

pub async fn batch_update(req: Req) -> Res {
    if !req.user().can_update() {
        return code(403);
    }
    let Some(updates) = req.body.as_array().filter(|u| !u.is_empty()) else { return code(400) };
    let mut ids: Vec<&str> = updates.iter().filter_map(|u| u.opt("id")).collect();
    ids.sort();
    ids.dedup();
    if ids.len() != updates.len() {
        return code(400);
    }
    let items = items_by_ids(&req, &ids.into())?;
    if items.len() != updates.len() {
        return code(404);
    }
    let mut count = 0;
    for update in updates {
        let Some(item) = items.iter().find(|i| i["id"] == update["id"]) else { continue };
        let payload = update.g("mediaPayload");
        if library::is_podcast(item) && payload.opt("autoDownloadSchedule").is_some_and(|s| !cron::is_valid(s)) {
            warn!("[LibraryItemController] Invalid auto download schedule cron expression for library item \"{}\" - skipping update", item["media"].s("title"));
            continue;
        }
        if apply_edit(item, payload)? {
            item_changed(item.s("id"))?;
            count += 1;
        }
    }
    json(json!({ "success": true, "updates": count }))
}

pub async fn batch_get(req: Req) -> Res {
    if req.body.arr("libraryItemIds").is_empty() {
        return fail(403, "Invalid payload");
    }
    let items = items_by_ids(&req, &req.body["libraryItemIds"])?;
    json(json!({ "libraryItems": items.iter().map(library::expanded_json).collect::<Vec<_>>() }))
}

fn match_options(body: &Value) -> Obj {
    let mut out = Obj::new();
    for key in ["provider", "title", "author", "isbn", "asin"] {
        if let Some(value) = body.opt(key) {
            out.insert(key.into(), value.into());
        }
    }
    for key in ["overrideCover", "overrideDetails"] {
        if body.has(key) {
            out.insert(key.into(), body.b(key).into());
        }
    }
    out
}

pub async fn quick_match(req: Req) -> Res {
    let item = item_of(&req)?;
    json(find::quick_match(&item, &match_options(&req.body)).await?)
}

pub async fn batch_quick_match(req: Req) -> Res {
    req.need_admin()?;
    let items = items_by_ids(&req, &req.body["libraryItemIds"])?;
    if items.is_empty() {
        return code(400);
    }
    let options = match_options(req.body.g("options"));
    let user_id = req.user().id().to_string();
    crate::work::spawn(async move {
        let (mut updated, mut unmatched) = (0, 0);
        for item in &items {
            match find::quick_match(item, &options).await {
                Ok(result) => {
                    updated += result.b("updated") as i64;
                    unmatched += (!result.b("updated") && result.b("warning")) as i64;
                }
                Err(err) => error!("[LibraryItemController] Quick match of \"{}\" failed: {err:#}", item["media"].s("title")),
            }
        }
        socket::emit_user(&user_id, "batch_quickmatch_complete", json!({ "success": updated > 0, "updates": updated, "unmatched": unmatched }));
    });
    ok()
}

pub async fn batch_scan(req: Req) -> Res {
    req.need_admin()?;
    let items = items_by_ids(&req, &req.body["libraryItemIds"])?;
    if items.is_empty() {
        return code(400);
    }
    crate::work::spawn(async move {
        for item in items {
            if item.b("isFile") {
                warn!("[LibraryItemController] Re-scanning file library items not yet supported");
            } else if let Err(err) = scan::scan_item(item.s("id"), None).await {
                error!("[LibraryItemController] Scan of \"{}\" failed: {err:#}", item.s("path"));
            }
        }
    });
    ok()
}

pub async fn scan_one(req: Req) -> Res {
    req.need_admin()?;
    let item = item_of(&req)?;
    if item.b("isFile") {
        error!("[LibraryItemController] Re-scanning file library items not yet supported");
        return code(500);
    }
    json(json!({ "result": scan::scan_item(item.s("id"), None).await? }))
}

// A better copy of a book

pub async fn replacements(req: Req) -> Res {
    req.need_admin()?;
    let item = item_of(&req)?;
    if library::is_podcast(&item) {
        return fail(400, "Only books can be replaced");
    }
    json(json!({ "replacements": upgrade::possible_replacements(&item, req.q("q"))? }))
}

pub async fn replace(req: Req) -> Res {
    req.need_admin()?;
    let item = item_of(&req)?;
    let id = item.s("id");
    let wanted = req.body.s("libraryItemId");
    if wanted.is_empty() || wanted == id {
        return fail(400, "Invalid replacement");
    }
    if library::is_podcast(&item) || !item.b("isMissing") {
        return fail(400, "Only a missing book can be replaced");
    }
    let usable = |r: &Obj| r["libraryId"] == item["libraryId"] && !library::is_podcast(r) && !r.b("isMissing");
    if !db().get("libraryItems", wanted)?.is_some_and(|r| usable(&r)) {
        return fail(400, "Invalid replacement");
    }
    if playback::is_playing_now(wanted) {
        return fail(409, "The replacement is being played right now");
    }
    let _turn = crate::work::STEP.lock().await;
    let mut log = scan::ScanLog::new(item.s("relPath"));
    if !upgrade::replace(id, wanted, &mut log)? {
        return fail(400, "Invalid replacement");
    }
    scan::announce_new_people(item.s("libraryId"), &mut log)?;
    let item = library::load_item(id)?.context("The item is gone")?;
    info!("[LibraryItemController] User \"{}\" linked \"{}\" to \"{}\"", req.user().name(), item["media"].s("title"), item.s("path"));
    json(library::expanded_json(&item))
}

// Files

pub async fn metadata_object(req: Req) -> Res {
    req.need_admin()?;
    let item = item_of(&req)?;
    if item.b("isMissing") || library::is_podcast(&item) || library::used_files(&item["media"]).is_empty() {
        return code(400);
    }
    json(tools::tags_for_files(&item, library::used_files(&item["media"]).len()))
}

pub async fn ffprobe(req: Req) -> Res {
    req.need_admin()?;
    let item = item_of(&req)?;
    let media = &item["media"];
    let id = req.p("fileid");
    let file = media.arr("audioFiles").iter().find(|f| f.s("ino") == id).or_else(|| media.arr("podcastEpisodes").iter().map(|e| e.g("audioFile")).find(|f| f.s("ino") == id));
    let Some(file) = file else { return code(404) };
    match ffmpeg::probe_raw(path_of(file)).await {
        Ok(result) => json(result),
        Err(err) => json(json!({ "error": format!("{err:#}") })),
    }
}

pub async fn get_file(req: Req) -> Res {
    let item = item_of(&req)?;
    let path = path_of(file_of(&req, &item)?).to_string();
    send_file(&req, &path, audio_mime_type(extname(&path))).await
}

pub async fn delete_file(req: Req) -> Res {
    let item = item_of(&req)?;
    let id = req.p("fileid");
    let file = file_of(&req, &item)?;
    info!("[LibraryItemController] User \"{}\" requested file delete at \"{}\"", req.user().name(), path_of(file));
    files::remove(path_of(file));
    let rest = |list: &[Value]| -> Value { list.iter().filter(|f| f.s("ino") != id).cloned().collect() };
    let mut changes = obj(json!({ "libraryFiles": rest(item.arr("libraryFiles")) }));
    let media = &item["media"];
    if library::is_podcast(&item) {
        if let Some(episode) = media.arr("podcastEpisodes").iter().find(|e| e.g("audioFile").s("ino") == id) {
            podcasts::remove_episode_row(episode.s("id"))?;
        }
    } else {
        let audio = rest(media.arr("audioFiles"));
        let ebook = media.g("ebookFile");
        let ebook = if ebook.s("ino") == id && audio.as_array().map(Vec::len) == Some(media.arr("audioFiles").len()) { &Value::Null } else { ebook };
        if audio.as_array().is_some_and(|a| a.iter().all(|f| f.b("exclude"))) && ebook.is_null() {
            changes.insert("isMissing".into(), true.into());
        }
        db().update("books", item.s("mediaId"), obj(json!({ "audioFiles": audio, "ebookFile": ebook })))?;
    }
    db().update("libraryItems", item.s("id"), changes)?;
    socket::emit_item_id("item_updated", item.s("id"));
    ok()
}

pub async fn download_file(req: Req) -> Res {
    let item = item_of(&req)?;
    if !req.user().can_download() {
        return code(403);
    }
    let file = file_of(&req, &item)?;
    let path = path_of(file);
    info!("[LibraryItemController] User \"{}\" requested download for item \"{}\" file at \"{path}\"", req.user().name(), item["media"].s("title"));
    if !files::exists(path) {
        return text(404, "File not found");
    }
    let agent = req.header("user-agent");
    let apple = ["iPhone", "iPad", "iPod"].iter().any(|d| agent.contains(d));
    let kind = audio_mime_type(extname(path)).map(|k| if apple && k == "audio/mp4" { "audio/m4b" } else { k });
    Ok(attachment(send_file(&req, path, kind).await?, file["metadata"].s("filename")))
}

pub async fn download(req: Req) -> Res {
    let item = item_of(&req)?;
    if !req.user().can_download() {
        return code(403);
    }
    let path = item.s("path");
    let title = item["media"].s("title");
    info!("[LibraryItemController] User \"{}\" requested download for item \"{title}\" at \"{path}\"", req.user().name());
    if !files::exists(path) {
        return text(404, "File not found");
    }
    if item.b("isFile") {
        return Ok(attachment(send_file(&req, path, audio_mime_type(extname(path))).await?, util::basename(item.s("relPath"))));
    }
    Ok(attachment(content("application/zip", files::zip_folder(path)), &format!("{title}.zip")))
}

pub async fn get_ebook(req: Req) -> Res {
    let item = item_of(&req)?;
    let file = if req.p("fileid").is_empty() {
        item["media"].g("ebookFile")
    } else {
        let file = file_of(&req, &item)?;
        if !is_ebook(file) {
            return fail(400, "Invalid ebook file id");
        }
        file
    };
    if file.is_null() {
        return code(404);
    }
    if !files::exists(path_of(file)) {
        return text(404, "File not found");
    }
    send_file(&req, path_of(file), None).await
}

/// The e-book that is opened by the button "Read", and the others that only come with the book
pub async fn ebook_status(req: Req) -> Res {
    let item = item_of(&req)?;
    if library::is_podcast(&item) {
        return code(400);
    }
    let file = file_of(&req, &item)?;
    if !is_ebook(file) {
        return fail(400, "Invalid ebook file id");
    }
    let primary = file.b("isSupplementary").then(|| {
        let mut primary = library::library_file_json(file);
        primary["ebookFormat"] = format_of(&format!("x{}", file["metadata"].s("ext"))).into();
        if let Some(primary) = primary.as_object_mut() {
            primary.remove("isSupplementary");
            primary.remove("fileType");
        }
        primary
    });
    let primary_ino = primary.as_ref().map(|p| p.str("ino"));
    let list: Vec<Value> = item
        .arr("libraryFiles")
        .iter()
        .map(|f| {
            let mut f = f.clone();
            if is_ebook(&f) {
                f["isSupplementary"] = (Some(f.str("ino")) != primary_ino).into();
            }
            f
        })
        .collect();
    let missing = library::used_files(&item["media"]).is_empty() && primary.is_none();
    db().update("books", item.s("mediaId"), obj(json!({ "ebookFile": primary })))?;
    db().update("libraryItems", item.s("id"), obj(json!({ "libraryFiles": list, "isMissing": missing })))?;
    socket::emit_item_id("item_updated", item.s("id"));
    ok()
}

// Playing

pub async fn play(req: Req) -> Res {
    let item = item_of(&req)?;
    let media = &item["media"];
    let has_sound = if library::is_podcast(&item) { !media.arr("podcastEpisodes").is_empty() } else { !library::used_files(media).is_empty() };
    if !has_sound {
        error!("[LibraryItemController] startPlaybackSession cannot playback {}", item.s("id"));
        return code(404);
    }
    playback::start(&req, &item, None).await
}

pub async fn play_episode(req: Req) -> Res {
    let item = item_of(&req)?;
    if !library::is_podcast(&item) {
        return code(400);
    }
    let id = req.p("episodeId").to_string();
    if !item["media"].arr("podcastEpisodes").iter().any(|e| e.s("id") == id) {
        return code(404);
    }
    playback::start(&req, &item, Some(&id)).await
}
