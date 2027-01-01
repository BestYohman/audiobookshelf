//! /api/authors and /api/series
use crate::cfg::metadata_path;
use crate::db::db;
use crate::http::{code, json, ok, text, Fail, Req, Res};
use crate::json::{obj, same, Obj, J};
use crate::query::{self, Wanted};
use crate::util::{is_valid_asin, natural_cmp};
use crate::{covers, feeds, files, find, html, info, items, libraries, library, names, net, p, socket};
use anyhow::Result;
use base64::Engine;
use serde_json::{json, Value};

fn allowed(req: &Req, table: &str) -> Result<Obj, Fail> {
    let row = db().get(table, req.p("id"))?.filter(|r| req.user().can_see_library(r.s("libraryId"))).ok_or(Fail::Code(404))?;
    let may = match req.method.as_str() {
        "DELETE" => req.user().can_delete(),
        "PATCH" | "POST" => req.user().can_update(),
        _ => true,
    };
    if may { Ok(row) } else { Err(Fail::Code(403)) }
}

fn books_of(author_id: &str) -> Result<Vec<String>> {
    db().texts("SELECT li.id FROM bookAuthors ba JOIN libraryItems li ON li.mediaId = ba.bookId WHERE ba.authorId = ?", p![author_id])
}

fn emit_updated(id: &str) -> Result<Value> {
    let author = db().get("authors", id)?.unwrap_or_default();
    socket::emit_library("author_updated", library::author_json_with_count(&author)?, author.s("libraryId"));
    Ok(library::author_json(&author))
}

pub async fn one(req: Req) -> Res {
    let author = allowed(&req, "authors")?;
    let include = libraries::include_of(&req);
    let has = |what: &str| include.iter().any(|i| i == what);
    let mut out = library::author_json(&author);
    if has("items") {
        let filter = format!("authors.{}", base64::engine::general_purpose::STANDARD.encode(author.s("id")));
        let wanted = Wanted { filter: &filter, sort: "addedAt", desc: true, ..Default::default() };
        let (found, _) = query::books(author.s("libraryId"), req.user(), &wanted)?;
        let found = library::light_items_by_id(&found.iter().map(|i| i.str("id")).collect::<Vec<_>>())?;
        if has("series") {
            let mut all: Vec<Value> = vec![];
            for item in &found {
                for series in item["media"].arr("series") {
                    let mut book = Value::Object(library::minified(item));
                    let sequence = series.g("bookSeries").g("sequence").clone();
                    book["media"]["metadata"]["series"] = json!({ "id": series["id"], "name": series["name"], "nameIgnorePrefix": series.g("nameIgnorePrefix"), "sequence": sequence });
                    match all.iter_mut().find(|s| s["id"] == series["id"]) {
                        Some(known) => known["items"].as_array_mut().into_iter().for_each(|list| list.push(book.clone())),
                        None => all.push(json!({ "id": series["id"], "name": series["name"], "items": [book] })),
                    }
                }
            }
            for series in &mut all {
                if let Some(list) = series["items"].as_array_mut() {
                    let sequence = |b: &Value| b["media"]["metadata"]["series"].str("sequence");
                    // Books without a number come last
                    list.sort_by(|a, b| sequence(a).is_empty().cmp(&sequence(b).is_empty()).then_with(|| natural_cmp(&sequence(a), &sequence(b))));
                }
            }
            out["series"] = all.into();
        }
        out["libraryItems"] = found.iter().map(|i| Value::Object(library::minified(i))).collect();
    }
    json(out)
}

