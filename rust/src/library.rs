//! Books and podcasts as they are in the database, and the forms in which they are sent.
//!
//! An item is the row of `libraryItems` with "media": the row of the book with "authors" and "series" (each with "bookSeries"),
//! or the row of the podcast with "podcastEpisodes". In a *light* item the long lists of files are replaced by their counts.
use crate::db::{db, list, marks};
use crate::json::{num, obj, truthy, Obj, J};
use crate::util::{file_type, format_of, title_prefix_at_end};
use crate::{html, names, p};
use anyhow::Result;
use rusqlite::types::Value as Sql;
use serde_json::{json, Value};
use std::collections::HashMap;

/// Columns of `libraryItems li` without the list of files
pub const LIGHT_ITEM: &str = "li.id, li.ino, li.path, li.relPath, li.mediaId, li.mediaType, li.isFile, li.isMissing, li.isInvalid, li.mtime, li.ctime, li.birthtime, li.size, \
    li.extraData, li.createdAt, li.updatedAt, li.libraryId, li.libraryFolderId, json_array_length(li.libraryFiles) AS numFiles";

/// Columns of `books b` with counts in place of the files and chapters
pub const LIGHT_BOOK: &str = "b.id, b.title, b.titleIgnorePrefix, b.subtitle, b.publishedYear, b.publishedDate, b.publisher, b.description, b.isbn, b.asin, b.language, b.explicit, b.abridged, \
    b.coverPath, b.duration, b.narrators, b.tags, b.genres, b.createdAt, b.updatedAt, \
    (SELECT json_object('all', COUNT(*), 'used', SUM(CASE WHEN coalesce(f.value->>'$.exclude', 0) THEN 0 ELSE 1 END), 'size', SUM(f.value->>'$.metadata.size')) FROM json_each(b.audioFiles) f) AS files, \
    json_array_length(b.chapters) AS numChapters, b.ebookFile->>'$.ebookFormat' AS ebookFormat, b.ebookFile->>'$.metadata.size' AS ebookSize";

/// Columns of `podcasts p` with counts in place of the episodes
pub const LIGHT_PODCAST: &str = "p.*, (SELECT COUNT(*) FROM podcastEpisodes pe WHERE pe.podcastId = p.id) AS episodeCount, \
    (SELECT SUM(pe.audioFile->>'$.metadata.size') FROM podcastEpisodes pe WHERE pe.podcastId = p.id) AS episodeSize";

const PART: usize = 400;

/// Adds "authors" and "series" to books
pub fn add_people(books: &mut [&mut Obj]) -> Result<()> {
    for part in books.chunks_mut(PART) {
        let ids: Vec<String> = part.iter().map(|b| b.str("id")).collect();
        let index: HashMap<&str, usize> = ids.iter().enumerate().map(|(i, id)| (id.as_str(), i)).collect();
        let mut authors: Vec<Vec<Value>> = vec![vec![]; part.len()];
        let mut series = authors.clone();
        let sql = format!("SELECT a.*, ba.bookId FROM bookAuthors ba, authors a WHERE a.id = ba.authorId AND ba.bookId IN ({}) ORDER BY ba.createdAt, ba.rowid", marks(ids.len()));
        db().each(&sql, list(&ids), |mut row| {
            let book = row.remove("bookId").unwrap_or_default();
            authors[index[book.as_str().unwrap_or("")]].push(Value::Object(row));
            Ok(())
        })?;
        let sql = format!(
            "SELECT s.*, bs.bookId, bs.id AS bookSeriesId, bs.sequence FROM bookSeries bs, series s WHERE s.id = bs.seriesId AND bs.bookId IN ({}) ORDER BY bs.createdAt, bs.rowid",
            marks(ids.len())
        );
        db().each(&sql, list(&ids), |mut row| {
            let book = row.remove("bookId").unwrap_or_default();
            let link = json!({ "id": row.remove("bookSeriesId"), "sequence": row.remove("sequence") });
            row.insert("bookSeries".into(), link);
            series[index[book.as_str().unwrap_or("")]].push(Value::Object(row));
            Ok(())
        })?;
        for ((book, authors), series) in part.iter_mut().zip(authors).zip(series) {
            book.insert("authors".into(), authors.into());
            book.insert("series".into(), series.into());
        }
    }
    Ok(())
}

