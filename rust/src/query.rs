//! Lists of books, podcasts and series with filters and sorting, and the home page.
use crate::db::{db, now, sql_date, ToSql};
use crate::json::{num, obj, truthy, Obj, J};
use crate::users::User;
use crate::util::{decode_filter, natural_cmp};
use crate::{feeds, library, p, settings, share};
use anyhow::Result;
use parking_lot::Mutex;
use rusqlite::types::Value as Sql;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Conditions of a query, joined with AND
#[derive(Default, Clone)]
pub struct Where {
    parts: Vec<String>,
    params: Vec<Sql>,
}

impl Where {
    pub fn and(&mut self, sql: impl Into<String>, params: Vec<Sql>) -> &mut Self {
        self.parts.push(sql.into());
        self.params.extend(params);
        self
    }
    pub fn params(&self) -> Vec<Sql> {
        self.params.clone()
    }
    pub fn is_everything(&self) -> bool {
        self.parts.is_empty()
    }
    pub fn sql(&self) -> String {
        if self.parts.is_empty() {
            return "1".into();
        }
        self.parts.iter().map(|p| format!("({p})")).collect::<Vec<_>>().join(" AND ")
    }
}

/// Tables of books and items for questions about many books. See `add_light_indexes` in db.rs
pub const BOOKS: &str = "books b INDEXED BY books_light";
pub const ITEMS: &str = "libraryItems li INDEXED BY library_items_light";

const NO_ORDER: &str = "li.authorNamesFirstLast COLLATE NOCASE, li.rowid";

/// Like those, with the short name `t` for the table of books or podcasts
pub fn media_table(is_podcast: bool, t: &str) -> String {
    if is_podcast { format!("podcasts {t}") } else { format!("books {t} INDEXED BY books_light") }
}

fn two_months_ago() -> String {
    sql_date(now() - 60 * 24 * 3600 * 1000)
}

fn has_tag(column: &str, count: usize) -> String {
    format!("(SELECT COUNT(*) FROM json_each({column}) WHERE json_valid({column}) AND json_each.value IN ({}))", crate::db::marks(count))
}

/// What a user may see. `t` is the short name of the table with "explicit" and "tags".
pub fn allowed(user: &User, t: &str) -> Where {
    let mut out = Where::default();
    if !user.can_see_explicit() {
        out.and(format!("{t}.explicit = 0"), p![]);
    }
    if !user.all_tags() {
        let tags = user.tags();
        if !tags.is_empty() {
            let test = if user.tags_are_excluded() { "= 0" } else { ">= 1" };
            out.and(format!("{} {test}", has_tag(&format!("{t}.tags"), tags.len())), crate::db::list(&tags));
        } else if !user.tags_are_excluded() {
            out.and("0", p![]);
        }
    }
    out
}

fn add(to: &mut Where, more: Where) {
    to.parts.extend(more.parts);
    to.params.extend(more.params);
}

#[derive(Default)]
pub struct Wanted<'a> {
    pub filter: &'a str,
    pub sort: &'a str,
    pub desc: bool,
    pub limit: i64,
    pub offset: i64,
    pub collapse: bool,
    /// "rssfeed", "share", "numepisodesincomplete"
    pub include: Vec<String>,
    /// Books that were removed from "Continue listening" are left out
    pub home: bool,
}


impl Wanted<'_> {
    fn has(&self, what: &str) -> bool {
        self.include.iter().any(|i| i == what)
    }
}

const GROUPS: &[&str] = &["genres", "tags", "series", "authors", "progress", "narrators", "publishers", "publishedDecades", "missing", "languages", "tracks", "ebooks"];

/// "genres.RmFudGFzeQ==" => ("genres", "Fantasy")
pub fn split_filter(filter: &str) -> (String, String) {
    match filter.split_once('.') {
        Some((group, value)) if GROUPS.contains(&group) => (group.to_string(), decode_filter(value)),
        _ => (filter.to_string(), String::new()),
    }
}

fn limits(limit: i64, offset: i64) -> String {
    if limit > 0 { format!("LIMIT {limit} OFFSET {offset}") } else if offset > 0 { format!("LIMIT -1 OFFSET {offset}") } else { String::new() }
}

fn title_column() -> &'static str {
    if settings::server().b("sortingIgnorePrefix") { "li.titleIgnorePrefix" } else { "li.title" }
}

/// Adds what belongs to an item in lists: an open feed, and for admins an open share link
fn extras(out: &mut Obj, item: &Obj, wanted: &Wanted, user: &User) -> Result<()> {
    if wanted.has("rssfeed") || wanted.filter == "feed-open" {
        if let Some(feed) = feeds::minified_of(item.s("id"))? {
            out.insert("rssFeed".into(), feed);
        }
    }
    if wanted.has("share") && user.is_admin() {
        let share = share::of_media(item.s("mediaId"))?;
        if !share.is_null() {
            out.insert("mediaItemShare".into(), share);
        }
    }
    let media = &mut out["media"];
    if library::is_podcast(item) || !media.b("size") {
        media["size"] = item.g("size").clone();
    }
    Ok(())
}

struct BookQuery {
    joins: String,
    join_params: Vec<Sql>,
    filter: Where,
    /// A book can come more than once
    repeats: bool,
}

