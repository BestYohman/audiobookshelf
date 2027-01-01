//! RSS feeds of books, podcasts, collections and series, for podcast apps.
use crate::db::{db, now};
use crate::http::{code, content, json, ok, send_file, text, Fail, Req, Res};
use crate::json::{num, obj, Obj, J};
use crate::util::{audio_mime_type, basename, extname};
use crate::{audio, collections, error, files, info, library, p, socket, warn};
use anyhow::{bail, Result};
use serde_json::{json, Value};

pub fn of_entity(entity_id: &str) -> Result<Option<Obj>> {
    db().one("SELECT * FROM feeds WHERE entityId = ?", p![entity_id])
}

pub fn minified_of(entity_id: &str) -> Result<Option<Value>> {
    Ok(of_entity(entity_id)?.as_ref().map(minified))
}

fn minified(feed: &Obj) -> Value {
    json!({
        "id": feed["id"], "entityType": feed.g("entityType"), "entityId": feed.g("entityId"), "feedUrl": feed.g("feedURL"),
        "meta": {
            "title": feed.g("title"), "description": feed.g("description"), "preventIndexing": feed.g("preventIndexing"), "ownerName": feed.g("ownerName"), "ownerEmail": feed.g("ownerEmail")
        }
    })
}

fn episodes_of(feed_id: &str) -> Result<Vec<Obj>> {
    db().all("SELECT * FROM feedEpisodes WHERE feedId = ? ORDER BY rowid", p![feed_id])
}

pub fn feed_json(feed: &Obj, episodes: &[Obj]) -> Value {
    let episode = |e: &Obj| {
        json!({
            "id": e["id"], "title": e.g("title"), "description": e.g("description"), "enclosure": { "url": e.g("enclosureURL"), "size": e.g("enclosureSize"), "type": e.g("enclosureType") },
            "pubDate": e.g("pubDate"), "link": e.g("siteURL"), "author": e.g("author"), "explicit": e.g("explicit"), "duration": e.g("duration"), "season": e.g("season"), "episode": e.g("episode"),
            "episodeType": e.g("episodeType"), "fullPath": e.g("filePath")
        })
    };
    json!({
        "id": feed["id"], "slug": feed.g("slug"), "userId": feed.g("userId"), "entityType": feed.g("entityType"), "entityId": feed.g("entityId"), "entityUpdatedAt": feed.g("entityUpdatedAt"),
        "coverPath": feed.opt("coverPath"),
        "meta": {
            "title": feed.g("title"), "description": feed.g("description"), "author": feed.g("author"), "imageUrl": feed.g("imageURL"), "feedUrl": feed.g("feedURL"), "link": feed.g("siteURL"),
            "explicit": feed.g("explicit"), "type": feed.g("podcastType"), "language": feed.g("language"), "preventIndexing": feed.g("preventIndexing"), "ownerName": feed.g("ownerName"),
            "ownerEmail": feed.g("ownerEmail")
        },
        "serverAddress": feed.g("serverAddress"), "feedUrl": feed.g("feedURL"), "episodes": episodes.iter().map(episode).collect::<Vec<_>>(), "createdAt": feed.g("createdAt"), "updatedAt": feed.g("updatedAt")
    })
}

fn library_of(feed: &Obj) -> Result<Option<String>> {
    let table = match feed.s("entityType") {
        "libraryItem" => "libraryItems",
        "collection" => "collections",
        "series" => "series",
        _ => return Ok(None),
    };
    Ok(db().one(&format!("SELECT libraryId FROM {table} WHERE id = ?"), p![feed.s("entityId")])?.and_then(|r| r.opt("libraryId").map(str::to_string)))
}

pub fn close(feed: &Obj) -> Result<()> {
    let library = library_of(feed)?;
    db().delete("feeds", feed.s("id"))?;
    if let Some(library) = library {
        socket::emit_library("rss_feed_closed", minified(feed), &library);
    }
    info!("[RssFeedManager] Closed RSS feed \"{}\"", feed.s("feedURL"));
    Ok(())
}

pub fn close_of(entity_id: &str) -> Result<()> {
    for feed in db().all("SELECT * FROM feeds WHERE entityId = ?", p![entity_id])? {
        close(&feed)?;
    }
    Ok(())
}