pub fn episodes_of(podcast_id: &str) -> Result<Vec<Obj>> {
    db().all("SELECT * FROM podcastEpisodes WHERE podcastId = ?", p![podcast_id])
}

/// Adds the book or podcast with everything to items. Items without one are left out.
fn add_media(items: Vec<Obj>) -> Result<Vec<Obj>> {
    let mut out = Vec::with_capacity(items.len());
    for part in items.chunks(PART) {
        let ids = |kind: &str| -> Vec<String> { part.iter().filter(|i| i.s("mediaType") == kind).map(|i| i.str("mediaId")).collect() };
        let books = ids("book");
        let mut media: HashMap<String, Obj> = HashMap::new();
        if !books.is_empty() {
            let mut rows = db().all(&format!("SELECT * FROM books WHERE id IN ({})", marks(books.len())), list(&books))?;
            add_people(&mut rows.iter_mut().collect::<Vec<_>>())?;
            media.extend(rows.into_iter().map(|b| (b.str("id"), b)));
        }
        for id in ids("podcast") {
            if let Some(mut podcast) = db().get("podcasts", &id)? {
                podcast.insert("podcastEpisodes".into(), episodes_of(&id)?.into_iter().map(Value::Object).collect());
                media.insert(id, podcast);
            }
        }
        for item in part {
            if let Some(found) = media.remove(item.s("mediaId")) {
                let mut item = item.clone();
                item.insert("media".into(), Value::Object(found));
                out.push(item);
            }
        }
    }
    Ok(out)
}

pub fn load_item(id: &str) -> Result<Option<Obj>> {
    load_one("li.id = ?", p![id])
}

pub fn load_one(filter: &str, params: Vec<Sql>) -> Result<Option<Obj>> {
    Ok(add_media(db().all(&format!("SELECT li.* FROM libraryItems li WHERE {filter} LIMIT 1"), params)?)?.into_iter().next())
}

pub fn load_items(filter: &str, params: Vec<Sql>) -> Result<Vec<Obj>> {
    add_media(db().all(&format!("SELECT li.* FROM libraryItems li WHERE {filter}"), params)?)
}

/// Items in the order of the ids
pub fn load_items_by_id(ids: &[String]) -> Result<Vec<Obj>> {
    let mut out = Vec::new();
    for part in ids.chunks(PART) {
        let mut found: HashMap<String, Obj> = load_items(&format!("li.id IN ({})", marks(part.len())), list(part))?.into_iter().map(|i| (i.str("id"), i)).collect();
        out.extend(part.iter().filter_map(|id| found.remove(id)));
    }
    Ok(out)
}

/// Light items in the order of the ids, for lists of many books
pub fn light_items_by_id(ids: &[String]) -> Result<Vec<Obj>> {
    let mut out = Vec::with_capacity(ids.len());
    for part in ids.chunks(PART) {
        let rows = db().all(&format!("SELECT {LIGHT_ITEM} FROM libraryItems li WHERE li.id IN ({})", marks(part.len())), list(part))?;
        let of_kind = |kind: &str| -> Vec<String> { rows.iter().filter(|i| i.s("mediaType") == kind).map(|i| i.str("mediaId")).collect() };
        let books = of_kind("book");
        let podcasts = of_kind("podcast");
        let mut media: HashMap<String, Obj> = HashMap::new();
        if !books.is_empty() {
            let mut found = db().all(&format!("SELECT {LIGHT_BOOK} FROM books b WHERE b.id IN ({})", marks(books.len())), list(&books))?;
            add_people(&mut found.iter_mut().collect::<Vec<_>>())?;
            for book in &mut found {
                // A column that is worked out has no type, so it arrives as text
                let files = serde_json::from_str(book.s("files")).unwrap_or_default();
                book.insert("files".into(), files);
            }
            media.extend(found.into_iter().map(|m| (m.str("id"), m)));
        }
        if !podcasts.is_empty() {
            let found = db().all(&format!("SELECT {LIGHT_PODCAST} FROM podcasts p WHERE p.id IN ({})", marks(podcasts.len())), list(&podcasts))?;
            media.extend(found.into_iter().map(|m| (m.str("id"), m)));
        }
        let mut items: HashMap<String, Obj> = HashMap::new();
        for mut row in rows {
            if let Some(found) = media.remove(row.s("mediaId")) {
                row.insert("media".into(), Value::Object(found));
                items.insert(row.str("id"), row);
            }
        }
        out.extend(part.iter().filter_map(|id| items.remove(id)));
    }
    Ok(out)
}