fn book_query(library_id: &str, user: &User, group: &str, value: &str, sort: &str, home: bool) -> BookQuery {
    let mut joins = String::new();
    let mut params: Vec<Sql> = vec![];
    let mut w = Where::default();
    let mut repeats = false;
    w.and("li.libraryId = ?", p![library_id]);
    let value_in = |column: &str| has_tag(&format!("b.{column}"), 1) + " >= 1";

    if group == "progress" || sort.starts_with("progress") {
        joins += " LEFT JOIN mediaProgresses mp ON mp.mediaItemId = b.id AND mp.userId = ?";
        params.push(user.id().sql());
        if home {
            joins += " AND mp.hideFromContinueListening = 0";
        }
        repeats = true;
    }
    match (group, value) {
        ("progress", "not-finished") => drop(w.and("mp.isFinished IS NULL OR mp.isFinished = 0", p![])),
        ("progress", "not-started") => drop(w.and("(mp.currentTime IS NULL OR mp.currentTime = 0) AND (mp.isFinished IS NULL OR mp.isFinished = 0)", p![])),
        ("progress", "finished") => drop(w.and("mp.isFinished = 1", p![])),
        ("progress", "in-progress") => drop(w.and("(mp.currentTime > 0 OR mp.ebookProgress > 0) AND mp.isFinished = 0", p![])),
        ("progress", "audio-in-progress") => drop(w.and("mp.currentTime > 0 AND mp.isFinished = 0", p![])),
        ("progress", "ebook-in-progress") => drop(w.and("json_array_length(b.audioFiles) = 0 AND mp.ebookProgress > 0 AND mp.isFinished = 0", p![])),
        ("progress", "ebook-finished") => drop(w.and("json_array_length(b.audioFiles) = 0 AND mp.isFinished = 1 AND b.ebookFile IS NOT NULL", p![])),
        ("series", "no-series") | ("missing", "series") => drop(w.and("NOT EXISTS (SELECT 1 FROM bookSeries x WHERE x.bookId = b.id)", p![])),
        ("series", id) => {
            joins += " JOIN bookSeries fs ON fs.bookId = b.id AND fs.seriesId = ?";
            params.push(id.sql());
        }
        ("authors", id) => {
            joins += " JOIN bookAuthors fa ON fa.bookId = b.id AND fa.authorId = ?";
            params.push(id.sql());
        }
        ("missing", "authors") => drop(w.and("NOT EXISTS (SELECT 1 FROM bookAuthors x WHERE x.bookId = b.id)", p![])),
        ("missing", "cover") => drop(w.and("b.coverPath IS NULL OR b.coverPath = ''", p![])),
        ("missing", key @ ("asin" | "isbn" | "subtitle" | "publishedYear" | "description" | "publisher" | "language")) => drop(w.and(format!("b.{key} IS NULL OR b.{key} = ''"), p![])),
        ("missing", key @ ("genres" | "tags" | "narrators" | "chapters")) => drop(w.and(format!("b.{key} IS NULL OR json_array_length(b.{key}) = 0"), p![])),
        ("abridged", _) => drop(w.and("b.abridged = 1", p![])),
        ("explicit", _) => drop(w.and("b.explicit = 1", p![])),
        ("genres" | "tags" | "narrators", value) => drop(w.and(value_in(group), p![value])),
        ("publishers", value) => drop(w.and("b.publisher = ?", p![value])),
        ("languages", value) => drop(w.and("b.language = ?", p![value])),
        ("tracks", "none") => drop(w.and("json_array_length(b.audioFiles) = 0", p![])),
        ("tracks", "multi") => drop(w.and("json_array_length(b.audioFiles) > 1", p![])),
        ("tracks", _) => drop(w.and("json_array_length(b.audioFiles) = 1", p![])),
        ("ebooks", "ebook") => drop(w.and("b.ebookFile IS NOT NULL", p![])),
        ("ebooks", "no-ebook") => drop(w.and("b.ebookFile IS NULL", p![])),
        ("ebooks", "supplementary") => drop(w.and("instr(li.libraryFiles, '\"isSupplementary\":true') > 0", p![])),
        ("ebooks", "no-supplementary") => drop(w.and("instr(li.libraryFiles, '\"isSupplementary\":true') = 0", p![])),
        ("publishedDecades", value) => {
            let digits: String = value.chars().take_while(char::is_ascii_digit).collect();
            let year = digits.parse::<i64>().unwrap_or(-1);
            w.and("CAST(b.publishedYear AS INTEGER) BETWEEN ? AND ?", p![year, year + 9]);
        }
        ("issues", _) => drop(w.and("li.isMissing = 1 OR li.isInvalid = 1", p![])),
        ("recent", _) => drop(w.and("li.createdAt >= ?", p![two_months_ago()])),
        ("feed-open", _) => drop(w.and("EXISTS (SELECT 1 FROM feeds f WHERE f.entityId = li.id)", p![])),
        ("share-open", _) => drop(w.and("EXISTS (SELECT 1 FROM mediaItemShares m WHERE m.mediaItemId = b.id)", p![])),
        _ => {}
    }
    add(&mut w, allowed(user, "b"));
    BookQuery { joins, join_params: params, filter: w, repeats }
}

/// Books of a library as they are shown in a list, and how many there are in total
pub fn books(library_id: &str, user: &User, wanted: &Wanted) -> Result<(Vec<Obj>, i64)> {
    let (group, value) = split_filter(wanted.filter);
    let sort = if group != "series" && wanted.sort == "sequence" { "media.metadata.title" } else { wanted.sort };
    let collapse = wanted.collapse && group != "series";
    let BookQuery { joins, join_params, mut filter, repeats } = book_query(library_id, user, &group, &value, sort, wanted.home);
    let from = format!("FROM {BOOKS} JOIN {ITEMS} ON li.mediaId = b.id AND li.mediaType = 'book'{joins}");

    // One book stands for its whole series
    let mut collapsed: HashMap<String, Obj> = HashMap::new();
    let mut shown_links = json!([]);
    if collapse {
        let sql = format!(
            "SELECT s.id, s.name, s.nameIgnorePrefix, bs.id AS link, bs.sequence, b.id AS book, li.id AS item, (SELECT COUNT(*) FROM bookSeries x WHERE x.seriesId = s.id) AS numBooks \
             {from} JOIN bookSeries bs ON bs.bookId = b.id JOIN series s ON s.id = bs.seriesId WHERE {} ORDER BY CAST(bs.sequence AS FLOAT) ASC NULLS LAST",
            filter.sql()
        );
        let mut params = join_params.clone();
        params.extend(filter.params.clone());
        let mut series: Vec<Vec<Obj>> = vec![];
        let mut index: HashMap<String, usize> = HashMap::new();
        db().each(&sql, params, |row| {
            let at = *index.entry(row.str("id")).or_insert_with(|| {
                series.push(vec![]);
                series.len() - 1
            });
            series[at].push(row);
            Ok(())
        })?;
        let mut included: HashSet<String> = HashSet::new();
        let mut excluded: HashSet<String> = HashSet::new();
        for rows in &series {
            let mut found = false;
            for row in rows {
                let book = row.str("book");
                if !found && !included.contains(&book) {
                    excluded.remove(&book);
                    let items: Vec<Value> = rows.iter().map(|r| r["item"].clone()).collect();
                    let info = json!({ "id": row["id"], "name": row.g("name"), "nameIgnorePrefix": row.g("nameIgnorePrefix"), "sequence": row.g("sequence"), "numBooks": row["numBooks"], "libraryItemIds": items });
                    shown_links.as_array_mut().expect("a list").push(row["link"].clone());
                    collapsed.insert(book.clone(), obj(info));
                    included.insert(book);
                    found = true;
                } else if !included.contains(&book) {
                    excluded.insert(book);
                }
            }
        }
        if !excluded.is_empty() {
            filter.and("b.id NOT IN (SELECT value FROM json_each(?))", p![json!(excluded).to_string()]);
        }
    }

    let dir = if wanted.desc { "DESC" } else { "ASC" };
    let title = format!("{} COLLATE NOCASE {dir}", title_column());
    let mut order_params: Vec<Sql> = vec![];
    let mut order = match sort {
        "addedAt" => format!("li.createdAt {dir}"),
        "size" => format!("li.size {dir}"),
        "birthtimeMs" => format!("li.birthtime {dir}"),
        "mtimeMs" => format!("li.mtime {dir}"),
        "media.duration" => format!("b.duration {dir}"),
        "media.metadata.publishedYear" => format!("CAST(b.publishedYear AS INTEGER) {dir}"),
        "media.metadata.authorNameLF" => format!("li.authorNamesLastFirst COLLATE NOCASE {dir}, {title}"),
        "media.metadata.authorName" => format!("li.authorNamesFirstLast COLLATE NOCASE {dir}, {title}"),
        "media.metadata.title" if collapse => {
            order_params = p![shown_links.to_string()];
            let name = if settings::server().b("sortingIgnorePrefix") { "s.nameIgnorePrefix" } else { "s.name" };
            format!("IFNULL((SELECT {name} FROM bookSeries bs, series s WHERE bs.seriesId = s.id AND bs.bookId = b.id AND bs.id IN (SELECT value FROM json_each(?))), {}) COLLATE NOCASE {dir}", title_column())
        }
        "media.metadata.title" => title,
        "sequence" => format!("CAST(fs.sequence AS FLOAT) {}", if wanted.desc { "DESC NULLS FIRST" } else { "ASC NULLS LAST" }),
        "progress" => format!("mp.updatedAt {dir} NULLS LAST"),
        "progress.createdAt" => format!("mp.createdAt {dir} NULLS LAST"),
        "progress.finishedAt" => format!("mp.finishedAt {dir} NULLS LAST"),
        "random" => "RANDOM()".into(),
        _ => String::new(),
    };
    if group == "series" && value != "no-series" && sort != "sequence" {
        order = format!("{order}{}CAST(fs.sequence AS FLOAT) ASC NULLS LAST", if order.is_empty() { "" } else { ", " });
    }
    // Without a wish they come in the order of the index that the original happens to use
    let order = if order.is_empty() { format!("ORDER BY {NO_ORDER}") } else { format!("ORDER BY {order}") };
    let mut params = join_params;
    params.extend(filter.params.clone());
    let count = db().count(&format!("SELECT COUNT(DISTINCT b.id) {from} WHERE {}", filter.sql()), params.clone())?;
    params.extend(order_params);
    let once = if repeats { "GROUP BY b.id" } else { "" };
    let ids = db().texts(&format!("SELECT li.id {from} WHERE {} {once} {order} {}", filter.sql(), limits(wanted.limit, wanted.offset)), params)?;

    let mut out = Vec::with_capacity(ids.len());
    for item in library::light_items_by_id(&ids)? {
        let mut json = library::minified(&item);
        if let Some(series) = collapsed.remove(item.s("mediaId")) {
            json.insert("collapsedSeries".into(), series.into());
        }
        if group == "series" && value != "no-series" {
            if let Some(series) = item["media"].arr("series").iter().find(|s| s["id"] == *value) {
                json["media"]["metadata"]["series"] = json!({ "id": series["id"], "name": series["name"], "sequence": series.g("bookSeries").opt("sequence") });
            }
        }
        extras(&mut json, &item, wanted, user)?;
        out.push(json);
    }
    Ok((out, count))
}