/// Feeds of things that are gone
pub fn clean_up() -> Result<()> {
    let gone = "NOT EXISTS (SELECT 1 FROM libraryItems x WHERE x.id = f.entityId) AND NOT EXISTS (SELECT 1 FROM collections x WHERE x.id = f.entityId) AND NOT EXISTS (SELECT 1 FROM series x WHERE x.id = f.entityId)";
    for feed in db().all(&format!("SELECT f.id, f.title FROM feeds f WHERE {gone}"), p![])? {
        error!("[RssFeedManager] Removing feed \"{}\". Entity not found", feed.s("title"));
        db().delete("feeds", feed.s("id"))?;
    }
    Ok(())
}

// Making a feed

/// What a feed is made from: the row, and its items in their order
struct Source {
    row: Obj,
    items: Vec<Obj>,
}

fn source(kind: &str, id: &str) -> Result<Option<Source>> {
    Ok(match kind {
        "libraryItem" => library::load_item(id)?.map(|item| Source { row: item.clone(), items: vec![item] }),
        "collection" => match db().get("collections", id)? {
            Some(row) => Some(Source { items: collections::books_of(id)?, row }),
            None => None,
        },
        "series" => match db().get("series", id)? {
            Some(row) => {
                let ids = db().texts("SELECT li.id FROM bookSeries bs JOIN libraryItems li ON li.mediaId = bs.bookId WHERE bs.seriesId = ? ORDER BY CAST(bs.sequence AS FLOAT) ASC NULLS LAST", p![id])?;
                Some(Source { items: library::load_items_by_id(&ids)?, row })
            }
            None => None,
        },
        _ => bail!("Invalid feed entity type"),
    })
}

fn changed_at(source: &Source) -> i64 {
    let item_time = |item: &Obj| {
        let media = &item["media"];
        let episodes = media.arr("podcastEpisodes").iter().map(|e| e.i("updatedAt")).max().unwrap_or(0);
        item.i("updatedAt").max(episodes).max(if library::is_podcast(item) { 0 } else { media.i("updatedAt") })
    };
    source.items.iter().map(item_time).max().unwrap_or(0).max(source.row.i("updatedAt"))
}

/// The row of `feeds` without the options of the user
fn describe(kind: &str, source: &Source, slug: &str) -> Obj {
    let time = changed_at(source);
    let row = &source.row;
    let id = row.s("id");
    let mut out = if kind == "libraryItem" {
        let media = &row["media"];
        let podcast = library::is_podcast(row);
        json!({
            "siteURL": format!("/item/{id}"), "title": media.g("title"), "description": media.g("description"), "author": if podcast { media.str("author") } else { library::author_names(media) },
            "podcastType": if podcast { media.g("podcastType").clone() } else { "serial".into() }, "language": media.g("language"), "explicit": media.b("explicit"), "coverPath": media.g("coverPath")
        })
    } else {
        let books: Vec<&Value> = source.items.iter().map(|i| &i["media"]).collect();
        let mut names: Vec<&str> = vec![];
        for author in books.iter().flat_map(|b| b.arr("authors")) {
            if !names.contains(&author.s("name")) {
                names.push(author.s("name"));
            }
        }
        let author = format!("{}{}", names.iter().take(3).copied().collect::<Vec<_>>().join(", "), if names.len() > 3 { " & more" } else { "" });
        let library = source.items.first().map_or("", |i| i.s("libraryId"));
        json!({
            "siteURL": if kind == "series" { format!("/library/{library}/series/{id}") } else { format!("/collection/{id}") }, "title": row.g("name"), "description": row.s("description"),
            "author": author, "podcastType": "serial", "explicit": books.iter().any(|b| b.b("explicit")), "coverPath": books.iter().find_map(|b| b.opt("coverPath"))
        })
    };
    let image = match out.opt("coverPath") {
        Some(cover) => format!("/feed/{slug}/cover{}?ts={time}", extname(cover)),
        None => "/Logo.png".into(),
    };
    for (key, value) in [("slug", slug.into()), ("entityType", kind.into()), ("entityId", id.into()), ("entityUpdatedAt", time.into()), ("feedURL", format!("/feed/{slug}").into()), ("imageURL", image.into())] {
        out[key] = value;
    }
    obj(out)
}

fn http_date(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).unwrap_or_default().format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