// Parts of a book

pub fn author_names(book: &Value) -> String {
    book.arr("authors").iter().map(|a| a.s("name")).collect::<Vec<_>>().join(", ")
}

pub fn author_names_last_first(book: &Value) -> String {
    book.arr("authors").iter().map(|a| names::last_first(a.s("name"))).collect::<Vec<_>>().join(", ")
}

/// "Stormlight Archive #1"
pub fn series_with_sequence(series: &Value) -> String {
    match series.g("bookSeries").opt("sequence") {
        Some(sequence) => format!("{} #{sequence}", series.s("name")),
        None => series.str("name"),
    }
}

pub fn series_names(book: &Value) -> String {
    book.arr("series").iter().map(series_with_sequence).collect::<Vec<_>>().join(", ")
}

/// Audio files that are played
pub fn used_files(book: &Value) -> Vec<&Value> {
    book.arr("audioFiles").iter().filter(|f| !f.b("exclude")).collect()
}

/// "audioTrack" of episodes and "tracks" of books
pub fn tracks(item_id: &str, media: &Value, episode_id: Option<&str>) -> Vec<Value> {
    let track = |file: &Value, start: f64| {
        let mut track = file.clone();
        track["title"] = file.g("metadata").g("filename").clone();
        track["startOffset"] = num(start);
        track["contentUrl"] = format!("/api/items/{item_id}/file/{}", file.s("ino")).into();
        track
    };
    if let Some(id) = episode_id {
        let Some(episode) = media.arr("podcastEpisodes").iter().find(|e| e.s("id") == id) else { return vec![] };
        let mut track = track(episode.g("audioFile"), 0.0);
        track["index"] = 1.into();
        return vec![track];
    }
    let mut start = 0.0;
    used_files(media)
        .into_iter()
        .map(|file| {
            let track = track(file, start);
            start += file.f("duration");
            track
        })
        .collect()
}

fn file_size(file: &Value) -> f64 {
    file.g("metadata").f("size")
}

/// Bytes of the audio files and the e-book
pub fn media_size(media: &Value) -> f64 {
    if media.has("files") {
        return media["files"].f("size") + media.f("ebookSize");
    }
    if let Some(size) = media.get("episodeSize") {
        return size.as_f64().unwrap_or(0.0);
    }
    media.arr("audioFiles").iter().map(file_size).sum::<f64>() + file_size(media.g("ebookFile")) + media.arr("podcastEpisodes").iter().map(|e| file_size(e.g("audioFile"))).sum::<f64>()
}

// The forms in which items are sent

/// 0 means "never"
fn or_null(value: &Value) -> Value {
    if truthy(value) { value.clone() } else { Value::Null }
}

fn with_list(media: &Value, key: &str) -> Value {
    media.arr(key).to_vec().into()
}

fn book_metadata(book: &Value, minified: bool) -> Obj {
    let mut out = Obj::new();
    for key in ["title", "subtitle"] {
        out.insert(key.into(), book.g(key).clone());
    }
    if !minified {
        out.insert("authors".into(), book.arr("authors").iter().map(|a| json!({ "id": a["id"], "name": a["name"] })).collect());
        out.insert("narrators".into(), with_list(book, "narrators"));
        out.insert("series".into(), book.arr("series").iter().map(|s| json!({ "id": s["id"], "name": s["name"], "sequence": s.g("bookSeries").g("sequence") })).collect());
    }
    out.insert("genres".into(), with_list(book, "genres"));
    for key in ["publishedYear", "publishedDate", "publisher", "description", "isbn", "asin", "language", "explicit", "abridged"] {
        out.insert(key.into(), book.g(key).clone());
    }
    out
}

