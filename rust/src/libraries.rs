//! Libraries and everything that is listed in them.
use crate::db::db;
use crate::http::{attachment, code, content, fail, json, json_text, ok, text, Fail, Req, Res};
use crate::json::{obj, to_f64, Obj, J};
use crate::query::{self, Wanted};
use crate::util::{self, decode_filter, natural_cmp};
use crate::{collections, cron, error, files, find, info, items, library, p, podcasts, scan, settings, socket, watch};
use anyhow::{Context, Result};
use serde_json::{json, Value};

pub fn default_settings(media_type: &str) -> Obj {
    obj(if media_type == "podcast" {
        json!({ "coverAspectRatio": 1, "disableWatcher": false, "autoScanCronExpression": null, "podcastSearchRegion": "us", "markAsFinishedPercentComplete": null, "markAsFinishedTimeRemaining": 10 })
    } else {
        json!({
            "coverAspectRatio": 1, "disableWatcher": false, "autoScanCronExpression": null, "relinkReplacedBooks": true, "skipMatchingMediaWithAsin": false, "skipMatchingMediaWithIsbn": false,
            "audiobooksOnly": false, "epubsAllowScriptedContent": false, "hideSingleBookSeries": false, "onlyShowLaterBooksInContinueSeries": false,
            "metadataPrecedence": ["folderStructure", "audioMetatags", "nfoFile", "txtFiles", "opfFile", "absMetadata"], "markAsFinishedPercentComplete": null, "markAsFinishedTimeRemaining": 10
        })
    })
}

/// A library is its row with "folders"
fn with_folders(mut library: Obj) -> Result<Obj> {
    let folders = db().all("SELECT * FROM libraryFolders WHERE libraryId = ?", p![library.s("id")])?;
    library.insert("folders".into(), folders.into_iter().map(Value::Object).collect());
    if !library["settings"].is_object() {
        library["settings"] = default_settings(library.s("mediaType")).into();
    }
    Ok(library)
}

pub fn all() -> Result<Vec<Obj>> {
    db().all("SELECT * FROM libraries ORDER BY displayOrder ASC", p![])?.into_iter().map(with_folders).collect()
}

pub fn get(id: &str) -> Result<Option<Obj>> {
    db().get("libraries", id)?.map(with_folders).transpose()
}

pub fn is_podcast(library: &Obj) -> bool {
    library.s("mediaType") == "podcast"
}

pub fn library_json(library: &Obj) -> Value {
    let folders: Vec<Value> = library.arr("folders").iter().map(|f| json!({ "id": f["id"], "fullPath": f.g("path"), "libraryId": f.g("libraryId"), "addedAt": f.g("createdAt") })).collect();
    json!({
        "id": library["id"], "name": library.g("name"), "folders": folders, "displayOrder": library.g("displayOrder"), "icon": library.g("icon"), "mediaType": library.g("mediaType"),
        "provider": library.g("provider"), "settings": library.g("settings"), "lastScan": library.g("lastScan"), "lastScanVersion": library.g("lastScanVersion"),
        "createdAt": library.g("createdAt"), "lastUpdate": library.g("updatedAt")
    })
}

/// The library of the address, if this user may see it
fn library_of(req: &Req) -> Result<Obj, Fail> {
    if !req.user().can_see_library(req.p("id")) {
        return Err(Fail::Code(403));
    }
    let Some(library) = get(req.p("id"))? else { return fail(404, "Library not found") };
    for key in ["limit", "page"] {
        let value = req.q(key).trim();
        if value.parse::<f64>().is_ok_and(|v| v < 0.0 || v.fract() != 0.0) {
            return fail(400, format!("Invalid request. {key} must be a positive integer"));
        }
    }
    Ok(library)
}

pub fn include_of(req: &Req) -> Vec<String> {
    req.q("include").split(',').map(|v| v.trim().to_lowercase()).filter(|v| !v.is_empty()).collect()
}