pub fn podcasts(library_id: &str, user: &User, wanted: &Wanted) -> Result<(Vec<Obj>, i64)> {
    let (group, value) = split_filter(wanted.filter);
    let mut w = Where::default();
    w.and("li.libraryId = ?", p![library_id]);
    match group.as_str() {
        "genres" | "tags" => drop(w.and(has_tag(&format!("p.{group}"), 1) + " >= 1", p![&value])),
        "languages" => drop(w.and("p.language = ?", p![&value])),
        "explicit" => drop(w.and("p.explicit = 1", p![])),
        "issues" => drop(w.and("li.isMissing = 1 OR li.isInvalid = 1", p![])),
        "recent" => drop(w.and("li.createdAt >= ?", p![two_months_ago()])),
        "feed-open" => drop(w.and("EXISTS (SELECT 1 FROM feeds f WHERE f.entityId = li.id)", p![])),
        _ => {}
    }
    add(&mut w, allowed(user, "p"));
    let dir = if wanted.desc { "DESC" } else { "ASC" };
    let order = match wanted.sort {
        "addedAt" => format!("ORDER BY li.createdAt {dir}"),
        "size" => format!("ORDER BY li.size {dir}"),
        "birthtimeMs" => format!("ORDER BY li.birthtime {dir}"),
        "mtimeMs" => format!("ORDER BY li.mtime {dir}"),
        "media.metadata.author" => format!("ORDER BY p.author COLLATE NOCASE {}", if wanted.desc { "DESC NULLS FIRST" } else { "ASC NULLS LAST" }),
        "media.metadata.title" => format!("ORDER BY {} COLLATE NOCASE {dir}", title_column()),
        "media.numTracks" => format!("ORDER BY (SELECT COUNT(*) FROM podcastEpisodes pe WHERE pe.podcastId = p.id) {dir}"),
        "random" => "ORDER BY RANDOM()".into(),
        _ => format!("ORDER BY {NO_ORDER}"),
    };
    let from = format!("FROM podcasts p JOIN {ITEMS} ON li.mediaId = p.id AND li.mediaType = 'podcast'");
    let count = db().count(&format!("SELECT COUNT(*) {from} WHERE {}", w.sql()), w.params.clone())?;
    let ids = db().texts(&format!("SELECT li.id {from} WHERE {} {order} {}", w.sql(), limits(wanted.limit, wanted.offset)), w.params.clone())?;
    let mut out = Vec::with_capacity(ids.len());
    for item in library::light_items_by_id(&ids)? {
        let mut json = library::minified(&item);
        if wanted.has("numepisodesincomplete") {
            let finished = db().count("SELECT COUNT(*) FROM mediaProgresses WHERE userId = ? AND podcastId = ? AND isFinished = 1", p![user.id(), item.s("mediaId")])?;
            let left = item["media"].i("episodeCount") - finished;
            if left != 0 {
                json.insert("numEpisodesIncomplete".into(), left.into());
            }
        }
        extras(&mut json, &item, wanted, user)?;
        out.push(json);
    }
    Ok((out, count))
}