fn add_names(metadata: &mut Obj, book: &Value) {
    metadata.insert("titleIgnorePrefix".into(), title_prefix_at_end(book.s("title")).into());
    metadata.insert("authorName".into(), author_names(book).into());
    metadata.insert("authorNameLF".into(), author_names_last_first(book).into());
    metadata.insert("narratorName".into(), book.strings("narrators").join(", ").into());
    metadata.insert("seriesName".into(), series_names(book).into());
}

fn podcast_metadata(podcast: &Value, with_sort: bool) -> Value {
    let mut out = json!({
        "title": podcast.g("title"), "author": podcast.g("author"), "description": podcast.g("description"), "releaseDate": podcast.g("releaseDate"), "genres": with_list(podcast, "genres"),
        "feedUrl": podcast.g("feedURL"), "imageUrl": podcast.g("imageURL"), "itunesPageUrl": podcast.g("itunesPageURL"), "itunesId": podcast.g("itunesId"),
        "itunesArtistId": podcast.g("itunesArtistId"), "explicit": podcast.g("explicit"), "language": podcast.g("language"), "type": podcast.g("podcastType")
    });
    if with_sort {
        out["titleIgnorePrefix"] = title_prefix_at_end(podcast.s("title")).into();
    }
    out
}

pub fn is_podcast(item: &Obj) -> bool {
    item.s("mediaType") == "podcast"
}

pub fn media_minified(media: &Value, podcast: bool) -> Value {
    if podcast {
        let count = media.get("episodeCount").cloned().unwrap_or_else(|| media.arr("podcastEpisodes").len().into());
        return json!({
            "id": media["id"], "metadata": podcast_metadata(media, true), "coverPath": media.g("coverPath"), "tags": with_list(media, "tags"), "numEpisodes": count,
            "autoDownloadEpisodes": media.g("autoDownloadEpisodes"), "autoDownloadSchedule": media.g("autoDownloadSchedule"), "lastEpisodeCheck": or_null(media.g("lastEpisodeCheck")),
            "maxEpisodesToKeep": media.g("maxEpisodesToKeep"), "maxNewEpisodesToDownload": media.g("maxNewEpisodesToDownload"), "size": num(media_size(media))
        });
    }
    let mut metadata = book_metadata(media, true);
    add_names(&mut metadata, media);
    let light = media.has("files");
    let files = media.g("files");
    let mut out = json!({
        "id": media["id"], "metadata": metadata, "coverPath": media.g("coverPath"), "tags": with_list(media, "tags"),
        "numTracks": if light { files.i("used") } else { used_files(media).len() as i64 },
        "numAudioFiles": if light { files.i("all") } else { media.arr("audioFiles").len() as i64 },
        "numChapters": if light { media.i("numChapters") } else { media.arr("chapters").len() as i64 },
        "duration": media.g("duration"), "size": num(media_size(media))
    });
    let format = if light { media.g("ebookFormat") } else { media.g("ebookFile").g("ebookFormat") };
    if truthy(format) {
        out["ebookFormat"] = format.clone();
    }
    out
}

fn base_json(item: &Obj) -> Obj {
    obj(json!({
        "id": item["id"], "ino": item.g("ino"), "oldLibraryItemId": item.g("extraData").g("oldLibraryItemId"), "libraryId": item.g("libraryId"), "folderId": item.g("libraryFolderId"),
        "path": item.g("path"), "relPath": item.g("relPath"), "isFile": item.g("isFile"), "mtimeMs": item.g("mtime"), "ctimeMs": item.g("ctime"), "birthtimeMs": item.g("birthtime"),
        "addedAt": item.g("createdAt"), "updatedAt": item.g("updatedAt"), "isMissing": item.b("isMissing"), "isInvalid": item.b("isInvalid"), "mediaType": item.g("mediaType")
    }))
}

pub fn minified(item: &Obj) -> Obj {
    let mut out = base_json(item);
    out.insert("media".into(), media_minified(&item["media"], is_podcast(item)));
    out.insert("numFiles".into(), item.get("numFiles").cloned().unwrap_or_else(|| item.arr("libraryFiles").len().into()));
    out.insert("size".into(), item.g("size").clone());
    out
}

