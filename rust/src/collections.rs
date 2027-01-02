//! Collections of books, and playlists of books or episodes.
use crate::db::{db, list, marks};
use crate::http::{code, fail, json, ok, Fail, Req, Res};
use crate::json::{obj, Obj, J};
use crate::users::User;
use crate::{feeds, html, info, library, p, socket};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::HashSet;

fn base_json(row: &Obj) -> Value {
    json!({
        "id": row["id"], "libraryId": row.g("libraryId"), "name": row.g("name"), "description": row.g("description"), "lastUpdate": row.g("updatedAt"), "createdAt": row.g("createdAt")
    })
}

/// Items of a collection in their order
pub fn books_of(collection_id: &str) -> Result<Vec<Obj>> {
    let ids = db().texts("SELECT li.id FROM collectionBooks cb JOIN libraryItems li ON li.mediaId = cb.bookId WHERE cb.collectionId = ? ORDER BY cb.`order` ASC", p![collection_id])?;
    library::load_items_by_id(&ids)
}

/// A collection with its books. None if this user may see none of them.
fn expanded(collection: &Obj, user: &User, with_feed: bool) -> Result<Option<Value>> {
    let all = books_of(collection.s("id"))?;
    let visible: Vec<&Obj> = all
        .iter()
        .filter(|i| {
            let tags = i["media"].arr("tags");
            (tags.is_empty() || user.can_see_tags(tags)) && (user.can_see_explicit() || !i["media"].b("explicit"))
        })
        .collect();
    if visible.is_empty() && !all.is_empty() {
        return Ok(None);
    }
    let mut out = base_json(collection);
    out["books"] = visible.into_iter().map(library::expanded_json).collect();
    if with_feed {
        if let Some(feed) = feeds::of_entity(collection.s("id"))? {
            out["rssFeed"] = feeds::feed_json(&feed, &[]);
        }
    }
    Ok(Some(out))
}

pub fn all(user: &User, library_id: Option<&str>, include: &[String]) -> Result<Vec<Value>> {
    let rows = match library_id {
        Some(id) => db().all("SELECT * FROM collections WHERE libraryId = ? ORDER BY rowid", p![id])?,
        None => db().all("SELECT * FROM collections ORDER BY rowid", p![])?,
    };
    let with_feed = include.iter().any(|i| i == "rssfeed");
    let mut out = vec![];
    for row in rows.iter().filter(|r| user.can_see_library(r.s("libraryId"))) {
        out.extend(expanded(row, user, with_feed)?);
    }
    Ok(out)
}

fn collection_of(req: &Req) -> Result<Obj, Fail> {
    let user = req.user();
    let Some(collection) = db().get("collections", req.p("id"))?.filter(|c| user.can_see_library(c.s("libraryId"))) else { return fail(404, "Collection not found") };
    let allowed = match req.method.as_str() {
        "DELETE" if req.p("bookId").is_empty() => user.can_delete(),
        "GET" | "HEAD" => true,
        _ => user.can_update(),
    };
    if allowed { Ok(collection) } else { Err(Fail::Code(403)) }
}

/// Answers with the collection as it is now
fn answer(req: &Req, id: &str, event: Option<&str>) -> Res {
    let collection = db().get("collections", id)?.context("The collection is gone")?;
    let out = expanded(&collection, req.user(), false)?;
    if let (Some(event), Some(out)) = (event, &out) {
        socket::emit_user(req.user().id(), event, out.clone());
    }
    json(out)
}

fn texts(value: &Value) -> Vec<String> {
    value.as_array().into_iter().flatten().filter_map(|v| v.as_str()).filter(|v| !v.is_empty()).map(str::to_string).collect()
}

/// Ids of items => ids of their books, in the same order
fn media_of(ids: &[String], library_id: &str) -> Result<Vec<String>> {
    let mut params = list(ids);
    params.extend(p![library_id]);
    let rows = db().all(&format!("SELECT id, mediaId FROM libraryItems WHERE id IN ({}) AND libraryId = ? AND mediaType = 'book'", marks(ids.len())), params)?;
    Ok(ids.iter().filter_map(|id| rows.iter().find(|r| r.s("id") == id)).map(|r| r.str("mediaId")).collect())
}