/// Episodes for the home page: "in-progress", "finished" or "recent"
fn episodes(library_id: &str, user: &User, what: &str, limit: i64) -> Result<(Vec<Obj>, i64)> {
    let mut w = Where::default();
    w.and("li.libraryId = ?", p![library_id]);
    let mut join = "";
    let mut params: Vec<Sql> = vec![];
    let order = match what {
        "recent" => {
            w.and("pe.createdAt >= ?", p![two_months_ago()]);
            "pe.createdAt DESC"
        }
        _ => {
            join = if what == "in-progress" {
                w.and("mp.isFinished = 0 AND mp.currentTime > 0", p![]);
                "JOIN mediaProgresses mp ON mp.mediaItemId = pe.id AND mp.userId = ? AND mp.hideFromContinueListening = 0"
            } else {
                w.and("mp.isFinished = 1", p![]);
                "JOIN mediaProgresses mp ON mp.mediaItemId = pe.id AND mp.userId = ?"
            };
            params.push(user.id().sql());
            "mp.updatedAt DESC"
        }
    };
    add(&mut w, allowed(user, "p"));
    params.extend(w.params.clone());
    let from = format!("FROM podcastEpisodes pe JOIN podcasts p ON p.id = pe.podcastId JOIN libraryItems li ON li.mediaId = p.id AND li.mediaType = 'podcast' {join} WHERE {}", w.sql());
    let count = db().count(&format!("SELECT COUNT(DISTINCT pe.id) {from}"), params.clone())?;
    let rows = db().all(&format!("SELECT pe.*, li.id AS itemId {from} ORDER BY {order} {}", limits(limit, 0)), params)?;
    let ids: Vec<String> = rows.iter().map(|r| r.str("itemId")).collect();
    let items: HashMap<String, Obj> = library::light_items_by_id(&ids)?.into_iter().map(|i| (i.str("id"), library::minified(&i))).collect();
    let out = rows
        .into_iter()
        .filter_map(|row| {
            let id = row.str("itemId");
            let mut item = items.get(&id)?.clone();
            item.insert("recentEpisode".into(), library::episode_json(&Value::Object(row), &id));
            Some(item)
        })
        .collect();
    Ok((out, count))
}

/// The newest episodes that are not finished yet
pub fn recent_episodes(user: &User, library_id: &str, limit: i64, offset: i64) -> Result<Vec<Value>> {
    if limit == 0 {
        return Ok(vec![]);
    }
    let mut w = Where::default();
    w.and("li.libraryId = ?", p![library_id]).and("mp.isFinished IS NULL OR mp.isFinished = 0", p![]);
    add(&mut w, allowed(user, "p"));
    let mut params = p![user.id()];
    params.extend(w.params.clone());
    let sql = format!(
        "SELECT pe.*, li.id AS itemId, li.libraryId FROM podcastEpisodes pe JOIN podcasts p ON p.id = pe.podcastId JOIN libraryItems li ON li.mediaId = p.id AND li.mediaType = 'podcast' \
         LEFT JOIN mediaProgresses mp ON mp.mediaItemId = pe.id AND mp.userId = ? WHERE {} ORDER BY pe.publishedAt DESC {}",
        w.sql(),
        limits(limit, offset)
    );
    let mut podcasts: HashMap<String, Value> = HashMap::new();
    let mut out = vec![];
    for row in db().all(&sql, params)? {
        let (item_id, podcast_id) = (row.str("itemId"), row.str("podcastId"));
        if !podcasts.contains_key(&podcast_id) {
            let podcast = Value::Object(db().get("podcasts", &podcast_id)?.unwrap_or_default());
            let item = obj(json!({ "id": item_id, "mediaType": "podcast", "media": podcast }));
            podcasts.insert(podcast_id.clone(), library::full_json(&item)["media"].take());
        }
        let library_id = row["libraryId"].clone();
        let mut episode = library::episode_expanded_json(&Value::Object(row), &item_id);
        episode["podcast"] = podcasts[&podcast_id].clone();
        episode["libraryId"] = library_id;
        out.push(episode);
    }
    Ok(out)
}

// Series

/// Books of series, in the order of the series. `people`: with the names of authors.
fn books_of_series(ids: &[String], user: &User, people: bool) -> Result<HashMap<String, Vec<Value>>> {
    let mut links: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let mut items: Vec<String> = vec![];
    for part in ids.chunks(400) {
        let w = allowed(user, "b");
        let mut params = crate::db::list(part);
        params.extend(w.params.clone());
        let sql = format!(
            "SELECT bs.seriesId, bs.sequence, li.id FROM bookSeries bs JOIN books b ON b.id = bs.bookId JOIN libraryItems li ON li.mediaId = b.id AND li.mediaType = 'book' WHERE bs.seriesId IN ({}) AND {}",
            crate::db::marks(part.len()),
            w.sql()
        );
        db().each(&sql, params, |row| {
            items.push(row.str("id"));
            links.entry(row.str("seriesId")).or_default().push((row.str("sequence"), row.str("id")));
            Ok(())
        })?;
    }
    let found: HashMap<String, Value> = library::light_items_by_id(&items)?
        .into_iter()
        .map(|mut item| {
            if !people {
                item["media"]["authors"] = json!([]);
                item["media"]["series"] = json!([]);
            }
            (item.str("id"), Value::Object(library::minified(&item)))
        })
        .collect();
    let mut out = HashMap::new();
    for (series, mut books) in links {
        books.sort_by(|(a, _), (b, _)| a.is_empty().cmp(&b.is_empty()).then_with(|| natural_cmp(a, b)));
        out.insert(series, books.into_iter().filter_map(|(_, id)| found.get(&id).cloned()).collect());
    }
    Ok(out)
}

fn series_list(rows: Vec<Obj>, user: &User, with_feed: bool, people: bool) -> Result<Vec<Value>> {
    let ids: Vec<String> = rows.iter().map(|s| s.str("id")).collect();
    let mut books = books_of_series(&ids, user, people)?;
    let mut out = vec![];
    for row in rows {
        let mut json = library::series_json(&row);
        if row.b("totalDuration") {
            json["totalDuration"] = row["totalDuration"].clone();
        }
        if with_feed {
            if let Some(feed) = feeds::minified_of(row.s("id"))? {
                json["rssFeed"] = feed;
            }
        }
        json["books"] = books.remove(row.s("id")).unwrap_or_default().into();
        out.push(json);
    }
    Ok(out)
}

const SERIES_BOOKS: &str = "SELECT COUNT(*) FROM bookSeries bs JOIN books b INDEXED BY books_light ON b.id = bs.bookId";

/// Only series in which this user may see a book
fn only_visible_series(w: &mut Where, user: &User, mut books: Where, library: &Obj) {
    if library["settings"].b("hideSingleBookSeries") {
        w.and(format!("({SERIES_BOOKS} WHERE bs.seriesId = s.id) > 1"), p![]);
    }
    add(&mut books, allowed(user, "b"));
    if !books.parts.is_empty() {
        w.and(format!("({SERIES_BOOKS} WHERE bs.seriesId = s.id AND {}) > 0", books.sql()), books.params);
    }
}