pub fn library_file_json(file: &Value) -> Value {
    let mut meta = Obj::new();
    for key in ["filename", "ext", "path", "relPath", "size", "mtimeMs", "ctimeMs", "birthtimeMs"] {
        meta.insert(key.into(), file.g("metadata").g(key).clone());
    }
    json!({
        "ino": file.g("ino"), "metadata": meta, "isSupplementary": file.g("isSupplementary"), "addedAt": file.g("addedAt"), "updatedAt": file.g("updatedAt"),
        "fileType": file_type(&format_of(&format!("x{}", file.g("metadata").s("ext"))))
    })
}

pub fn library_files_json(item: &Obj) -> Value {
    item.arr("libraryFiles").iter().map(library_file_json).collect()
}

pub fn episode_json(episode: &Value, item_id: &str) -> Value {
    let enclosure = episode.opt("enclosureURL").map(|url| {
        let length = episode.g("enclosureSize");
        json!({ "url": url, "type": episode.g("enclosureType"), "length": if length.is_null() { Value::Null } else { length.to_string().trim_matches('"').into() } })
    });
    let extra = episode.g("extraData");
    json!({
        "libraryItemId": item_id, "podcastId": episode.g("podcastId"), "id": episode.g("id"), "oldEpisodeId": extra.g("oldEpisodeId"), "index": episode.g("index"), "season": episode.g("season"),
        "episode": episode.g("episode"), "episodeType": episode.g("episodeType"), "title": episode.g("title"), "subtitle": episode.g("subtitle"), "description": episode.g("description"),
        "enclosure": enclosure, "guid": extra.g("guid"), "pubDate": episode.g("pubDate"), "chapters": episode.g("chapters"), "audioFile": episode.g("audioFile"),
        "publishedAt": episode.g("publishedAt"), "addedAt": episode.g("createdAt"), "updatedAt": episode.g("updatedAt")
    })
}

pub fn episode_expanded_json(episode: &Value, item_id: &str) -> Value {
    let mut out = episode_json(episode, item_id);
    let file = episode.g("audioFile");
    let mut track = file.clone();
    if track.is_object() {
        track["startOffset"] = 0.into();
        track["title"] = file.g("metadata").g("filename").clone();
        track["index"] = 1.into();
        track["contentUrl"] = format!("/api/items/{item_id}/file/{}", file.s("ino")).into();
    }
    out["audioTrack"] = track;
    out["size"] = num(file_size(file));
    out["duration"] = num(file.f("duration"));
    out
}

/// Everything about an item
pub fn expanded_json(item: &Obj) -> Value {
    let mut out = minified(item);
    let id = item.s("id");
    let media = &item["media"];
    let sent = &mut out["media"];
    sent["libraryItemId"] = id.into();
    if is_podcast(item) {
        sent["episodes"] = media.arr("podcastEpisodes").iter().map(|e| episode_expanded_json(e, id)).collect();
    } else {
        let mut metadata = book_metadata(media, false);
        add_names(&mut metadata, media);
        metadata.insert("descriptionPlain".into(), media.opt("description").map(html::strip_tags).into());
        sent["metadata"] = metadata.into();
        for key in ["audioFiles", "chapters", "ebookFile"] {
            sent[key] = media.g(key).clone();
        }
        sent["tracks"] = tracks(id, media, None).into();
    }
    out.insert("lastScan".into(), item.g("lastScan").clone());
    out.insert("scanVersion".into(), item.g("lastScanVersion").clone());
    out.insert("libraryFiles".into(), library_files_json(item));
    Value::Object(out)
}

/// The form without the sums
pub fn full_json(item: &Obj) -> Value {
    let id = item.s("id");
    let media = &item["media"];
    let mut out = base_json(item);
    let sent = if is_podcast(item) {
        json!({
            "id": media["id"], "libraryItemId": id, "metadata": podcast_metadata(media, false), "coverPath": media.g("coverPath"), "tags": with_list(media, "tags"),
            "episodes": media.arr("podcastEpisodes").iter().map(|e| episode_json(e, id)).collect::<Vec<_>>(), "autoDownloadEpisodes": media.g("autoDownloadEpisodes"),
            "autoDownloadSchedule": media.g("autoDownloadSchedule"), "lastEpisodeCheck": or_null(media.g("lastEpisodeCheck")), "maxEpisodesToKeep": media.g("maxEpisodesToKeep"),
            "maxNewEpisodesToDownload": media.g("maxNewEpisodesToDownload")
        })
    } else {
        json!({
            "id": media["id"], "libraryItemId": id, "metadata": book_metadata(media, false), "coverPath": media.g("coverPath"), "tags": with_list(media, "tags"),
            "audioFiles": media.g("audioFiles"), "chapters": media.g("chapters"), "ebookFile": media.g("ebookFile")
        })
    };
    out.insert("media".into(), sent);
    out.insert("lastScan".into(), item.g("lastScan").clone());
    out.insert("scanVersion".into(), item.g("lastScanVersion").clone());
    out.insert("libraryFiles".into(), library_files_json(item));
    Value::Object(out)
}