fn append_books(collection_id: &str, book_ids: &[String]) -> Result<usize> {
    db().transaction(|| {
        let mut order = db().count("SELECT COUNT(*) FROM collectionBooks WHERE collectionId = ?", p![collection_id])?;
        let mut added = 0;
        for book in book_ids {
            if db().count("SELECT COUNT(*) FROM collectionBooks WHERE collectionId = ? AND bookId = ?", p![collection_id, book])? > 0 {
                continue;
            }
            order += 1;
            added += 1;
            db().insert("collectionBooks", obj(json!({ "collectionId": collection_id, "bookId": book, "order": order })))?;
        }
        Ok(added)
    })
}

/// Numbers the entries 1, 2, 3 in the given order. Returns if something changed.
fn renumber(table: &str, ids: &[String]) -> Result<bool> {
    let mut changed = 0;
    for (i, id) in ids.iter().enumerate() {
        changed += db().exec(&format!("UPDATE `{table}` SET `order` = ? WHERE id = ? AND `order` != ?"), p![i as i64 + 1, id, i as i64 + 1])?;
    }
    Ok(changed > 0)
}

pub async fn create(req: Req) -> Res {
    let user = req.user();
    if !user.can_update() {
        return code(403);
    }
    let name = html::strip_tags(req.body.s("name"));
    let library_id = req.body.s("libraryId");
    if name.is_empty() || library_id.is_empty() {
        return fail(400, "Invalid collection data");
    }
    if req.body.b("description") && !req.body["description"].is_string() {
        return fail(400, "Invalid collection description");
    }
    if !user.can_see_library(library_id) {
        return code(403);
    }
    let ids = texts(&req.body["books"]);
    if ids.is_empty() {
        return fail(400, "Invalid collection data. No books");
    }
    let books = media_of(&ids, library_id)?;
    if books.len() != ids.len() {
        return fail(400, "Invalid collection data. Invalid books");
    }
    let collection = db().insert("collections", obj(json!({ "libraryId": library_id, "name": name, "description": req.body.opt("description") })))?;
    append_books(collection.s("id"), &books)?;
    answer(&req, collection.s("id"), Some("collection_added"))
}

pub async fn find_all(req: Req) -> Res {
    json(json!({ "collections": all(req.user(), None, &[])? }))
}

pub async fn one(req: Req) -> Res {
    let collection = collection_of(&req)?;
    match expanded(&collection, req.user(), req.q("include").split(',').any(|i| i == "rssfeed"))? {
        Some(out) => json(out),
        None => code(404),
    }
}

pub async fn update(req: Req) -> Res {
    let collection = collection_of(&req)?;
    let id = collection.s("id");
    let mut changes = Obj::new();
    if let Some(description) = req.body.get("description").filter(|d| *d != collection.g("description")) {
        changes.insert("description".into(), description.clone());
    }
    if let Some(name) = req.body["name"].as_str().map(html::strip_tags).filter(|n| n != collection.s("name")) {
        changes.insert("name".into(), name.into());
    }
    let mut changed = !changes.is_empty();
    if changed {
        db().update("collections", id, changes)?;
    }
    let wanted = texts(&req.body["books"]);
    if !wanted.is_empty() {
        let mut rows = db().all("SELECT cb.id, li.id AS item FROM collectionBooks cb JOIN libraryItems li ON li.mediaId = cb.bookId WHERE cb.collectionId = ? ORDER BY cb.`order`", p![id])?;
        rows.sort_by_key(|r| wanted.iter().position(|w| w == r.s("item")).map_or(-1, |i| i as i64));
        if renumber("collectionBooks", &rows.iter().map(|r| r.str("id")).collect::<Vec<_>>())? {
            db().update("collections", id, Obj::new())?;
            changed = true;
        }
    }
    answer(&req, id, changed.then_some("collection_updated"))
}

pub async fn delete(req: Req) -> Res {
    let collection = collection_of(&req)?;
    if let Some(out) = expanded(&collection, req.user(), false)? {
        socket::emit_user(req.user().id(), "collection_removed", out);
    }
    feeds::close_of(collection.s("id"))?;
    db().delete("collections", collection.s("id"))?;
    ok()
}