pub fn series(library: &Obj, user: &User, wanted: &Wanted) -> Result<(Vec<Value>, i64)> {
    let (group, value) = split_filter(wanted.filter);
    let mut w = Where::default();
    w.and("s.libraryId = ?", p![library.s("id")]);
    let mut books = Where::default();
    let progress = |test: &str| format!("SELECT COUNT(*) FROM bookSeries bs LEFT JOIN mediaProgresses mp ON mp.mediaItemId = bs.bookId AND mp.userId = ? WHERE bs.seriesId = s.id AND ({test})");
    match (group.as_str(), value.as_str()) {
        ("genres" | "tags" | "narrators", value) => drop(books.and(has_tag(&format!("b.{group}"), 1) + " > 0", p![value])),
        ("authors", id) => drop(books.and("EXISTS (SELECT 1 FROM bookAuthors ba WHERE ba.bookId = b.id AND ba.authorId = ?)", p![id])),
        ("publishers", value) => drop(books.and("b.publisher = ?", p![value])),
        ("languages", value) => drop(books.and("b.language = ?", p![value])),
        ("progress", "not-finished") => drop(w.and(format!("({}) > 0", progress("mp.isFinished IS NULL OR mp.isFinished = 0")), p![user.id()])),
        ("progress", "finished") => drop(w.and(format!("({}) = 0", progress("mp.isFinished IS NULL OR mp.isFinished = 0")), p![user.id()])),
        ("progress", "not-started") => drop(w.and(format!("({}) = 0", progress("mp.isFinished = 1 OR mp.currentTime > 0")), p![user.id()])),
        ("progress", "in-progress") => drop(w.and(format!("({}) > 0", progress("(mp.currentTime > 0 OR mp.ebookProgress > 0) AND mp.isFinished = 0")), p![user.id()])),
        _ => {}
    }
    only_visible_series(&mut w, user, books, library);
    let dir = if wanted.desc { "DESC" } else { "ASC" };
    let of_books = |what: &str| format!("(SELECT {what} FROM bookSeries bs JOIN {BOOKS} ON b.id = bs.bookId WHERE bs.seriesId = s.id)");
    let mut columns = "s.*".to_string();
    let order = match wanted.sort {
        "numBooks" => format!("ORDER BY {} {dir}", of_books("COUNT(*)")),
        "addedAt" => format!("ORDER BY s.createdAt {dir}"),
        "name" => format!("ORDER BY s.{} COLLATE NOCASE {dir}", if settings::server().b("sortingIgnorePrefix") { "nameIgnorePrefix" } else { "name" }),
        "totalDuration" => {
            columns += &format!(", {} AS totalDuration", of_books("SUM(b.duration)"));
            format!("ORDER BY totalDuration {dir}")
        }
        "lastBookAdded" => format!("ORDER BY {} {dir}", of_books("MAX(b.createdAt)")),
        "lastBookUpdated" => format!("ORDER BY {} {dir}", of_books("MAX(b.updatedAt)")),
        "random" => "ORDER BY RANDOM()".into(),
        _ => String::new(),
    };
    let count = db().count(&format!("SELECT COUNT(*) FROM series s WHERE {}", w.sql()), w.params.clone())?;
    let rows = db().all(&format!("SELECT {columns} FROM series s WHERE {} {order} {}", w.sql(), limits(wanted.limit, wanted.offset)), w.params.clone())?;
    Ok((series_list(rows, user, wanted.has("rssfeed"), true)?, count))
}

// The home page

/// The next book of every series that was started
fn continue_series(library: &Obj, user: &User, wanted: &Wanted) -> Result<(Vec<Obj>, i64)> {
    let later_only = library["settings"].b("onlyShowLaterBooksInContinueSeries");
    let id = user.id();
    let mut w = Where::default();
    w.and("s.libraryId = ?", p![library.s("id")]);
    w.and("s.id NOT IN (SELECT value FROM json_each(?))", p![json!(user.hidden_series()).to_string()]);
    let of_user = "FROM mediaProgresses mp, bookSeries bs WHERE bs.seriesId = s.id AND mp.mediaItemId = bs.bookId AND mp.userId = ?";
    let newest_finished = format!("(SELECT CAST(MAX(bs.sequence) AS FLOAT) {of_user} AND mp.isFinished = 1)");
    w.and(format!("(SELECT COUNT(*) {of_user} AND mp.isFinished = 1) >= 1"), p![id]);
    let unfinished = "SELECT COUNT(*) FROM bookSeries x LEFT JOIN mediaProgresses y ON y.mediaItemId = x.bookId AND y.userId = ? WHERE x.seriesId = s.id AND (y.isFinished = 0 OR y.isFinished IS NULL)";
    if later_only {
        w.and(format!("({unfinished} AND CAST(x.sequence AS FLOAT) > {newest_finished}) >= 1"), p![id, id]);
    } else {
        w.and(format!("({unfinished}) >= 1"), p![id]);
    }
    w.and(format!("(SELECT COUNT(*) {of_user} AND mp.isFinished = 0 AND mp.currentTime > 0) = 0"), p![id]);
    let count = db().count(&format!("SELECT COUNT(*) FROM series s WHERE {}", w.sql()), w.params.clone())?;
    let mut params = p![id, id];
    params.extend(w.params.clone());
    let rows = db().all(
        &format!("SELECT s.id, s.name, (SELECT MAX(mp.updatedAt) {of_user}) AS recent, {newest_finished} AS newest FROM series s WHERE {} ORDER BY recent DESC {}", w.sql(), limits(wanted.limit, 0)),
        params,
    )?;
    let mut out = vec![];
    for series in rows {
        let may_see = allowed(user, "b");
        let mut params = p![id, series.s("id")];
        params.extend(may_see.params.clone());
        let books = db().all(
            &format!(
                "SELECT li.id, bs.sequence, CAST(bs.sequence AS FLOAT) AS number FROM bookSeries bs JOIN books b ON b.id = bs.bookId JOIN libraryItems li ON li.mediaId = b.id AND li.mediaType = 'book' \
                 LEFT JOIN mediaProgresses mp ON mp.mediaItemId = b.id AND mp.userId = ? WHERE bs.seriesId = ? AND (mp.isFinished IS NULL OR mp.isFinished = 0) AND {} ORDER BY number ASC NULLS LAST",
                may_see.sql()
            ),
            params,
        )?;
        let Some(next) = books.iter().find(|b| !later_only || b.f("number") > series.f("newest")) else { continue };
        for mut item in library::light_items_by_id(&[next.str("id")])? {
            item["media"]["series"] = json!([]);
            let mut json = library::minified(&item);
            json["media"]["metadata"]["series"] = json!({ "id": series["id"], "name": series.g("name"), "sequence": next.g("sequence") });
            extras(&mut json, &item, wanted, user)?;
            out.push(json);
        }
    }
    Ok((out, count))
}