/// Checks one setting of a request. None: leave it as it is.
fn check_setting(key: &str, value: &Value, default: &Value, creating: bool) -> Result<Option<Value>, String> {
    let number = || to_f64(value).filter(|_| !value.is_boolean());
    match key {
        "metadataPrecedence" if !value.is_array() => Err("Invalid request. Settings \"metadataPrecedence\" must be an array".into()),
        "metadataPrecedence" => Ok(Some(value.clone())),
        "autoScanCronExpression" | "podcastSearchRegion" => match value {
            Value::String(s) if !(creating && s.is_empty()) => Ok(Some(value.clone())),
            Value::Null if !creating => Ok(Some(Value::Null)),
            _ if creating && !crate::json::truthy(value) => Ok(None),
            _ => Err(format!("Invalid request. Settings \"{key}\" must be a string")),
        },
        "markAsFinishedPercentComplete" | "markAsFinishedTimeRemaining" => {
            if value.is_null() {
                return Ok(Some(Value::Null));
            }
            let Some(number) = number().or((value == "").then_some(0.0)) else { return Err(format!("Invalid request. Setting \"{key}\" must be a number")) };
            if key == "markAsFinishedPercentComplete" && !(0.0..=100.0).contains(&number) {
                return Err(format!("Invalid request. Setting \"{key}\" must be between 0 and 100"));
            }
            if number < 0.0 {
                return Err(format!("Invalid request. Setting \"{key}\" must be greater than or equal to 0"));
            }
            Ok(Some(crate::json::num(number)))
        }
        _ => {
            let kind = |v: &Value| match v {
                Value::Bool(_) => "boolean",
                Value::Number(_) => "number",
                Value::String(_) => "string",
                _ => "object",
            };
            if kind(value) != kind(default) {
                return Err(format!("Invalid request. Setting \"{key}\" must be of type {}", kind(default)));
            }
            Ok(Some(value.clone()))
        }
    }
}

fn check_provider(provider: &str) -> Result<(), Fail> {
    if provider.starts_with("custom-") && !crate::custom_providers::exists(provider)? {
        return fail(400, "Invalid request. Custom metadata provider does not exist");
    }
    Ok(())
}

fn folder_path(folder: &Value) -> Option<String> {
    let path = folder.opt("fullPath").or(folder.opt("path"))?;
    let path = std::path::absolute(path).ok()?;
    let path = util::posix(&path);
    let trimmed = path.trim_end_matches('/');
    // A drive or the root keeps its slash
    Some(if trimmed.is_empty() || trimmed.ends_with(':') { path } else { trimmed.to_string() })
}

fn send_changed(event: &str, library: &Obj) {
    socket::emit_library(event, library_json(library), library.s("id"));
}

pub async fn create(req: Req) -> Res {
    req.need_admin()?;
    let body = &req.body;
    if body.opt("name").is_none() {
        return fail(400, "Invalid request. Name must be a string");
    }
    let folders: Option<Vec<String>> = body["folders"].as_array().map(|f| f.iter().map(folder_path).collect()).unwrap_or_default();
    let Some(folders) = folders else { return fail(400, "Invalid request. Folders must be a non-empty array of objects with path string") };
    for field in ["mediaType", "icon", "provider"] {
        if body.b(field) && !body[field].is_string() {
            return fail(400, format!("Invalid request. {field} must be a string"));
        }
    }
    if body.b("settings") && !body["settings"].is_object() {
        return fail(400, "Invalid request. Settings must be an object");
    }
    let media_type = body.opt("mediaType").unwrap_or("book");
    let mut settings = default_settings(media_type);
    for (key, value) in body["settings"].as_object().into_iter().flatten() {
        if let Some(default) = settings.get(key).cloned() {
            match check_setting(key, value, &default, true) {
                Ok(Some(value)) => settings[key] = value,
                Ok(None) => {}
                Err(message) => return fail(400, message),
            }
        }
    }
    let provider = body.opt("provider").unwrap_or("google");
    check_provider(provider)?;
    for path in &folders {
        if let Err(err) = std::fs::create_dir_all(path) {
            error!("[LibraryController] Failed to ensure folder dir \"{path}\": {err}");
            return fail(400, format!("Invalid request. Invalid folder directory \"{path}\""));
        }
    }
    let order = db().count("SELECT MAX(displayOrder) FROM libraries", p![])? + 1;
    let library = db().transaction(|| {
        let row = json!({ "name": body["name"], "provider": provider, "mediaType": media_type, "icon": body.opt("icon").unwrap_or("database"), "settings": settings, "displayOrder": order });
        let library = db().insert("libraries", obj(row))?;
        for path in &folders {
            db().insert("libraryFolders", obj(json!({ "path": path, "libraryId": library["id"] })))?;
        }
        with_folders(library)
    })?;
    send_changed("library_added", &library);
    watch::restart();
    cron::restart();
    json(library_json(&library))
}

pub async fn list(req: Req) -> Res {
    let with_stats = req.q("include").split(',').any(|i| i == "stats");
    let mut out = vec![];
    for library in all()?.iter().filter(|l| req.user().can_see_library(l.s("id"))) {
        let mut one = library_json(library);
        if with_stats {
            one["stats"] = query::library_stats(library)?.into();
        }
        out.push(one);
    }
    json(json!({ "libraries": out }))
}