/// Writes the episodes of a feed. Files that were in it before keep their ids, as podcast apps know them by that.
fn write_episodes(feed: &Obj, source: &Source) -> Result<Vec<Obj>> {
    let feed_id = feed.s("id");
    let before = episodes_of(feed_id)?;
    db().exec("DELETE FROM feedEpisodes WHERE feedId = ?", p![feed_id])?;
    let mut out = vec![];
    let mut add = |file: &Value, mut row: Obj| -> Result<()> {
        let path = file.g("metadata").s("path");
        let id = before.iter().find(|e| e.s("filePath") == path).map(|e| e.str("id")).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        row.extend(obj(json!({
            "author": feed.g("author"), "siteURL": feed["siteURL"], "enclosureURL": format!("/feed/{}/item/{id}/media{}", feed.s("slug"), extname(path)), "enclosureType": file.g("mimeType"),
            "enclosureSize": file.g("metadata").g("size"), "duration": file.g("duration"), "filePath": path, "feedId": feed_id, "id": id
        })));
        out.push(db().insert("feedEpisodes", row)?);
        Ok(())
    };
    if source.items.len() == 1 && library::is_podcast(&source.items[0]) {
        let podcast = &source.items[0]["media"];
        let mut episodes: Vec<&Value> = podcast.arr("podcastEpisodes").iter().collect();
        let date = |e: &&Value| audio::parse_js_date(e.s("pubDate")).unwrap_or(0);
        episodes.sort_by_key(date);
        if feed.s("podcastType") == "episodic" {
            episodes.reverse();
        }
        for e in episodes {
            let row = json!({
                "title": e.g("title"), "description": e.g("description"), "pubDate": e.g("pubDate"), "season": e.g("season"), "episode": e.g("episode"), "episodeType": e.g("episodeType"),
                "explicit": podcast.b("explicit")
            });
            add(e.g("audioFile"), obj(row))?;
        }
        return Ok(out);
    }
    // Apps sort by date, so every file is a minute later than the one before
    let start = source.items.iter().map(|i| i.i("createdAt")).min().unwrap_or_else(now);
    let mut position = 0;
    for item in &source.items {
        let book = &item["media"];
        let tracks = library::tracks(item.s("id"), book, None);
        let chapters = book.arr("chapters");
        let by_chapter = tracks.len() == chapters.len() && tracks.iter().zip(chapters).all(|(t, c)| (t.f("startOffset") - c.f("start")).abs() < 1.0);
        for (i, track) in tracks.iter().enumerate() {
            let name = track["metadata"].s("filename");
            let title = if tracks.len() == 1 {
                book.s("title")
            } else if by_chapter && chapters[i].opt("title").is_some() {
                chapters[i].s("title")
            } else {
                name.strip_suffix(extname(name)).unwrap_or(name)
            };
            let row = json!({ "title": title, "description": book.s("description"), "pubDate": http_date(start + position * 60000), "explicit": book.b("explicit") });
            add(track, obj(row))?;
            position += 1;
        }
    }
    Ok(out)
}

fn open(req: &Req, kind: &str, id: &str, missing_tracks: &str) -> Res {
    req.need_admin()?;
    let item_first = kind == "libraryItem";
    let check_body = || match (req.body.opt("serverAddress"), req.body.opt("slug")) {
        (Some(address), Some(slug)) => Ok((address.to_string(), slug.to_string())),
        _ => Err(Fail::Text(400, "Invalid request body".into())),
    };
    if !item_first {
        check_body()?;
    }
    let Some(mut source) = source(kind, id)? else { return code(404) };
    if item_first && !req.user().can_see_item(&source.row) {
        return code(403);
    }
    let (address, slug) = check_body()?;
    source.items.retain(|i| if library::is_podcast(i) { !i["media"].arr("podcastEpisodes").is_empty() } else { !library::used_files(&i["media"]).is_empty() });
    if source.items.is_empty() {
        return text(400, missing_tracks);
    }
    if db().count("SELECT COUNT(*) FROM feeds WHERE slug = ?", p![&slug])? > 0 {
        return text(400, "Slug already in use");
    }
    let details = req.body.g("metadataDetails");
    let mut row = describe(kind, &source, &slug);
    row.extend(obj(json!({
        "serverAddress": address, "userId": req.user().id(), "preventIndexing": details.g("preventIndexing") != &Value::Bool(false), "ownerName": details.opt("ownerName"),
        "ownerEmail": details.opt("ownerEmail")
    })));
    let feed = db().transaction(|| {
        let feed = db().insert("feeds", row)?;
        write_episodes(&feed, &source)?;
        Ok(feed)
    })?;
    info!("[RssFeedManager] Opened RSS feed \"{}\"", feed.s("feedURL"));
    socket::emit_library("rss_feed_open", minified(&feed), source.row.s("libraryId"));
    json(json!({ "feed": minified(&feed) }))
}