/// Random books that were not started. Of a series only the first one.
fn discover(library_id: &str, user: &User, wanted: &Wanted) -> Result<(Vec<Obj>, i64)> {
    let may_see = allowed(user, "b");
    let mut params = p![user.id(), library_id];
    params.extend(may_see.params.clone());
    let first_books = format!(
        "SELECT (SELECT bs.bookId FROM bookSeries bs JOIN {BOOKS} ON b.id = bs.bookId WHERE bs.seriesId = s.id AND {} ORDER BY CAST(bs.sequence AS FLOAT) ASC NULLS LAST LIMIT 1) AS book FROM series s \
         WHERE (SELECT COUNT(*) FROM bookSeries x JOIN mediaProgresses y ON y.mediaItemId = x.bookId AND y.userId = ? WHERE x.seriesId = s.id AND (y.isFinished = 1 OR y.currentTime > 0)) = 0 \
         AND s.libraryId = ? ORDER BY RANDOM() LIMIT {}",
        may_see.sql(),
        wanted.limit
    );
    let mut first_params = may_see.params.clone();
    first_params.extend(p![user.id(), library_id]);
    let firsts = db().texts(&first_books, first_params)?;
    // The book itself is only needed for what this user may not see
    let books = if may_see.is_everything() { String::new() } else { format!("JOIN {BOOKS} ON b.id = li.mediaId") };
    params.extend(p![json!(firsts).to_string()]);
    let sql = format!(
        "SELECT li.id, COUNT(*) OVER () AS total FROM {ITEMS} {books} LEFT JOIN mediaProgresses mp ON mp.mediaItemId = li.mediaId AND mp.userId = ? WHERE li.libraryId = ? AND {} AND li.mediaType = 'book' \
         AND (mp.isFinished IS NULL OR mp.isFinished = 0) AND (mp.currentTime IS NULL OR mp.currentTime = 0) \
         AND (NOT EXISTS (SELECT 1 FROM bookSeries bs WHERE bs.bookId = li.mediaId) OR li.mediaId IN (SELECT value FROM json_each(?))) ORDER BY RANDOM() {}",
        may_see.sql(),
        limits(wanted.limit, 0)
    );
    let rows = db().all(&sql, params)?;
    let count = rows.first().map_or(0, |row| row.i("total"));
    let ids: Vec<String> = rows.iter().map(|row| row.str("id")).collect();
    let mut out = vec![];
    for item in library::light_items_by_id(&ids)? {
        let mut json = library::minified(&item);
        extras(&mut json, &item, wanted, user)?;
        out.push(json);
    }
    Ok((out, count))
}

fn recent_series(library: &Obj, user: &User, with_feed: bool) -> Result<(Vec<Value>, i64)> {
    let mut w = Where::default();
    w.and("s.libraryId = ?", p![library.s("id")]).and("s.createdAt >= ?", p![two_months_ago()]);
    only_visible_series(&mut w, user, Where::default(), library);
    let count = db().count(&format!("SELECT COUNT(*) FROM series s WHERE {}", w.sql()), w.params.clone())?;
    let rows = db().all(&format!("SELECT s.* FROM series s WHERE {} ORDER BY s.createdAt DESC LIMIT 5", w.sql()), w.params.clone())?;
    Ok((series_list(rows, user, with_feed, false)?, count))
}

fn newest_authors(library_id: &str, user: &User, limit: i64) -> Result<(Vec<Value>, i64)> {
    let (rows, count) = authors(library_id, user, Some(two_months_ago()), true, "a.createdAt DESC", limit, 0)?;
    Ok((rows.iter().map(author_with_count).collect(), count))
}

pub fn author_with_count(author: &Obj) -> Value {
    let mut json = library::author_json(author);
    json["numBooks"] = author.g("numBooks").clone();
    json
}

/// Authors with "numBooks", the number of their books that this user may see
pub fn authors(library_id: &str, user: &User, since: Option<String>, need_books: bool, order: &str, limit: i64, offset: i64) -> Result<(Vec<Obj>, i64)> {
    let may_see = allowed(user, "b");
    let books = if may_see.is_everything() { String::new() } else { format!("JOIN {BOOKS} ON b.id = ba.bookId") };
    let of_author = format!("FROM bookAuthors ba {books} WHERE ba.authorId = a.id AND {}", may_see.sql());
    let number = format!("(SELECT COUNT(*) {of_author})");
    let mut w = Where::default();
    w.and("a.libraryId = ?", p![library_id]);
    if let Some(since) = since {
        w.and("a.createdAt >= ?", p![since]);
    }
    if need_books {
        w.and(format!("EXISTS (SELECT 1 {of_author})"), may_see.params.clone());
    }
    let count = db().count(&format!("SELECT COUNT(*) FROM authors a WHERE {}", w.sql()), w.params.clone())?;
    let mut params = may_see.params;
    params.extend(w.params.clone());
    let order = if order.is_empty() { String::new() } else { format!("ORDER BY {order}") };
    let rows = db().all(&format!("SELECT a.*, {number} AS numBooks FROM authors a WHERE {} {order} {}", w.sql(), limits(limit, offset)), params)?;
    Ok((rows, count))
}

struct HomePage {
    changes: u64,
    made: std::time::Instant,
    key: String,
    json: Arc<Vec<u8>>,
}

/// The home page as JSON. The last ones are kept until something changes, but not longer than half an hour.
pub fn home_page(library: &Obj, user: &User, include: Vec<String>, limit: i64) -> Result<Arc<Vec<u8>>> {
    static KEPT: Mutex<Vec<HomePage>> = Mutex::new(vec![]);
    let changes = crate::db::all_changes();
    let key = format!("{} {} {include:?} {limit}", library.s("id"), user.id());
    KEPT.lock().retain(|page| page.changes == changes && page.made.elapsed().as_secs() < 1800);
    if let Some(page) = KEPT.lock().iter().find(|page| page.key == key) {
        return Ok(page.json.clone());
    }
    let json = Arc::new(serde_json::to_vec(&shelves(library, user, include, limit)?)?);
    let mut kept = KEPT.lock();
    kept.truncate(3);
    kept.insert(0, HomePage { changes, made: std::time::Instant::now(), key, json: json.clone() });
    Ok(json)
}