pub async fn one(req: Req) -> Res {
    let library = library_of(&req)?;
    if req.q("include").split(',').any(|i| i == "filterdata") {
        let filters = query::filter_data(&library)?;
        let playlists = db().count("SELECT COUNT(*) FROM playlists WHERE userId = ? AND libraryId = ?", p![req.user().id(), library.s("id")])?;
        let text = format!(r#"{{"issues":{},"filterdata":{},"numUserPlaylists":{playlists},"library":{}}}"#, filters.issues, filters.json, library_json(&library));
        return json_text(text);
    }
    json(library_json(&library))
}

/// Removes items with everything that belongs to them, and authors and series that are empty then
fn remove_items(library: &Obj, filter: &str, params: Vec<rusqlite::types::Value>) -> Result<usize> {
    let rows = db().all(&format!("SELECT id, mediaId, mediaType FROM libraryItems WHERE {filter}"), params)?;
    let (mut authors, mut series) = (vec![], vec![]);
    for row in &rows {
        let media_id = row.s("mediaId");
        let media_ids = if row.s("mediaType") == "podcast" {
            db().texts("SELECT id FROM podcastEpisodes WHERE podcastId = ?", p![media_id])?
        } else {
            authors.extend(db().texts("SELECT authorId FROM bookAuthors WHERE bookId = ?", p![media_id])?);
            series.extend(db().texts("SELECT seriesId FROM bookSeries WHERE bookId = ?", p![media_id])?);
            vec![media_id.to_string()]
        };
        info!("[LibraryController] Removing library item \"{}\" from library \"{}\"", row.s("id"), library.s("name"));
        items::remove_item(row.s("id"), &media_ids, library.s("id"))?;
    }
    items::remove_empty_authors(&authors)?;
    items::remove_empty_series(&series)?;
    Ok(rows.len())
}

pub async fn update(req: Req) -> Res {
    req.need_admin()?;
    let library = library_of(&req)?;
    let id = library.s("id");
    let body = &req.body;
    let mut changes = Obj::new();
    for key in ["name", "provider", "mediaType", "icon"] {
        if !body.b(key) {
            continue;
        }
        if !body[key].is_string() {
            return fail(400, format!("Invalid request. {key} must be a string"));
        }
        changes.insert(key.into(), body[key].clone());
    }
    if body.has("displayOrder") {
        let Some(order) = to_f64(&body["displayOrder"]) else { return fail(400, "Invalid request. displayOrder must be a number") };
        changes.insert("displayOrder".into(), crate::json::num(order));
    }
    check_provider(body.s("provider"))?;
    let defaults = default_settings(library.s("mediaType"));
    let mut settings = library["settings"].as_object().cloned().unwrap_or_default();
    for (key, value) in &defaults {
        settings.entry(key.clone()).or_insert_with(|| value.clone());
    }
    for (key, value) in body["settings"].as_object().into_iter().flatten() {
        if let Some(default) = defaults.get(key) {
            match check_setting(key, value, default, false) {
                Ok(Some(value)) => settings[key] = value,
                Ok(None) => {}
                Err(message) => return fail(400, message),
            }
        }
    }
    changes.insert("settings".into(), settings.into());

    let mut folders_changed = false;
    if let Some(folders) = body["folders"].as_array() {
        let mut kept = vec![];
        for folder in folders {
            if let Some(id) = folder.opt("id") {
                kept.push(id.to_string());
                continue;
            }
            let Some(path) = folder_path(folder) else { return fail(400, "Invalid folder directory") };
            if let Err(err) = std::fs::create_dir_all(&path) {
                error!("[LibraryController] Failed to ensure folder dir \"{path}\": {err}");
                return fail(400, format!("Invalid folder directory \"{path}\""));
            }
            let folder = db().insert("libraryFolders", obj(json!({ "path": path, "libraryId": id })))?;
            info!("[LibraryController] Created folder \"{path}\" for library \"{}\"", library.s("name"));
            kept.push(folder.str("id"));
            folders_changed = true;
        }
        for folder in library.arr("folders").iter().filter(|f| !kept.iter().any(|id| id == f.s("id"))) {
            let count = remove_items(&library, "libraryFolderId = ?", p![folder.s("id")])?;
            info!("[LibraryController] Removed folder \"{}\" from library \"{}\" with {count} library items", folder.s("path"), library.s("name"));
            db().delete("libraryFolders", folder.s("id"))?;
            folders_changed = true;
        }
    }
    changes.retain(|key, value| !crate::json::same(library.g(key), value));
    if !changes.is_empty() {
        db().update("libraries", id, changes.clone())?;
    }
    let updated = get(id)?.context("The library is gone")?;
    if !changes.is_empty() || folders_changed {
        watch::restart();
        cron::restart();
        send_changed("library_updated", &updated);
    }
    json(library_json(&updated))
}

pub async fn delete(req: Req) -> Res {
    req.need_admin()?;
    let library = library_of(&req)?;
    let id = library.s("id");
    db().exec("DELETE FROM collections WHERE libraryId = ?", p![id])?;
    let count = remove_items(&library, "libraryId = ?", p![id])?;
    info!("[LibraryController] Removed {count} library items in library \"{}\"", library.s("name"));
    db().exec("UPDATE playbackSessions SET libraryId = NULL WHERE libraryId = ?", p![id])?;
    // Before the row is gone, so that it is known who may see it
    socket::emit_library("library_removed", library_json(&library), id);
    db().delete("libraries", id)?;
    for (i, other) in db().texts("SELECT id FROM libraries ORDER BY displayOrder ASC", p![])?.iter().enumerate() {
        db().exec("UPDATE libraries SET displayOrder = ? WHERE id = ? AND displayOrder != ?", p![i as i64 + 1, other, i as i64 + 1])?;
    }
    watch::restart();
    cron::restart();
    json(library_json(&library))
}

pub async fn reorder(req: Req) -> Res {
    req.need_admin()?;
    let Some(order) = req.body.as_array().filter(|o| o.iter().all(|o| o["id"].is_string() && o["newOrder"].is_number())) else {
        return fail(400, "Invalid request. Request body must be an array of objects");
    };
    for entry in order {
        if !db().exists("libraries", entry.s("id"))? {
            return fail(400, format!("Library not found with id {}", entry.s("id")));
        }
        db().exec("UPDATE libraries SET displayOrder = ? WHERE id = ?", p![entry.i("newOrder"), entry.s("id")])?;
    }
    json(json!({ "libraries": all()?.iter().map(library_json).collect::<Vec<_>>() }))
}

// Lists

/// What every list of a library answers with
fn list_answer(req: &Req, include: &[String]) -> Value {
    let mut out = json!({
        "results": [], "total": 0, "limit": req.number("limit").unwrap_or(0), "page": req.number("page").unwrap_or(0), "sortDesc": req.flag("desc"), "minified": req.flag("minified"),
        "include": include.join(",")
    });
    for (key, name) in [("sortBy", "sort"), ("filterBy", "filter")] {
        if let Some(value) = req.query.get(name) {
            out[key] = value.as_str().into();
        }
    }
    out
}

pub async fn items(req: Req) -> Res {
    let library = library_of(&req)?;
    let include = include_of(&req);
    let mut out = list_answer(&req, &include);
    let collapse = req.flag("collapseseries");
    let (limit, offset) = (out.i("limit"), out.i("limit") * out.i("page"));
    out["mediaType"] = library["mediaType"].clone();
    out["collapseseries"] = collapse.into();
    out["offset"] = offset.into();
    let (group, value) = query::split_filter(req.q("filter"));
    if group == "series" && value != "no-series" && collapse {
        let results = collapse_subseries(&req, &library, &value, &mut out)?;
        out["results"] = results.into();
        return json(out);
    }
    let wanted = Wanted { filter: req.q("filter"), sort: req.q("sort"), desc: req.flag("desc"), limit, offset, collapse, include, home: false };
    let (results, total) = if is_podcast(&library) { query::podcasts(library.s("id"), req.user(), &wanted)? } else { query::books(library.s("id"), req.user(), &wanted)? };
    out["results"] = results.into();
    out["total"] = total.into();
    json(out)
}

/// The books of a series, where books that belong to another series too are shown as that series
fn collapse_subseries(req: &Req, library: &Obj, series_id: &str, out: &mut Value) -> Result<Vec<Value>> {
    let ids = db().texts("SELECT li.id FROM bookSeries bs JOIN libraryItems li ON li.mediaId = bs.bookId WHERE bs.seriesId = ? ORDER BY bs.rowid", p![series_id])?;
    let all: Vec<Obj> = library::light_items_by_id(&ids)?.into_iter().filter(|i| req.user().can_see_item(i)).collect();
    let series_of = |item: &Obj| item["media"].arr("series").to_vec();
    let sequence_in = |item: &Obj, id: &str| series_of(item).iter().find(|s| s["id"] == *id).map(|s| s.g("bookSeries").str("sequence")).unwrap_or_default();

    struct Group {
        series: Value,
        /// Index in `all`
        books: Vec<usize>,
    }
    let mut groups: Vec<Group> = vec![];
    for (i, item) in all.iter().enumerate() {
        for series in series_of(item).into_iter().filter(|s| s["id"] != *series_id) {
            match groups.iter_mut().find(|g| g.series["id"] == series["id"]) {
                Some(group) => group.books.push(i),
                None => groups.push(Group { series, books: vec![i] }),
            }
        }
    }
    if library["settings"].b("hideSingleBookSeries") {
        groups.retain(|g| g.books.len() > 1);
    }
    for group in &mut groups {
        let id = group.series.str("id");
        group.books.sort_by(|a, b| natural_cmp(&sequence_in(&all[*a], &id), &sequence_in(&all[*b], &id)));
    }
    let mut shown: Vec<(usize, Option<usize>)> = vec![];
    for i in 0..all.len() {
        shown.extend(groups.iter().enumerate().filter(|(_, g)| g.books[0] == i).map(|(g, _)| (i, Some(g))));
        if !groups.iter().any(|g| g.books.contains(&i)) {
            shown.push((i, None));
        }
    }
    // One entry for everything would say nothing
    if shown.len() == 1 && shown[0].1.is_some() {
        shown = (0..all.len()).map(|i| (i, None)).collect();
        out["total"] = ids.len().into();
    } else {
        out["total"] = shown.len().into();
    }

    let ignore_prefix = settings::server().b("sortingIgnorePrefix");
    let series_name = |g: Option<usize>| g.map(|g| if ignore_prefix { util::title_prefix_at_end(groups[g].series.s("name")) } else { groups[g].series.str("name") });
    let title = |(i, g): (usize, Option<usize>)| series_name(g).unwrap_or_else(|| all[i]["media"].str(if ignore_prefix { "titleIgnorePrefix" } else { "title" }));
    let sort = out.str("sortBy");
    let desc = out.b("sortDesc");
    let known = ["addedAt", "size", "birthtimeMs", "mtimeMs", "media.duration", "media.metadata.publishedYear", "media.metadata.authorName", "media.metadata.authorNameLF", "media.metadata.title"];
    let value = |i: usize| -> String {
        let media = &all[i]["media"];
        match sort.as_str() {
            "addedAt" => all[i].i("createdAt").to_string(),
            "size" => all[i].i("size").to_string(),
            "birthtimeMs" => all[i].i("birthtime").to_string(),
            "mtimeMs" => all[i].i("mtime").to_string(),
            "media.duration" => media.f("duration").to_string(),
            "media.metadata.publishedYear" => media.str("publishedYear"),
            "media.metadata.authorName" => library::author_names(media),
            _ => library::author_names_last_first(media),
        }
    };
    shown.sort_by(|a, b| {
        let direction = |o: std::cmp::Ordering| if desc { o.reverse() } else { o };
        if sort == "media.metadata.title" {
            direction(natural_cmp(&title(*a), &title(*b)))
        } else if known.contains(&sort.as_str()) {
            natural_cmp(&series_name(a.1).unwrap_or_default(), &series_name(b.1).unwrap_or_default()).then_with(|| direction(natural_cmp(&value(a.0), &value(b.0))))
        } else {
            direction(natural_cmp(&sequence_in(&all[a.0], series_id), &sequence_in(&all[b.0], series_id))).then_with(|| direction(natural_cmp(&title(*a), &title(*b))))
        }
    });
    let limit = out.i("limit") as usize;
    if limit > 0 {
        shown = shown.into_iter().skip(out.i("page") as usize * limit).take(limit).collect();
    }
    let mut results = vec![];
    for (i, group) in shown {
        let item = &all[i];
        let mut one = library::minified(item);
        if let Some(series) = series_of(item).iter().find(|s| s["id"] == *series_id) {
            one["media"]["metadata"]["series"] = json!({ "id": series["id"], "name": series["name"], "sequence": series.g("bookSeries").g("sequence") });
        }
        if let Some(group) = group.map(|g| &groups[g]) {
            let mut sequences: Vec<String> = group.books.iter().map(|i| sequence_in(&all[*i], series_id)).filter(|s| !s.is_empty()).collect();
            sequences.sort_by(|a, b| natural_cmp(a, b));
            one.insert(
                "collapsedSeries".into(),
                json!({
                    "id": group.series["id"], "name": group.series["name"], "nameIgnorePrefix": util::title_prefix_at_end(group.series.s("name")),
                    "libraryItemIds": group.books.iter().map(|i| all[*i]["id"].clone()).collect::<Vec<_>>(), "numBooks": group.books.len(), "seriesSequenceList": ranges(&sequences)
                }),
            );
        }
        results.push(Value::Object(one));
    }
    Ok(results)
}

/// "1", "2", "3", "5" => "1-3, 5"
fn ranges(sequences: &[String]) -> String {
    let mut out: Vec<(String, String, Option<f64>)> = vec![];
    for sequence in sequences {
        let number = sequence.parse::<f64>().ok().filter(|_| sequence.chars().all(|c| c.is_ascii_digit() || c == '.'));
        let shown = number.map_or_else(|| sequence.clone(), |n| n.to_string());
        match (out.last_mut(), number) {
            (Some((_, end, Some(last))), Some(number)) if *last + 1.0 == number => {
                *end = shown;
                *last = number;
            }
            _ => out.push((shown.clone(), shown, number)),
        }
    }
    out.into_iter().map(|(start, end, _)| if start == end { start } else { format!("{start}-{end}") }).collect::<Vec<_>>().join(", ")
}

pub async fn remove_issues(req: Req) -> Res {
    req.need_admin()?;
    let library = library_of(&req)?;
    let count = remove_items(&library, "libraryId = ? AND (isMissing = 1 OR isInvalid = 1)", p![library.s("id")])?;
    info!("[LibraryController] Removed {count} items with issues");
    ok()
}

pub async fn series(req: Req) -> Res {
    let library = library_of(&req)?;
    let include = include_of(&req);
    let mut out = list_answer(&req, &include);
    let limit = out.i("limit");
    let wanted = Wanted { filter: req.q("filter"), sort: req.q("sort"), desc: req.flag("desc"), limit, offset: limit * out.i("page"), include, ..Default::default() };
    let (results, total) = query::series(&library, req.user(), &wanted)?;
    out["results"] = results.into();
    out["total"] = total.into();
    json(out)
}

pub async fn one_series(req: Req) -> Res {
    let library = library_of(&req)?;
    let Some(series) = db().get("series", req.p("seriesId"))?.filter(|s| s["libraryId"] == library["id"]) else { return code(404) };
    let may_see = query::allowed(req.user(), "b");
    let sql = format!("SELECT li.id, li.mediaId FROM bookSeries bs JOIN books b ON b.id = bs.bookId JOIN libraryItems li ON li.mediaId = b.id WHERE bs.seriesId = ? AND {} ORDER BY CAST(bs.sequence AS FLOAT) ASC NULLS LAST", may_see.sql());
    let mut params = p![series.s("id")];
    params.extend(may_see.params());
    let books = db().all(&sql, params)?;
    if books.is_empty() {
        return code(404);
    }
    json(crate::authors::series_json(&req, &series, &books)?)
}

/// `books`: "id" of the item and "mediaId"
pub fn series_progress(user_id: &str, books: &[Obj]) -> Result<Value> {
    let mut finished = vec![];
    for book in books {
        if crate::users::progress_of(user_id, book.s("mediaId"))?.is_some_and(|p| p.b("isFinished")) {
            finished.push(book["id"].clone());
        }
    }
    Ok(json!({ "libraryItemIds": books.iter().map(|b| b["id"].clone()).collect::<Vec<_>>(), "isFinished": finished.len() >= books.len(), "libraryItemIdsFinished": finished }))
}

fn page_of(list: Vec<Value>, out: &mut Value) {
    let (limit, page) = (out.i("limit") as usize, out.i("page") as usize);
    out["total"] = list.len().into();
    out["results"] = if limit > 0 { list.into_iter().skip(page * limit).take(limit).collect() } else { list.into() };
}

pub async fn collections(req: Req) -> Res {
    let library = library_of(&req)?;
    let include = include_of(&req);
    let mut out = list_answer(&req, &include);
    page_of(collections::all(req.user(), Some(library.s("id")), &include)?, &mut out);
    json(out)
}

pub async fn playlists(req: Req) -> Res {
    let library = library_of(&req)?;
    let mut out = json!({ "limit": req.number("limit").unwrap_or(0), "page": req.number("page").unwrap_or(0) });
    page_of(collections::playlists_of(req.user().id(), Some(library.s("id")))?, &mut out);
    json(out)
}

pub async fn filter_data(req: Req) -> Res {
    json_text(query::filter_data(&library_of(&req)?)?.json.clone())
}

pub async fn personalized(req: Req) -> Res {
    let library = library_of(&req)?;
    let limit = req.number("limit").filter(|l| *l > 0).unwrap_or(10);
    json_text(query::home_page(&library, req.user(), include_of(&req), limit)?.to_vec())
}

pub async fn search(req: Req) -> Res {
    let library = library_of(&req)?;
    if req.q("q").is_empty() {
        return fail(400, "Invalid request. Query param \"q\" must be a string");
    }
    json(query::search(req.user(), &library, req.q("q").trim(), req.number("limit").filter(|l| *l > 0).unwrap_or(12))?)
}

pub async fn stats(req: Req) -> Res {
    let library = library_of(&req)?;
    let id = library.s("id");
    // No titles of books that this user may not see
    let may_see = query::allowed(req.user(), "m");
    let params = [p![id], may_see.params()].concat();
    let rows = |sql: String| -> Result<Vec<Value>> { Ok(db().all(&sql, params.clone())?.into_iter().map(Value::Object).collect()) };
    let of_library = format!("JOIN {} ON li.mediaId = m.id WHERE li.libraryId = ? AND {}", query::ITEMS, may_see.sql());
    let table = query::media_table(is_podcast(&library), "m");
    let largest = rows(format!("SELECT li.id, m.title, li.size FROM {table} {of_library} ORDER BY li.size DESC LIMIT 10"))?;
    let genres = query::genres_with_count(&library)?;
    let sums = query::library_stats(&library)?;
    let mut out = json!({
        "largestItems": largest, "totalGenres": genres.len(), "genresWithCount": genres, "totalItems": sums["totalItems"], "totalSize": sums["totalSize"], "totalDuration": sums["totalDuration"],
        "numAudioTracks": sums["numAudioFiles"]
    });
    if is_podcast(&library) {
        let duration = "(SELECT SUM(pe.audioFile->>'$.duration') FROM podcastEpisodes pe WHERE pe.podcastId = m.id)";
        out["longestItems"] = rows(format!("SELECT li.id, m.title, {duration} AS duration FROM {table} {of_library} ORDER BY duration DESC LIMIT 10"))?.into();
    } else {
        let books = if may_see.is_everything() { "1".to_string() } else { format!("ba.bookId IN (SELECT m.id FROM books m WHERE {})", may_see.sql()) };
        out["longestItems"] = rows(format!("SELECT li.id, m.title, m.duration FROM {table} {of_library} ORDER BY m.duration DESC LIMIT 10"))?.into();
        out["totalAuthors"] = db().count("SELECT COUNT(*) FROM authors WHERE libraryId = ?", p![id])?.into();
        out["authorsWithCount"] = rows(format!("SELECT a.id, a.name, COUNT(*) AS count FROM bookAuthors ba JOIN authors a ON a.id = ba.authorId WHERE a.libraryId = ? AND {books} GROUP BY a.id ORDER BY count DESC LIMIT 10"))?.into();
    }
    json(out)
}

pub async fn authors(req: Req) -> Res {
    let library = library_of(&req)?;
    let (limit, page) = (req.number("limit").unwrap_or(0), req.number("page").unwrap_or(0));
    let paged = limit > 0 && req.query.contains_key("page");
    let dir = if req.flag("desc") { "DESC" } else { "ASC" };
    let order = match req.q("sort") {
        "name" => format!("a.name COLLATE NOCASE {dir}"),
        "lastFirst" => format!("a.lastFirst COLLATE NOCASE {dir}"),
        "addedAt" => format!("a.createdAt {dir}"),
        "updatedAt" => format!("a.updatedAt {dir}"),
        "numBooks" => format!("numBooks {dir}"),
        _ => String::new(),
    };
    // Authors without books are only shown to admins
    let (rows, total) = query::authors(library.s("id"), req.user(), None, !req.user().is_admin(), &order, if paged { limit } else { 0 }, if paged { page * limit } else { 0 })?;
    let authors: Vec<Value> = rows
        .iter()
        .map(|a| {
            let mut one = query::author_with_count(a);
            one["lastFirst"] = a.g("lastFirst").clone();
            one
        })
        .collect();
    if !paged {
        return json(json!({ "authors": authors }));
    }
    let mut out = list_answer(&req, &[]);
    match req.query.get("include") {
        Some(include) => out["include"] = include.as_str().into(),
        None => drop(out.as_object_mut().map(|o| o.remove("include"))),
    }
    out["results"] = authors.into();
    out["total"] = total.into();
    json(out)
}

pub async fn narrators(req: Req) -> Res {
    use base64::Engine;
    let library = library_of(&req)?;
    let mut rows = db().all(
        &format!("SELECT json_each.value AS name, COUNT(*) AS numBooks FROM {}, {}, json_each(b.narrators) WHERE json_valid(b.narrators) AND json_each.type = 'text' AND b.id = li.mediaId AND li.libraryId = ? \
         GROUP BY json_each.value", query::BOOKS, query::ITEMS),
        p![library.s("id")],
    )?;
    rows.sort_by(|a, b| natural_cmp(a.s("name"), b.s("name")));
    for row in &mut rows {
        let id = util::encode_uri(&base64::engine::general_purpose::STANDARD.encode(row.s("name")));
        row.insert("id".into(), id.into());
    }
    json(json!({ "narrators": rows }))
}

fn change_narrator(req: &Req, new_name: Option<&str>) -> Res {
    if !req.user().can_update() {
        return code(403);
    }
    let library = library_of(req)?;
    let name = decode_filter(req.p("narratorId"));
    let ids = db().all(
        &format!("SELECT li.id, b.id AS bookId, b.narrators FROM {} JOIN {} ON li.mediaId = b.id WHERE li.libraryId = ? AND EXISTS (SELECT 1 FROM json_each(b.narrators) WHERE json_each.value = ?)", query::BOOKS, query::ITEMS),
        p![library.s("id"), &name],
    )?;
    let mut updated = vec![];
    for row in &ids {
        let mut narrators: Vec<String> = row.strings("narrators");
        narrators.retain(|n| *n != name);
        if let Some(new_name) = new_name.filter(|n| !narrators.iter().any(|x| x == n)) {
            narrators.push(new_name.to_string());
        }
        db().update("books", row.s("bookId"), obj(json!({ "narrators": narrators })))?;
        updated.push(row.str("id"));
    }
    if !updated.is_empty() {
        socket::emit_items("items_updated", &library::load_items_by_id(&updated)?);
    }
    json(json!({ "updated": updated.len() }))
}

pub async fn update_narrator(req: Req) -> Res {
    let Some(name) = req.body.opt("name").map(str::to_string) else { return fail(400, "Invalid request payload. Name not specified.") };
    change_narrator(&req, Some(&name))
}

pub async fn remove_narrator(req: Req) -> Res {
    change_narrator(&req, None)
}

pub async fn match_all(req: Req) -> Res {
    req.need_admin()?;
    let library = library_of(&req)?;
    crate::work::spawn(async move { find::match_library(library).await });
    ok()
}

pub async fn start_scan(req: Req) -> Res {
    req.need_admin()?;
    let library = library_of(&req)?;
    let force = req.flag("force");
    crate::work::spawn(async move {
        scan::scan_library(library.s("id"), force).await;
        info!("[LibraryController] Scan complete");
    });
    ok()
}

pub async fn recent_episodes(req: Req) -> Res {
    let library = library_of(&req)?;
    if !is_podcast(&library) {
        return code(404);
    }
    let (limit, page) = (req.number("limit").unwrap_or(0), req.number("page").unwrap_or(0));
    json(json!({ "episodes": query::recent_episodes(req.user(), library.s("id"), limit, limit * page)?, "limit": limit, "page": page }))
}

pub async fn download_queue(req: Req) -> Res {
    json(podcasts::queue_details(library_of(&req)?.s("id")))
}

pub async fn opml(req: Req) -> Res {
    let library = library_of(&req)?;
    let may_see = query::allowed(req.user(), "p");
    let mut params = p![library.s("id")];
    params.extend(may_see.params());
    let rows = db().all(&format!("SELECT p.* FROM podcasts p JOIN libraryItems li ON li.mediaId = p.id WHERE li.libraryId = ? AND {}", may_see.sql()), params)?;
    Ok(content("application/xml; charset=utf-8", podcasts::opml(&rows)))
}

pub async fn remove_metadata_files(req: Req) -> Res {
    req.need_admin()?;
    let library = library_of(&req)?;
    let name = if req.q("ext") == "abs" { "metadata.abs" } else { "metadata.json" };
    let paths = db().texts(
        "SELECT f.value->>'$.metadata.path' FROM libraryItems li, json_each(li.libraryFiles) f WHERE li.libraryId = ? AND json_valid(li.libraryFiles) AND f.value->>'$.metadata.filename' = ?",
        p![library.s("id"), name],
    )?;
    if paths.is_empty() {
        return json(json!({ "found": 0 }));
    }
    let removed = paths.iter().filter(|path| std::fs::remove_file(path).is_ok()).count();
    info!("[LibraryController] Removed {removed} of {} {name} files", paths.len());
    json(json!({ "found": paths.len(), "removed": removed }))
}

pub async fn podcast_titles(req: Req) -> Res {
    req.need_admin()?;
    let library = library_of(&req)?;
    let rows = db().all("SELECT p.title, p.itunesId, li.id AS libraryItemId, li.libraryId FROM podcasts p JOIN libraryItems li ON li.mediaId = p.id WHERE li.libraryId = ?", p![library.s("id")])?;
    json(json!({ "podcasts": rows }))
}

pub async fn download(req: Req) -> Res {
    if !req.user().can_download() {
        return code(403);
    }
    let library = library_of(&req)?;
    if req.q("ids").is_empty() {
        return fail(400, "Invalid request. ids must be a string");
    }
    let ids: Vec<String> = req.q("ids").split(',').map(str::to_string).collect();
    let items: Vec<Obj> = library::light_items_by_id(&ids)?.into_iter().filter(|i| i["libraryId"] == library["id"]).collect();
    if items.iter().any(|i| !req.user().can_see_item(i)) {
        return code(403);
    }
    if items.is_empty() {
        return text(404, "Library items not found");
    }
    info!("[LibraryController] User \"{}\" requested download of {} items", req.user().name(), items.len());
    let paths = items.iter().map(|i| (i.str("path"), i.b("isFile"))).collect();
    Ok(attachment(content("application/zip", files::zip_stream(paths)), &format!("LibraryItems-{}.zip", crate::db::now())))
}

#[cfg(test)]
mod tests {
    #[test]
    fn sequence_ranges() {
        let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(super::ranges(&list(&["1", "2", "3", "5"])), "1-3, 5");
        assert_eq!(super::ranges(&list(&["1", "1.5", "A"])), "1, 1.5, A");
    }
}