pub async fn open_for_item(req: Req) -> Res {
    open(&req, "libraryItem", req.p("itemId"), "Item has no audio tracks")
}
pub async fn open_for_collection(req: Req) -> Res {
    open(&req, "collection", req.p("collectionId"), "Collection has no audio tracks")
}
pub async fn open_for_series(req: Req) -> Res {
    open(&req, "series", req.p("seriesId"), "Series has no audio tracks")
}

pub async fn list(req: Req) -> Res {
    req.need_admin()?;
    let feeds = db().all("SELECT * FROM feeds ORDER BY rowid", p![])?;
    let full = feeds.iter().map(|f| Ok(feed_json(f, &episodes_of(f.s("id"))?))).collect::<Result<Vec<_>>>()?;
    json(json!({ "feeds": full, "minified": feeds.iter().map(minified).collect::<Vec<_>>() }))
}

pub async fn close_one(req: Req) -> Res {
    req.need_admin()?;
    let Some(feed) = db().get("feeds", req.p("id"))? else { return code(404) };
    close(&feed)?;
    ok()
}

// What podcast apps get

fn by_slug(req: &Req) -> Result<Obj, Fail> {
    let slug = req.p("slug");
    if slug.contains('\0') {
        return Err(Fail::Code(400));
    }
    db().one("SELECT * FROM feeds WHERE slug = ?", p![slug])?.ok_or_else(|| {
        warn!("[RssFeedManager] Feed not found {slug}");
        Fail::Code(404)
    })
}

/// Makes the feed again if the book has changed
fn up_to_date(feed: Obj) -> Result<(Obj, Vec<Obj>)> {
    let episodes = episodes_of(feed.s("id"))?;
    let Some(mut source) = source(feed.s("entityType"), feed.s("entityId"))? else { return Ok((feed, episodes)) };
    let tracks = |i: &Obj| if library::is_podcast(i) { i["media"].arr("podcastEpisodes").len() } else { library::used_files(&i["media"]).len() };
    let count: usize = source.items.iter().map(tracks).sum();
    if count == episodes.len() && changed_at(&source) <= feed.i("entityUpdatedAt") {
        return Ok((feed, episodes));
    }
    info!("[RssFeedManager] Feed \"{}\" requires update - updating feed", feed.s("title"));
    if source.row.g("media").is_null() {
        source.items.retain(|i| tracks(i) > 0);
    }
    let changes = describe(feed.s("entityType"), &source, feed.s("slug"));
    db().transaction(|| {
        db().update("feeds", feed.s("id"), changes)?;
        let feed = db().get("feeds", feed.s("id"))?.unwrap_or_default();
        let episodes = write_episodes(&feed, &source)?;
        Ok((feed, episodes))
    })
}

struct Xml(String);

impl Xml {
    fn tag(&mut self, name: &str, value: &str) {
        self.0.push_str(&format!("<{name}>{}</{name}>", crate::xml::escape(value)));
    }
    fn cdata(&mut self, name: &str, value: &str) {
        let value: String = value.chars().filter(|c| *c as u32 >= 0x20 || matches!(c, '\n' | '\r' | '\t')).collect();
        self.0.push_str(&format!("<{name}><![CDATA[{}]]></{name}>", value.replace("]]>", "]]]]><![CDATA[>")));
    }
    fn attributes(&mut self, name: &str, list: &[(&str, &str)]) {
        let list: Vec<String> = list.iter().map(|(k, v)| format!("{k}=\"{}\"", crate::xml::escape(v))).collect();
        self.0.push_str(&format!("<{name} {}/>", list.join(" ")));
    }
}