pub async fn add_book(req: Req) -> Res {
    let collection = collection_of(&req)?;
    let Some(item) = db().get("libraryItems", req.body.s("id"))? else { return fail(404, "Book not found") };
    if item["libraryId"] != collection["libraryId"] {
        return fail(400, "Book in different library");
    }
    if append_books(collection.s("id"), &[item.str("mediaId")])? == 0 {
        return fail(400, "Book already in collection");
    }
    answer(&req, collection.s("id"), Some("collection_updated"))
}

fn remove_books(collection_id: &str, book_ids: &[String]) -> Result<bool> {
    db().transaction(|| {
        let mut params = p![collection_id];
        params.extend(list(book_ids));
        let removed = db().exec(&format!("DELETE FROM collectionBooks WHERE collectionId = ? AND bookId IN ({})", marks(book_ids.len())), params)?;
        let rest = db().texts("SELECT id FROM collectionBooks WHERE collectionId = ? ORDER BY `order`", p![collection_id])?;
        Ok(renumber("collectionBooks", &rest)? || removed > 0)
    })
}

pub async fn remove_book(req: Req) -> Res {
    let collection = collection_of(&req)?;
    let Some(item) = db().get("libraryItems", req.p("bookId"))? else { return code(404) };
    let changed = remove_books(collection.s("id"), &[item.str("mediaId")])?;
    answer(&req, collection.s("id"), changed.then_some("collection_updated"))
}

pub async fn add_batch(req: Req) -> Res {
    let collection = collection_of(&req)?;
    let ids = texts(&req.body["books"]);
    if ids.is_empty() {
        return fail(400, "Invalid request body");
    }
    let books = media_of(&ids, collection.s("libraryId"))?;
    if books.is_empty() {
        return fail(400, "Invalid request body. No valid books");
    }
    let changed = append_books(collection.s("id"), &books)? > 0;
    answer(&req, collection.s("id"), changed.then_some("collection_updated"))
}

pub async fn remove_batch(req: Req) -> Res {
    let collection = collection_of(&req)?;
    let ids = texts(&req.body["books"]);
    if ids.is_empty() {
        return fail(500, "Invalid request body");
    }
    let books = media_of(&ids, collection.s("libraryId"))?;
    let changed = remove_books(collection.s("id"), &books)?;
    answer(&req, collection.s("id"), changed.then_some("collection_updated"))
}

// Playlists

fn playlist_json(playlist: &Obj) -> Result<Value> {
    let mut out = base_json(playlist);
    out["userId"] = playlist.g("userId").clone();
    let mut items = vec![];
    for entry in db().all("SELECT * FROM playlistMediaItems WHERE playlistId = ? ORDER BY `order` ASC", p![playlist.s("id")])? {
        items.extend(entry_json(&entry)?);
    }
    out["items"] = items.into();
    Ok(out)
}

/// None if the book or episode is gone
fn entry_json(entry: &Obj) -> Result<Option<Value>> {
    let media_id = entry.s("mediaItemId");
    if entry.s("mediaItemType") == "book" {
        return Ok(library::load_one("li.mediaId = ?", p![media_id])?.map(|item| json!({ "libraryItemId": item["id"], "libraryItem": library::expanded_json(&item) })));
    }
    let Some(episode) = db().get("podcastEpisodes", media_id)? else { return Ok(None) };
    let Some(id) = db().texts("SELECT id FROM libraryItems WHERE mediaId = ?", p![episode.s("podcastId")])?.pop() else { return Ok(None) };
    let Some(item) = library::light_items_by_id(std::slice::from_ref(&id))?.pop() else { return Ok(None) };
    Ok(Some(json!({
        "episodeId": media_id, "episode": library::episode_expanded_json(&Value::Object(episode), &id), "libraryItemId": id, "libraryItem": library::minified(&item)
    })))
}