/// Content of metadata.json
pub fn metadata_json(media: &Value, podcast: bool) -> Value {
    if podcast {
        return json!({
            "tags": with_list(media, "tags"), "title": media.g("title"), "author": media.g("author"), "description": media.g("description"), "releaseDate": media.g("releaseDate"),
            "genres": with_list(media, "genres"), "feedURL": media.g("feedURL"), "imageURL": media.g("imageURL"), "itunesPageURL": media.g("itunesPageURL"), "itunesId": media.g("itunesId"),
            "itunesArtistId": media.g("itunesArtistId"), "language": media.g("language"), "explicit": media.b("explicit"), "podcastType": media.g("podcastType")
        });
    }
    json!({
        "tags": with_list(media, "tags"), "chapters": with_list(media, "chapters"), "title": media.g("title"), "subtitle": media.g("subtitle"),
        "authors": media.arr("authors").iter().map(|a| a["name"].clone()).collect::<Vec<_>>(), "narrators": media.g("narrators"),
        "series": media.arr("series").iter().map(series_with_sequence).collect::<Vec<_>>(), "genres": with_list(media, "genres"), "publishedYear": media.g("publishedYear"),
        "publishedDate": media.g("publishedDate"), "publisher": media.g("publisher"), "description": media.g("description"), "isbn": media.g("isbn"), "asin": media.g("asin"),
        "language": media.g("language"), "explicit": media.b("explicit"), "abridged": media.b("abridged")
    })
}

// Authors and series

pub fn author_json(author: &Obj) -> Value {
    let description = author.opt("description").map(html::sanitize).filter(|d| !d.is_empty());
    json!({
        "id": author["id"], "asin": author.g("asin"), "name": author.g("name"), "description": description, "imagePath": author.g("imagePath"), "libraryId": author.g("libraryId"),
        "addedAt": author.g("createdAt"), "updatedAt": author.g("updatedAt")
    })
}

pub fn author_json_with_count(author: &Obj) -> Result<Value> {
    let mut out = author_json(author);
    out["numBooks"] = db().count("SELECT COUNT(*) FROM bookAuthors WHERE authorId = ?", p![author.s("id")])?.into();
    Ok(out)
}

pub fn series_json(series: &Obj) -> Value {
    json!({
        "id": series["id"], "name": series.g("name"), "nameIgnorePrefix": title_prefix_at_end(series.s("name")), "description": series.g("description"), "addedAt": series.g("createdAt"),
        "updatedAt": series.g("updatedAt"), "libraryId": series.g("libraryId")
    })
}

/// The author with this name, and if it is new
pub fn find_or_create_author(name: &str, library_id: &str) -> Result<(Obj, bool)> {
    if let Some(author) = db().one("SELECT * FROM authors WHERE lower(name) = ? AND libraryId = ?", p![name.to_lowercase(), library_id])? {
        return Ok((author, false));
    }
    let row = json!({ "name": name, "lastFirst": names::last_first(name), "libraryId": library_id });
    Ok((db().insert("authors", obj(row))?, true))
}

pub fn find_or_create_series(name: &str, library_id: &str) -> Result<(Obj, bool)> {
    if let Some(series) = db().one("SELECT * FROM series WHERE lower(name) = ? AND libraryId = ?", p![name.to_lowercase(), library_id])? {
        return Ok((series, false));
    }
    let row = json!({ "name": name, "nameIgnorePrefix": crate::util::title_ignore_prefix(name), "libraryId": library_id });
    Ok((db().insert("series", obj(row))?, true))
}