/// The rows of the home page of a library
fn shelves(library: &Obj, user: &User, include: Vec<String>, limit: i64) -> Result<Vec<Value>> {
    let id = library.s("id");
    let is_podcast = library.s("mediaType") == "podcast";
    let mut shelves = vec![];
    let mut shelf = |id: &str, label: &str, key: &str, kind: &str, entities: Vec<Value>, total: i64| {
        if !entities.is_empty() {
            shelves.push(json!({ "id": id, "label": label, "labelStringKey": key, "type": kind, "entities": entities, "total": total }));
        }
    };
    let values = |items: Vec<Obj>| -> Vec<Value> { items.into_iter().map(Value::Object).collect() };
    let wanted = |filter: &'static str, sort: &'static str, home: bool| Wanted { filter, sort, desc: true, limit, include: include.clone(), home, ..Default::default() };
    // Books without sound are to read, all others to listen to
    let split = |items: Vec<Obj>| -> (Vec<Value>, Vec<Value>) {
        values(items).into_iter().filter(|i| is_podcast || i["media"].b("numTracks") || i["media"].b("ebookFormat")).partition(|i| is_podcast || i["media"].b("numTracks"))
    };
    let kind = if is_podcast { "episode" } else { "book" };
    const IN_PROGRESS: &str = "progress.aW4tcHJvZ3Jlc3M=";
    const FINISHED: &str = "progress.ZmluaXNoZWQ=";

    let (items, total) = if is_podcast { episodes(id, user, "in-progress", limit)? } else { books(id, user, &wanted(IN_PROGRESS, "progress", true))? };
    let (listen, read) = split(items);
    shelf("continue-listening", "Continue Listening", "LabelContinueListening", kind, listen, total);
    shelf("continue-reading", "Continue Reading", "LabelContinueReading", "book", read, total);

    if is_podcast {
        let (items, total) = episodes(id, user, "recent", limit)?;
        shelf("newest-episodes", "Newest Episodes", "LabelNewestEpisodes", "episode", values(items), total);
        let (items, total) = podcasts(id, user, &wanted("recent", "addedAt", false))?;
        shelf("recently-added", "Recently Added", "LabelRecentlyAdded", "podcast", values(items), total);
    } else {
        let (items, total) = continue_series(library, user, &wanted("", "", false))?;
        shelf("continue-series", "Continue Series", "LabelContinueSeries", "book", values(items), total);
        let (items, total) = books(id, user, &wanted("recent", "addedAt", false))?;
        shelf("recently-added", "Recently Added", "LabelRecentlyAdded", "book", values(items), total);
        let (items, total) = recent_series(library, user, include.iter().any(|i| i == "rssfeed"))?;
        shelf("recent-series", "Recent Series", "LabelRecentSeries", "series", items, total);
        let (items, total) = discover(id, user, &wanted("", "", false))?;
        shelf("discover", "Discover", "LabelDiscover", "book", values(items), total);
    }
    let (items, total) = if is_podcast { episodes(id, user, "finished", limit)? } else { books(id, user, &wanted(FINISHED, "progress", false))? };
    let (listen, read) = split(items);
    shelf("listen-again", "Listen Again", "LabelListenAgain", kind, listen, total);
    shelf("read-again", "Read Again", "LabelReadAgain", "book", read, total);
    if !is_podcast {
        let (items, total) = newest_authors(id, user, limit)?;
        shelf("newest-authors", "Newest Authors", "LabelNewestAuthors", "authors", items, total);
    }
    Ok(shelves)
}

// Search

/// With an accent in the search text, accents count
fn matches(column: &str, text: &str) -> String {
    if crate::db::unaccent(text) == text { format!("unaccent({column}) LIKE ?") } else { format!("{column} LIKE ?") }
}

pub fn search(user: &User, library: &Obj, text: &str, limit: i64) -> Result<Value> {
    let id = library.s("id");
    let like = format!("%{text}%");
    let limited = limits(limit, 0);
    let is_podcast = library.s("mediaType") == "podcast";
    let t = if is_podcast { "p" } else { "b" };
    let table = media_table(is_podcast, t);
    let may_see = allowed(user, t);
    let values = |column: &str, count: &str, order: &str| -> Result<Vec<Value>> {
        let sql = format!(
            "SELECT json_each.value AS name, COUNT(*) AS {count} FROM {table}, {ITEMS}, json_each({t}.{column}) WHERE json_valid({t}.{column}) AND {} AND {t}.id = li.mediaId AND li.libraryId = ? \
             GROUP BY json_each.value {order} {limited}",
            matches("json_each.value", text)
        );
        Ok(db().all(&sql, p![&like, id])?.into_iter().map(Value::Object).collect())
    };
    let items = |columns: [&str; 2], exact: [&str; 2]| -> Result<Vec<Value>> {
        let mut params = p![&like, &like, &like, &like, id];
        params.extend(may_see.params.clone());
        let sql = format!(
            "SELECT li.id FROM {table} JOIN {ITEMS} ON li.mediaId = {t}.id WHERE ({} OR {} OR {t}.{} LIKE ? OR {t}.{} LIKE ?) AND li.libraryId = ? AND {} {limited}",
            matches(columns[0], text),
            matches(columns[1], text),
            exact[0],
            exact[1],
            may_see.sql()
        );
        let ids = db().texts(&sql, params)?;
        Ok(library::load_items_by_id(&ids)?.iter().map(|item| json!({ "libraryItem": library::expanded_json(item) })).collect())
    };
    if is_podcast {
        let mut params = p![&like, id];
        params.extend(may_see.params.clone());
        let rows = db().all(
            &format!(
                "SELECT pe.*, li.id AS itemId FROM podcastEpisodes pe JOIN podcasts p ON p.id = pe.podcastId JOIN libraryItems li ON li.mediaId = p.id WHERE {} AND li.libraryId = ? AND {} {limited}",
                matches("pe.title", text),
                may_see.sql()
            ),
            params,
        )?;
        let mut found = vec![];
        for row in rows {
            let item_id = row.str("itemId");
            if let Some(mut item) = library::load_item(&item_id)? {
                item["media"]["podcastEpisodes"] = json!([]);
                let mut json = library::expanded_json(&item);
                json["recentEpisode"] = library::episode_expanded_json(&Value::Object(row), &item_id);
                found.push(json!({ "libraryItem": json }));
            }
        }
        return Ok(json!({
            "podcast": items(["p.title", "p.author"], ["itunesId", "itunesArtistId"])?, "tags": values("tags", "numItems", "ORDER BY numItems DESC")?,
            "genres": values("genres", "numItems", "ORDER BY numItems DESC")?, "episodes": found
        }));
    }
    let mut series = vec![];
    for row in db().all(&format!("SELECT * FROM series s WHERE {} AND s.libraryId = ? {limited}", matches("s.name", text)), p![&like, id])? {
        let mut params = p![row.s("id")];
        params.extend(may_see.params.clone());
        let sql = format!("SELECT li.id FROM bookSeries bs JOIN books b ON b.id = bs.bookId JOIN libraryItems li ON li.mediaId = b.id WHERE bs.seriesId = ? AND {}", may_see.sql());
        let ids = db().texts(&sql, params)?;
        let books: Vec<Value> = library::load_items_by_id(&ids)?.iter().map(library::full_json).collect();
        if !books.is_empty() {
            series.push(json!({ "series": library::series_json(&row), "books": books }));
        }
    }
    let authors = db().all(
        &format!("SELECT a.*, (SELECT COUNT(*) FROM bookAuthors ba WHERE ba.authorId = a.id) AS numBooks FROM authors a WHERE {} AND a.libraryId = ? {limited}", matches("a.name", text)),
        p![&like, id],
    )?;
    Ok(json!({
        "book": items(["b.title", "b.subtitle"], ["asin", "isbn"])?, "narrators": values("narrators", "numBooks", "")?, "tags": values("tags", "numItems", "ORDER BY numItems DESC")?,
        "genres": values("genres", "numItems", "ORDER BY numItems DESC")?, "series": series, "authors": authors.iter().map(author_with_count).collect::<Vec<_>>()
    }))
}