fn to_xml(feed: &Obj, episodes: &[Obj], prefix: &str) -> String {
    let yes = |b: bool| if b { "true" } else { "false" };
    let url = |key: &str| format!("{prefix}{}", feed.s(key));
    let author = feed.opt("author").unwrap_or("advplyr");
    let mut x = Xml(String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:content=\"http://purl.org/rss/1.0/modules/content/\" xmlns:atom=\"http://www.w3.org/2005/Atom\" version=\"2.0\" \
         xmlns:itunes=\"http://www.itunes.com/dtds/podcast-1.0.dtd\" xmlns:podcast=\"https://podcastindex.org/namespace/1.0\" xmlns:googleplay=\"http://www.google.com/schemas/play-podcasts/1.0\"><channel>",
    ));
    x.cdata("title", feed.s("title"));
    x.cdata("description", feed.s("description"));
    x.tag("link", &url("siteURL"));
    x.0.push_str("<image>");
    x.tag("url", &url("imageURL"));
    x.tag("title", feed.s("title"));
    x.tag("link", &url("siteURL"));
    x.0.push_str("</image>");
    x.tag("generator", "Audiobookshelf");
    x.tag("lastBuildDate", &http_date(now()));
    x.attributes("atom:link", &[("href", &url("feedURL")), ("rel", "self"), ("type", "application/rss+xml")]);
    x.tag("language", feed.opt("language").unwrap_or("en"));
    x.tag("author", author);
    x.tag("itunes:author", author);
    x.tag("itunes:type", feed.opt("podcastType").unwrap_or("serial"));
    x.attributes("itunes:image", &[("href", &url("imageURL"))]);
    x.tag("itunes:explicit", yes(feed.b("explicit")));
    if let Some(description) = feed.opt("description") {
        x.cdata("itunes:summary", description);
    }
    let owner = feed.opt("ownerName").or(feed.opt("author"));
    if owner.is_some() || feed.opt("ownerEmail").is_some() {
        x.0.push_str("<itunes:owner>");
        owner.into_iter().for_each(|name| x.tag("itunes:name", name));
        feed.opt("ownerEmail").into_iter().for_each(|email| x.tag("itunes:email", email));
        x.0.push_str("</itunes:owner>");
    }
    if feed.b("preventIndexing") {
        x.tag("itunes:block", "yes");
        x.tag("googleplay:block", "yes");
    }
    for e in episodes {
        let file = format!("{prefix}{}", e.s("enclosureURL"));
        x.0.push_str("<item>");
        x.cdata("title", e.s("title"));
        e.opt("description").into_iter().for_each(|d| x.cdata("description", d));
        x.tag("link", &format!("{prefix}{}", e.s("siteURL")));
        x.0.push_str(&format!("<guid isPermaLink=\"false\">{}</guid>", crate::xml::escape(&file)));
        e.opt("author").into_iter().for_each(|a| x.cdata("dc:creator", a));
        if let Some(date) = audio::parse_js_date(e.s("pubDate")) {
            x.tag("pubDate", &http_date(date));
        }
        x.attributes("enclosure", &[("url", &file), ("length", &e.i("enclosureSize").to_string()), ("type", e.s("enclosureType"))]);
        e.opt("author").into_iter().for_each(|a| x.tag("itunes:author", a));
        x.tag("itunes:duration", &num(e.f("duration").round()).to_string());
        x.tag("itunes:explicit", yes(e.b("explicit")));
        for (tag, key) in [("itunes:episodeType", "episodeType"), ("itunes:season", "season"), ("itunes:episode", "episode")] {
            e.opt(key).into_iter().for_each(|v| x.tag(tag, v));
        }
        e.opt("description").into_iter().for_each(|d| x.cdata("itunes:summary", d));
        x.0.push_str("</item>");
    }
    x.0.push_str("</channel></rss>");
    x.0
}

pub async fn get(req: Req) -> Res {
    info!("[Server] Requesting rss feed {}", req.p("slug"));
    let (feed, episodes) = up_to_date(by_slug(&req)?)?;
    Ok(content("text/xml; charset=utf-8", to_xml(&feed, &episodes, &req.prefix)))
}

pub async fn cover(req: Req) -> Res {
    if !basename(req.p("file")).starts_with("cover") {
        return code(404);
    }
    let feed = by_slug(&req)?;
    match feed.opt("coverPath").filter(|c| files::exists(c)) {
        Some(path) => send_file(&req, path, None).await,
        None => code(404),
    }
}

pub async fn episode(req: Req) -> Res {
    let feed = by_slug(&req)?;
    let Some(row) = db().one("SELECT filePath FROM feedEpisodes WHERE id = ? AND feedId = ?", p![req.p("episodeId"), feed.s("id")])? else { return code(404) };
    let path = row.s("filePath");
    send_file(&req, path, audio_mime_type(extname(path))).await
}