pub fn playlists_of(user_id: &str, library_id: Option<&str>) -> Result<Vec<Value>> {
    let mut rows = match library_id {
        Some(id) => db().all("SELECT * FROM playlists WHERE userId = ? AND libraryId = ?", p![user_id, id])?,
        None => db().all("SELECT * FROM playlists WHERE userId = ?", p![user_id])?,
    };
    rows.sort_by(|a, b| crate::util::natural_cmp(a.s("name"), b.s("name")));
    rows.iter().map(playlist_json).collect()
}

fn playlist_of(req: &Req) -> Result<Obj, Fail> {
    let Some(playlist) = db().get("playlists", req.p("id"))? else { return fail(404, "Playlist not found") };
    if playlist.s("userId") != req.user().id() {
        return Err(Fail::Code(403));
    }
    if !req.user().can_see_library(playlist.s("libraryId")) {
        return fail(404, "Playlist not found");
    }
    Ok(playlist)
}

struct Entry {
    media_id: String,
    kind: &'static str,
}

/// Books or episodes that are asked for in a request. `Err` has what is wrong.
fn entries(user: &User, items: &[Value], library_id: &str) -> Result<Result<Vec<Entry>, &'static str>> {
    let mut out = vec![];
    for item in items {
        let found = library::light_items_by_id(&[item.str("libraryItemId")])?.pop().filter(|found| found.s("libraryId") == library_id && user.can_see_item(found));
        let Some(found) = found else { return Ok(Err("Items not found")) };
        let podcast = found.s("mediaType") == "podcast";
        match item.opt("episodeId") {
            Some(episode) if podcast => {
                if db().count("SELECT COUNT(*) FROM podcastEpisodes WHERE id = ? AND podcastId = ?", p![episode, found.s("mediaId")])? == 0 {
                    return Ok(Err("Episode not found in library item"));
                }
                out.push(Entry { media_id: episode.to_string(), kind: "podcastEpisode" });
            }
            None if !podcast => out.push(Entry { media_id: found.str("mediaId"), kind: "book" }),
            _ => return Ok(Err("Invalid item to add for this library type")),
        }
    }
    Ok(Ok(out))
}

fn append_entries(playlist_id: &str, entries: &[Entry]) -> Result<usize> {
    db().transaction(|| {
        let mut order = db().count("SELECT COUNT(*) FROM playlistMediaItems WHERE playlistId = ?", p![playlist_id])?;
        let mut added = 0;
        for entry in entries {
            if db().count("SELECT COUNT(*) FROM playlistMediaItems WHERE playlistId = ? AND mediaItemId = ?", p![playlist_id, &entry.media_id])? > 0 {
                continue;
            }
            order += 1;
            added += 1;
            db().insert("playlistMediaItems", obj(json!({ "playlistId": playlist_id, "mediaItemId": entry.media_id, "mediaItemType": entry.kind, "order": order })))?;
        }
        Ok(added)
    })
}

fn valid_items(value: &Value) -> Option<&Vec<Value>> {
    value.as_array().filter(|items| items.iter().all(|i| i.opt("libraryItemId").is_some() && (!i.b("episodeId") || i["episodeId"].is_string())))
}

fn answer_playlist(id: &str, event: Option<&str>) -> Res {
    let playlist = db().get("playlists", id)?.context("The playlist is gone")?;
    let out = playlist_json(&playlist)?;
    if let Some(event) = event {
        socket::emit_user(playlist.s("userId"), event, out.clone());
    }
    json(out)
}

fn new_playlist(user_id: &str, library_id: &str, name: &str, description: &Value, entries: &[Entry]) -> Res {
    let playlist = db().insert("playlists", obj(json!({ "libraryId": library_id, "userId": user_id, "name": name, "description": description })))?;
    append_entries(playlist.s("id"), entries)?;
    answer_playlist(playlist.s("id"), Some("playlist_added"))
}