pub async fn update(req: Req) -> Res {
    let author = allowed(&req, "authors")?;
    let id = author.s("id");
    let mut set: Obj = req.fields().into_iter().filter(|(k, v)| ["name", "description", "asin"].contains(&k.as_str()) && (v.is_string() || v.is_null())).collect();
    if let Some(description) = set.opt("description").map(html::sanitize) {
        set.insert("description".into(), if description.is_empty() { Value::Null } else { description.into() });
    }
    if set.is_empty() {
        return text(400, "Invalid request payload. No valid keys found");
    }
    let new_name = set.get("name").filter(|n| **n != author["name"]).map(|n| n.as_str().unwrap_or("").to_string());
    if let Some(name) = &new_name {
        if let Some(other) = db().one("SELECT * FROM authors WHERE id != ? AND name = ? AND libraryId = ?", p![id, name, author.s("libraryId")])? {
            return merge(&author, &other);
        }
        set.insert("lastFirst".into(), names::last_first(name).into());
    } else if !author.b("lastFirst") {
        set.insert("lastFirst".into(), names::last_first(author.s("name")).into());
    }
    set.retain(|k, v| !same(author.g(k), v));
    let updated = !set.is_empty();
    let mut out = library::author_json(&author);
    if updated {
        db().update("authors", id, set)?;
        if new_name.is_some() {
            let books = books_of(id)?;
            for book in &books {
                items::save_metadata_file(book)?;
            }
            socket::emit_items("items_updated", &library::load_items_by_id(&books)?);
        }
        out = emit_updated(id)?;
    }
    json(json!({ "author": out, "updated": updated }))
}

/// The new name is the name of another author, so the two become one
fn merge(author: &Obj, other: &Obj) -> Res {
    let (id, other_id, library_id) = (author.s("id"), other.s("id"), author.s("libraryId"));
    info!("[AuthorController] Merging author \"{}\" with \"{}\"", author.s("name"), other.s("name"));
    let books = books_of(id)?;
    db().transaction(|| {
        db().exec("DELETE FROM bookAuthors WHERE authorId = ?1 AND bookId IN (SELECT bookId FROM bookAuthors WHERE authorId = ?2)", p![id, other_id])?;
        db().exec("UPDATE bookAuthors SET authorId = ? WHERE authorId = ?", p![other_id, id])?;
        db().delete("authors", id)
    })?;
    for book in &books {
        items::save_metadata_file(book)?;
    }
    if !books.is_empty() {
        socket::emit_items("items_updated", &library::load_items_by_id(&books)?);
    }
    socket::emit_library("author_removed", library::author_json(author), library_id);
    json(json!({ "author": emit_updated(other_id)?, "merged": true }))
}

pub async fn delete(req: Req) -> Res {
    let author = allowed(&req, "authors")?;
    let id = author.s("id");
    info!("[AuthorController] Removing author \"{}\"", author.s("name"));
    covers::purge_image(id);
    let books = books_of(id)?;
    db().transaction(|| {
        db().exec("DELETE FROM bookAuthors WHERE authorId = ?", p![id])?;
        db().delete("authors", id)
    })?;
    for book in &books {
        items::save_metadata_file(book)?;
    }
    socket::emit_library("author_removed", library::author_json(&author), author.s("libraryId"));
    ok()
}

/// Downloads the picture of an author. Returns its path.
pub async fn save_image(author_id: &str, url: &str) -> Result<String> {
    let folder = metadata_path(&["authors"]);
    std::fs::create_dir_all(&folder)?;
    let path = format!("{folder}/{author_id}.{}", if url.to_lowercase().ends_with(".png") { "png" } else { "jpg" });
    // The old picture stays if the new one can not be loaded
    let temp = format!("{path}.new");
    net::download_image(url, &temp).await.inspect_err(|err| crate::error!("[AuthorFinder] Download image file failed for \"{url}\": {err:#}"))?;
    std::fs::rename(&temp, &path)?;
    covers::purge_image(author_id);
    Ok(path)
}

pub async fn upload_image(req: Req) -> Res {
    let author = allowed(&req, "authors")?;
    if !req.user().can_upload() {
        return code(403);
    }
    let url = req.body.s("url");
    if url.is_empty() {
        return text(400, "Invalid request payload. 'url' not in request body");
    }
    if !url.starts_with("http:") && !url.starts_with("https:") {
        return text(400, format!("Invalid request payload. Invalid url \"{url}\""));
    }
    match save_image(author.s("id"), url).await {
        Ok(path) => {
            db().update("authors", author.s("id"), obj(json!({ "imagePath": path })))?;
            json(json!({ "author": emit_updated(author.s("id"))? }))
        }
        Err(err) => text(400, err.to_string()),
    }
}