// Statistics and filters

pub fn genres_with_count(library: &Obj) -> Result<Vec<Value>> {
    let table = media_table(library.s("mediaType") == "podcast", "m");
    let sql = format!("SELECT json_each.value AS genre, COUNT(*) AS count FROM {table}, {ITEMS}, json_each(m.genres) WHERE json_valid(m.genres) AND m.id = li.mediaId AND li.libraryId = ? GROUP BY json_each.value ORDER BY count DESC");
    Ok(db().all(&sql, p![library.s("id")])?.into_iter().map(Value::Object).collect())
}

pub fn library_stats(library: &Obj) -> Result<Obj> {
    let id = library.s("id");
    let mut stats = if library.s("mediaType") == "podcast" {
        let sql = "SELECT SUM(pe.audioFile->>'$.duration') AS totalDuration, COUNT(pe.id) AS numAudioFiles, COUNT(DISTINCT li.id) AS totalItems FROM libraryItems li JOIN podcasts p ON p.id = li.mediaId \
            LEFT JOIN podcastEpisodes pe ON pe.podcastId = p.id WHERE li.libraryId = ?";
        let mut stats = db().one(sql, p![id])?.unwrap_or_default();
        let size = db().count("SELECT SUM(size) FROM libraryItems WHERE mediaType = 'podcast' AND libraryId = ?", p![id])?;
        stats.insert("totalSize".into(), size.into());
        stats
    } else {
        let sql = "SELECT SUM(li.size) AS totalSize, SUM(b.duration) AS totalDuration, SUM(json_array_length(b.audioFiles)) AS numAudioFiles, COUNT(*) AS totalItems FROM libraryItems li, books b \
            WHERE b.id = li.mediaId AND li.libraryId = ?";
        db().one(sql, p![id])?.unwrap_or_default()
    };
    for value in stats.values_mut() {
        if !truthy(value) {
            *value = num(0.0);
        }
    }
    Ok(stats)
}

/// Everything that a library can be filtered by, as JSON
pub struct Filters {
    changes: u64,
    pub json: String,
    pub issues: i64,
}

/// The web page asks for this with every click and waits for it, so it is kept until a book changes
pub fn filter_data(library: &Obj) -> Result<Arc<Filters>> {
    static KEPT: Mutex<Option<HashMap<String, Arc<Filters>>>> = Mutex::new(None);
    let id = library.s("id");
    let changes = crate::db::book_changes();
    if let Some(found) = KEPT.lock().get_or_insert_default().get(id).filter(|f| f.changes == changes) {
        return Ok(found.clone());
    }
    let data = collect_filters(library)?;
    let filters = Arc::new(Filters { changes, json: data.to_string(), issues: data.i("numIssues") });
    let mut kept = KEPT.lock();
    let kept = kept.get_or_insert_default();
    kept.retain(|_, f| f.changes == changes);
    kept.insert(id.to_string(), filters.clone());
    Ok(filters)
}

fn collect_filters(library: &Obj) -> Result<Value> {
    let id = library.s("id");
    let is_podcast = library.s("mediaType") == "podcast";
    // One look at every book for all lists
    let (mut genres, mut tags, mut narrators) = (HashSet::new(), HashSet::new(), HashSet::new());
    let (mut languages, mut publishers, mut years) = (HashSet::new(), HashSet::new(), HashSet::new());
    let (mut count, mut issues) = (0, 0);
    let columns = if is_podcast { "m.genres, m.tags, m.language" } else { "m.genres, m.tags, m.language, m.narrators, m.publisher, m.publishedYear" };
    let sql = format!("SELECT {columns}, li.isMissing, li.isInvalid FROM {}, {ITEMS} WHERE m.id = li.mediaId AND li.libraryId = ?", media_table(is_podcast, "m"));
    db().each(&sql, p![id], |row| {
        for (key, list) in [("genres", &mut genres), ("tags", &mut tags), ("narrators", &mut narrators)] {
            for value in row.arr(key).iter().filter_map(Value::as_str).filter(|v| !list.contains(*v)).collect::<Vec<_>>() {
                list.insert(value.to_string());
            }
        }
        for (key, list) in [("language", &mut languages), ("publisher", &mut publishers), ("publishedYear", &mut years)] {
            if let Some(value) = row.opt(key).filter(|v| !v.is_empty() && !list.contains(*v)) {
                list.insert(value.to_string());
            }
        }
        count += 1;
        issues += (row.b("isMissing") || row.b("isInvalid")) as i64;
        Ok(())
    })?;
    let sorted = |names: HashSet<String>| {
        let mut names: Vec<String> = names.into_iter().collect();
        names.sort_by(|a, b| natural_cmp(a, b).then_with(|| a.cmp(b)));
        names
    };
    let named = |table: &str| -> Result<Vec<Value>> {
        let mut rows = db().all(&format!("SELECT id, name FROM {table} WHERE libraryId = ?"), p![id])?;
        for row in rows.iter_mut().filter(|r| table == "series" && !r.b("name")) {
            row["name"] = "No Title".into();
        }
        rows.sort_by(|a, b| natural_cmp(a.s("name"), b.s("name")));
        Ok(rows.into_iter().map(Value::Object).collect())
    };
    let mut out = json!({
        "authors": [], "genres": sorted(genres), "tags": sorted(tags), "series": [], "narrators": [], "languages": sorted(languages), "publishers": [], "publishedDecades": [],
        "bookCount": 0, "authorCount": 0, "seriesCount": 0, "podcastCount": 0, "numIssues": 0, "loadedAt": now()
    });
    if is_podcast {
        out["podcastCount"] = count.into();
        return Ok(out);
    }
    out["authors"] = named("authors")?.into();
    out["series"] = named("series")?.into();
    out["authorCount"] = out.arr("authors").len().into();
    out["seriesCount"] = out.arr("series").len().into();
    out["bookCount"] = count.into();
    out["narrators"] = sorted(narrators).into();
    out["publishers"] = sorted(publishers).into();
    let mut decades: Vec<i64> = years.iter().filter_map(|y| y.trim().parse::<f64>().ok()).filter(|y| *y > 0.0 && *y < 3000.0).map(|y| (y / 10.0).floor() as i64 * 10).collect();
    decades.sort();
    decades.dedup();
    out["publishedDecades"] = decades.iter().map(i64::to_string).collect();
    out["numIssues"] = issues.into();
    Ok(out)
}