pub async fn create_playlist(req: Req) -> Res {
    let name = html::strip_tags(req.body.s("name"));
    let library_id = req.body.s("libraryId");
    if name.is_empty() || library_id.is_empty() {
        return fail(400, "Invalid playlist data");
    }
    if req.body.b("description") && !req.body["description"].is_string() {
        return fail(400, "Invalid playlist description");
    }
    if !req.user().can_see_library(library_id) {
        return code(403);
    }
    let none = vec![];
    let Some(items) = (if req.body.b("items") { valid_items(&req.body["items"]) } else { Some(&none) }) else { return fail(400, "Invalid playlist item") };
    match entries(req.user(), items, library_id)? {
        Ok(entries) => new_playlist(req.user().id(), library_id, &name, &req.body.opt("description").map_or(Value::Null, Value::from), &entries),
        Err(_) => fail(400, "Invalid playlist data. Invalid items"),
    }
}

pub async fn find_playlists(req: Req) -> Res {
    let lists: Vec<Value> = playlists_of(req.user().id(), None)?.into_iter().filter(|p| req.user().can_see_library(p.s("libraryId"))).collect();
    json(json!({ "playlists": lists }))
}

pub async fn one_playlist(req: Req) -> Res {
    json(playlist_json(&playlist_of(&req)?)?)
}

pub async fn update_playlist(req: Req) -> Res {
    let playlist = playlist_of(&req)?;
    let id = playlist.s("id");
    let body = &req.body;
    if body.b("libraryId") || body.b("userId") {
        return fail(400, "Invalid playlist data. Cannot update libraryId or userId");
    }
    for key in ["name", "description"] {
        if body.b(key) && !body[key].is_string() {
            return fail(400, format!("Invalid playlist {key}"));
        }
    }
    if body.b("items") && valid_items(&body["items"]).is_none() {
        return fail(400, "Invalid playlist items");
    }
    let mut changes = Obj::new();
    let name = html::strip_tags(body.s("name"));
    if !name.is_empty() && name != playlist.s("name") {
        changes.insert("name".into(), name.into());
    }
    if let Some(description) = body.opt("description").filter(|d| *d != playlist.s("description")) {
        changes.insert("description".into(), description.into());
    }
    let mut changed = !changes.is_empty();
    if changed {
        db().update("playlists", id, changes)?;
    }
    if let Some(items) = body["items"].as_array().filter(|i| !i.is_empty()) {
        let Ok(wanted) = entries(req.user(), items, playlist.s("libraryId"))? else { return fail(400, "Invalid playlist items. Items not found") };
        let mut rows = db().all("SELECT id, mediaItemId FROM playlistMediaItems WHERE playlistId = ? ORDER BY `order`", p![id])?;
        if rows.len() != wanted.len() {
            return fail(400, "Invalid playlist items. Length mismatch");
        }
        rows.sort_by_key(|r| wanted.iter().position(|w| w.media_id == r.s("mediaItemId")).map_or(-1, |i| i as i64));
        changed |= renumber("playlistMediaItems", &rows.iter().map(|r| r.str("id")).collect::<Vec<_>>())?;
    }
    answer_playlist(id, changed.then_some("playlist_updated"))
}

fn remove_playlist(playlist: &Obj) -> Result<()> {
    let out = playlist_json(playlist)?;
    db().delete("playlists", playlist.s("id"))?;
    socket::emit_user(playlist.s("userId"), "playlist_removed", out);
    Ok(())
}

pub async fn delete_playlist(req: Req) -> Res {
    remove_playlist(&playlist_of(&req)?)?;
    ok()
}

pub async fn add_item(req: Req) -> Res {
    let playlist = playlist_of(&req)?;
    if !req.body.b("libraryItemId") {
        return fail(400, "Request body has no libraryItemId");
    }
    match entries(req.user(), std::slice::from_ref(&req.body), playlist.s("libraryId"))? {
        Err(message) => fail(400, if message == "Items not found" { "Library item not found" } else { message }),
        Ok(entries) if append_entries(playlist.s("id"), &entries)? == 0 => fail(400, "Item already in playlist"),
        Ok(_) => answer_playlist(playlist.s("id"), Some("playlist_updated")),
    }
}