pub async fn delete_image(req: Req) -> Res {
    let author = allowed(&req, "authors")?;
    let Some(path) = author.opt("imagePath") else { return text(400, "Author has no image path set") };
    info!("[AuthorController] Removing image for author \"{}\" at \"{path}\"", author.s("name"));
    covers::purge_image(author.s("id"));
    files::remove(path);
    db().update("authors", author.s("id"), obj(json!({ "imagePath": null })))?;
    json(json!({ "author": emit_updated(author.s("id"))? }))
}

pub async fn quick_match(req: Req) -> Res {
    let author = allowed(&req, "authors")?;
    let region = req.body.opt("region").unwrap_or("us");
    let asin = req.body.s("asin");
    let found = if is_valid_asin(&asin.to_uppercase()) { find::author_by_asin(asin, region).await } else { find::author_by_name(req.body.s("q"), region).await };
    let Some(found) = found else { return text(404, "Author not found") };
    let mut set = Obj::new();
    if found.b("asin") && found["asin"] != author["asin"] {
        set.insert("asin".into(), found["asin"].clone());
    }
    if let Some(url) = found.opt("image").filter(|_| !author.b("imagePath") || !set.is_empty()) {
        if let Ok(path) = save_image(author.s("id"), url).await {
            set.insert("imagePath".into(), path.into());
        }
    }
    if let Some(description) = found.opt("description").map(html::sanitize) {
        if author.s("description") != description {
            set.insert("description".into(), description.into());
        }
    }
    let updated = !set.is_empty();
    let mut out = library::author_json(&author);
    if updated {
        db().update("authors", author.s("id"), set)?;
        out = emit_updated(author.s("id"))?;
    }
    json(json!({ "updated": updated, "author": out }))
}

// Series

fn series_of(req: &Req) -> Result<(Obj, Vec<Obj>), Fail> {
    let series = allowed(req, "series")?;
    let may_see = query::allowed(req.user(), "b");
    let sql = format!(
        "SELECT li.id, li.mediaId FROM bookSeries bs JOIN books b ON b.id = bs.bookId JOIN libraryItems li ON li.mediaId = b.id WHERE bs.seriesId = ? AND {} ORDER BY CAST(bs.sequence AS FLOAT) ASC NULLS LAST",
        may_see.sql()
    );
    let mut params = p![series.s("id")];
    params.extend(may_see.params());
    let books = db().all(&sql, params)?;
    if books.is_empty() { Err(Fail::Code(404)) } else { Ok((series, books)) }
}

/// A series in the form for one user
pub fn series_json(req: &Req, series: &Obj, books: &[Obj]) -> Result<Value> {
    let include = libraries::include_of(req);
    let mut out = library::series_json(series);
    if include.iter().any(|i| i == "progress") {
        out["progress"] = libraries::series_progress(req.user().id(), books)?;
    }
    if include.iter().any(|i| i == "rssfeed") {
        out["rssFeed"] = feeds::minified_of(series.s("id"))?.unwrap_or_default();
    }
    Ok(out)
}

pub async fn one_series(req: Req) -> Res {
    let (series, books) = series_of(&req)?;
    json(series_json(&req, &series, &books)?)
}

pub async fn update_series(req: Req) -> Res {
    let (series, _) = series_of(&req)?;
    let id = series.s("id");
    let mut set: Obj = req.fields().into_iter().filter(|(k, v)| ["name", "description"].contains(&k.as_str()) && v.is_string()).collect();
    if set.is_empty() {
        return text(400, "No valid fields to update");
    }
    set.retain(|k, v| !same(series.g(k), v));
    if set.is_empty() {
        return json(library::series_json(&series));
    }
    if let Some(name) = set.opt("name") {
        let sort = crate::util::title_ignore_prefix(name);
        set.insert("nameIgnorePrefix".into(), sort.into());
    }
    db().update("series", id, set)?;
    let out = library::series_json(&db().get("series", id)?.unwrap_or_default());
    socket::emit_library("series_updated", out.clone(), series.s("libraryId"));
    json(out)
}