/// Takes entries out of a playlist. An empty playlist is removed.
fn take_out(playlist: &Obj, entry_ids: &[String]) -> Res {
    let id = playlist.s("id");
    db().transaction(|| {
        for entry in entry_ids {
            db().delete("playlistMediaItems", entry)?;
        }
        renumber("playlistMediaItems", &db().texts("SELECT id FROM playlistMediaItems WHERE playlistId = ? ORDER BY `order`", p![id])?)
    })?;
    if entry_ids.is_empty() {
        return answer_playlist(id, None);
    }
    if db().count("SELECT COUNT(*) FROM playlistMediaItems WHERE playlistId = ?", p![id])? == 0 {
        info!("[PlaylistController] Playlist \"{}\" has no more items - removing it", playlist.s("name"));
        let out = playlist_json(playlist)?;
        remove_playlist(playlist)?;
        return json(out);
    }
    answer_playlist(id, Some("playlist_updated"))
}

fn entry_of(playlist_id: &str, item_id: &str, episode_id: &str) -> Result<Option<String>> {
    Ok(if episode_id.is_empty() {
        db().texts("SELECT pm.id FROM playlistMediaItems pm JOIN libraryItems li ON li.mediaId = pm.mediaItemId WHERE pm.playlistId = ? AND li.id = ?", p![playlist_id, item_id])?
    } else {
        db().texts("SELECT id FROM playlistMediaItems WHERE playlistId = ? AND mediaItemId = ?", p![playlist_id, episode_id])?
    }
    .pop())
}

pub async fn remove_item(req: Req) -> Res {
    let playlist = playlist_of(&req)?;
    match entry_of(playlist.s("id"), req.p("libraryItemId"), req.p("episodeId"))? {
        Some(entry) => take_out(&playlist, &[entry]),
        None => fail(404, "Media item not found in playlist"),
    }
}

pub async fn add_items(req: Req) -> Res {
    let playlist = playlist_of(&req)?;
    let Some(items) = valid_items(&req.body["items"]).filter(|i| !i.is_empty()) else { return fail(400, "Invalid request body items") };
    match entries(req.user(), items, playlist.s("libraryId"))? {
        Err(message) => fail(400, if message == "Items not found" { "Invalid request body items" } else { message }),
        Ok(entries) => {
            let added = append_entries(playlist.s("id"), &entries)?;
            answer_playlist(playlist.s("id"), (added > 0).then_some("playlist_updated"))
        }
    }
}

pub async fn remove_items(req: Req) -> Res {
    let playlist = playlist_of(&req)?;
    let Some(items) = valid_items(&req.body["items"]).filter(|i| !i.is_empty()) else { return fail(400, "Invalid request body items") };
    let mut found = vec![];
    for item in items {
        found.extend(entry_of(playlist.s("id"), item.s("libraryItemId"), item.s("episodeId"))?);
    }
    take_out(&playlist, &found)
}

pub async fn playlist_from_collection(req: Req) -> Res {
    let Some(collection) = db().get("collections", req.p("collectionId"))?.filter(|c| req.user().can_see_library(c.s("libraryId"))) else { return fail(404, "Collection not found") };
    let Some(shown) = expanded(&collection, req.user(), false)? else { return fail(404, "Collection not found") };
    let entries: Vec<Entry> = shown.arr("books").iter().map(|b| Entry { media_id: b["media"].str("id"), kind: "book" }).collect();
    if entries.is_empty() {
        return fail(400, "Collection has no books");
    }
    new_playlist(req.user().id(), collection.s("libraryId"), collection.s("name"), collection.g("description"), &entries)
}

/// Books and episodes that are removed from the library disappear from all playlists
pub fn forget_media(media_ids: &[String]) -> Result<()> {
    if media_ids.is_empty() {
        return Ok(());
    }
    let sql = format!("SELECT DISTINCT p.* FROM playlists p JOIN playlistMediaItems pm ON pm.playlistId = p.id WHERE pm.mediaItemId IN ({})", marks(media_ids.len()));
    let gone: HashSet<&str> = media_ids.iter().map(String::as_str).collect();
    for playlist in db().all(&sql, list(media_ids))? {
        let entries = db().all("SELECT id, mediaItemId FROM playlistMediaItems WHERE playlistId = ?", p![playlist.s("id")])?;
        let ids: Vec<String> = entries.iter().filter(|e| gone.contains(e.s("mediaItemId"))).map(|e| e.str("id")).collect();
        let _ = take_out(&playlist, &ids);
    }
    Ok(())
}
