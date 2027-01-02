//! Looks up books, authors and covers, and fills in details of a book from the best result.
use crate::db::{db, now};
use crate::http::{json, json_code, Req, Res};
use crate::json::{num, obj, same, truthy, Obj, J};
use crate::library::{self, author_names};
use crate::providers::{self, author_by_asin as by_asin, author_by_name as by_name};
use crate::tasks::{self, Task};
use crate::util::{is_valid_asin, levenshtein, similarity};
use crate::{covers, custom_providers, debug, error, info, items, rss, scan, settings, util, warn};
use anyhow::Result;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::Notify;
use unicode_normalization::UnicodeNormalization;

// Titles and names in a form that can be compared

fn plain(text: &str) -> String {
    text.nfd().filter(|c| !matches!(*c as u32, 0x300..=0x36f)).collect::<String>().to_lowercase()
}

fn single_spaces(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_title(title: &str, keep_subtitle: bool) -> String {
    static BRACKETS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\([^)]*\)").expect("fixed pattern"));
    let title = single_spaces(title);
    let main = [": ", " - "].iter().find_map(|mark| title.split_once(mark)).map_or(title.as_str(), |(main, _)| main.trim());
    let wanted = if keep_subtitle { title.as_str() } else { main };
    plain(&single_spaces(&BRACKETS.replace_all(wanted, "")).replace('\'', ""))
}

/// "J.R.R. Tolkien" => "j. r.r. tolkien", "John B. Smith" => "john smith"
fn clean_author(name: &str) -> String {
    static INITIALS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([a-z])\.([a-z])").expect("fixed pattern"));
    static ET_AL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r" et al\.?( |$)").expect("fixed pattern"));
    let name = INITIALS.replace_all(&plain(&single_spaces(name)), "$1. $2").into_owned();
    let words: Vec<&str> = name.split(' ').collect();
    let is_initial = |w: &str| w.trim_end_matches('.').len() == 1 && w.len() <= 2 && w.as_bytes()[0].is_ascii_lowercase();
    let letter = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let ends_as_word = |w: &str| w.len() >= 2 && w.bytes().rev().take(2).all(letter);
    let starts_as_word = |w: &str| w.len() >= 2 && w.bytes().take(2).all(letter);
    let mut out: Vec<&str> = vec![];
    let mut i = 0;
    while i < words.len() {
        // Initials in the middle go
        let run = words[i..].iter().take_while(|w| is_initial(w)).count();
        let between = run > 0 && out.last().is_some_and(|w| ends_as_word(w)) && words.get(i + run).is_some_and(|w| starts_as_word(w));
        if !between {
            out.push(words[i]);
        }
        i += if between { run } else { 1 };
    }
    ET_AL.replace_all(&out.join(" "), "$1").into_owned()
}

/// Other forms of a title that are worth a search: without the author, the format, a number and so on
fn title_candidates(parts: &[&str], author: &str) -> Vec<String> {
    static CHANGES: LazyLock<Vec<(Regex, &str, bool)>> = LazyLock::new(|| {
        [
            (r"(: |[,;_]| by ).*", "", true),
            (r"(^| )\d+k(bps)?( |$)", " ", false),
            (r" (2nd|3rd|\d+th)\s+ed(\.|ition)?", "", true),
            (r"(^| |\.)(m4b|m4a|mp3)( |$)", "", true),
            (r" a novel.*$", "", true),
            (r"(^| )(un)?abridged( |$)", " ", true),
            (r"^\d+ | \d+$", "", true),
        ]
        .into_iter()
        .map(|(pattern, with, all)| (Regex::new(pattern).expect("fixed pattern"), with, all))
        .collect()
    });
    let without_author = |title: &str| {
        if author.is_empty() {
            return title.to_string();
        }
        let clean = clean_author(title);
        let Ok(pattern) = Regex::new(&format!("(?:^| by | |){}( |$)", regex::escape(author))) else { return title.to_string() };
        let without = pattern.replace_all(&clean, "$1").into_owned();
        if without == clean { title.to_string() } else { without.trim().to_string() }
    };
    // Text, how late it is tried, and which part of the title it is from
    let mut found: Vec<(String, u8, usize)> = vec![];
    let mut add = |text: &str, priority: u8, position: usize| match found.iter_mut().find(|(t, _, _)| t == text) {
        Some(known) => (known.1, known.2) = (priority, position),
        None => found.push((text.to_string(), priority, position)),
    };
    for (position, part) in parts.iter().enumerate() {
        let title = clean_title(&without_author(part), false);
        let title = title.trim();
        if title.is_empty() {
            continue;
        }
        let mut short = title.to_string();
        for (pattern, with, all) in CHANGES.iter() {
            let next = if *all { pattern.replace_all(&short, *with) } else { pattern.replace(&short, *with) };
            short = next.trim().to_string();
        }
        add(title, (short != title) as u8, position);
        if short != title && !short.is_empty() {
            add(&short, 0, position);
        }
    }
    let only_digits = |t: &str| t.bytes().all(|b| b.is_ascii_digit());
    found.sort_by_key(|(text, priority, position)| (only_digits(text), *priority, *position));
    found.into_iter().map(|(text, _, _)| text).collect()
}

/// The name as Audible writes it, if it is an author there
async fn known_author(name: &str) -> Option<String> {
    for found in providers::authors_by_name(name, "").await.iter().take(11) {
        let clean = clean_author(found.s("name"));
        if clean.is_empty() {
            continue;
        }
        if clean.contains(name) {
            return Some(name.to_string());
        }
        if name.contains(&clean) || levenshtein(&clean, name) <= 2 {
            return Some(clean);
        }
    }
    None
}

/// Leaves out results with another title or author
fn is_close(book: &Value, title: &str, author: &str, limit: usize) -> bool {
    let (wanted, clean) = (clean_title(title, false), clean_title(book.s("title"), false));
    let title_distance = levenshtein(&clean, title);
    let has_title = (wanted.len() > 4 && clean.contains(&wanted)) || (title.len() > 4 && book.s("title").contains(title));
    if !has_title && title_distance > limit {
        return false;
    }
    let (mut possible, mut total) = (book.s("title").chars().count(), title_distance);
    if !author.is_empty() {
        let name = book.s("author");
        let (wanted, clean) = (clean_author(author), clean_author(name));
        let distance = if name.is_empty() { author.chars().count() } else { levenshtein(&clean, &wanted).min(levenshtein(name, author)) };
        let has_author = (wanted.len() > 4 && clean.contains(&wanted)) || (author.len() > 4 && name.contains(author));
        if !has_author && distance > limit {
            return false;
        }
        possible += name.chars().count();
        total += distance;
    }
    possible >= 5 || total == 0
}

async fn run(provider: &str, title: &str, author: &str, asin: &str, limit: usize) -> Vec<Value> {
    let fits = |book: &Value| is_close(book, title, author, limit);
    let mut books = providers::search(provider, title, author, asin, fits).await;
    if provider == "openlibrary" {
        let distance = |b: &Value| levenshtein(&clean_title(b.s("title"), false), title) + if author.is_empty() { 0 } else { levenshtein(b.s("author"), author) };
        books.sort_by_key(distance);
    }
    books
}

pub struct Search<'a> {
    pub provider: &'a str,
    pub title: &'a str,
    pub author: &'a str,
    pub isbn: &'a str,
    pub asin: &'a str,
    /// Letters that may be different
    pub limit: usize,
    /// Tries with other forms of the title
    pub more_tries: usize,
}

impl Default for Search<'_> {
    fn default() -> Self {
        Search { provider: "google", title: "", author: "", isbn: "", asin: "", limit: 4, more_tries: 5 }
    }
}

/// Searches, with other forms of the title if nothing is found. With an item, results get a "matchConfidence".
pub async fn search(wanted: &Search<'_>, item: Option<&Obj>) -> Vec<Value> {
    static BRACKETS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[[^\]]*\]|\([^)]*\)|\{[^}]*\}|_").expect("fixed pattern"));
    static DASHES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r" - | -|- ").expect("fixed pattern"));
    if wanted.provider.starts_with("custom-") {
        return providers::custom(wanted.provider, wanted.title, wanted.author, wanted.isbn).await.unwrap_or_else(|err| {
            error!("Error searching Custom provider '{}': {err:#}", wanted.provider);
            vec![]
        });
    }
    if wanted.title.is_empty() {
        return vec![];
    }
    let cut = |text: &str| text.chars().take(500).collect::<String>();
    let (title, author) = (cut(wanted.title), cut(wanted.author));
    let (mut used_title, mut used_author) = (title.clone(), author.clone());
    let mut books = run(wanted.provider, &title, &author, wanted.asin, wanted.limit).await;
    if books.is_empty() && wanted.more_tries > 0 {
        let spaced = BRACKETS.replace_all(title.trim(), " - ").to_lowercase();
        let parts: Vec<&str> = DASHES.split(&spaced).collect();
        let clean = clean_author(author.trim());
        let mut names: Vec<String> = vec![clean.clone()];
        names.extend(parts.iter().map(|p| clean_author(p).trim().to_string()));
        let mut authors: Vec<String> = vec![];
        for (i, name) in names.iter().enumerate().filter(|(_, n)| !n.is_empty()) {
            if !names[..i].contains(name) {
                authors.extend(known_author(name).await.filter(|n| !authors.contains(n)));
            }
        }
        if authors.is_empty() && !clean.is_empty() {
            let short = clean.split([',', '/', '-']).next().unwrap_or("").trim();
            authors.push(if short.is_empty() { clean.clone() } else { short.to_string() });
        }
        authors.push(String::new());
        let mut tries = 0;
        'all: for name in &authors {
            for candidate in title_candidates(&parts, name) {
                if candidate == title && *name == author {
                    continue;
                }
                tries += 1;
                if tries > wanted.more_tries {
                    break 'all;
                }
                books = run(wanted.provider, &candidate, name, wanted.asin, wanted.limit).await;
                (used_title, used_author) = (candidate, name.clone());
                if !books.is_empty() {
                    break 'all;
                }
            }
        }
    }
    if let Some(item) = item.filter(|_| wanted.provider.starts_with("audible")) {
        let minutes = Some(item["media"].f("duration") / 60.0).filter(|m| *m > 0.0);
        let by_asin = is_valid_asin(&title.to_uppercase());
        for book in &mut books {
            book["matchConfidence"] = num(if by_asin { 1.0 } else { confidence(book, minutes, &used_title, &used_author) });
        }
        if let Some(minutes) = minutes {
            let distance = |b: &Value| if b.f("duration") > 0.0 { (b.f("duration") - minutes).abs() } else { f64::INFINITY };
            books.sort_by(|a, b| distance(a).total_cmp(&distance(b)));
        }
    }
    books
}

/// How sure it is that a result is the book: mostly by its length
fn confidence(book: &Value, minutes: Option<f64>, title: &str, author: &str) -> f64 {
    let duration_score = match minutes.filter(|_| book.g("duration").is_number()).map(|m| (book.f("duration") - m).abs()) {
        None => 0.1,
        Some(d) if d <= 1.0 => 1.0,
        Some(d) if d <= 5.0 => 1.1 - 0.1 * d,
        Some(d) if d <= 10.0 => 1.2 - 0.12 * d,
        Some(_) => 0.0,
    };
    let keep = title.contains(": ") || title.contains(" - ");
    let mut found = clean_title(book.s("title"), keep);
    if let Some(subtitle) = book.opt("subtitle").filter(|_| keep) {
        found += &format!(": {subtitle}");
    }
    let title_score = similarity(&clean_title(title, keep), &found);
    let (wanted, name) = (clean_author(author), clean_author(book.s("author")));
    let author_score = if wanted.is_empty() {
        1.0
    } else {
        name.split(',').map(str::trim).filter(|p| !p.is_empty()).map(|p| similarity(&wanted, p)).chain(Some(&name).filter(|n| !n.trim_matches([',', ' ']).is_empty()).map(|n| similarity(&wanted, n))).fold(0.0, f64::max)
    };
    (0.7 * duration_score + 0.2 * title_score + 0.1 * author_score).clamp(0.0, 1.0)
}

fn covers_in(results: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for result in results {
        for url in result.strings("covers").into_iter().chain(result.opt("cover").map(str::to_string)) {
            if !out.contains(&url) {
                out.push(url);
            }
        }
    }
    out
}

fn providers_for(name: &str) -> Vec<&str> {
    match name {
        "all" => providers::ALL.iter().map(|(name, _)| *name).collect(),
        "best" => vec!["google", "fantlab", "audible"],
        one => vec![one],
    }
}

pub async fn find_covers(provider: &str, title: &str, author: &str, limit: usize) -> Vec<String> {
    let mut results = vec![];
    for provider in providers_for(provider) {
        results.extend(search(&Search { provider, title, author, limit, ..Default::default() }, None).await);
    }
    covers_in(&results)
}

pub async fn author_by_asin(asin: &str, region: &str) -> Option<Value> {
    by_asin(asin, region).await
}
pub async fn author_by_name(name: &str, region: &str) -> Option<Value> {
    by_name(name, region).await
}

// Covers that appear on the page one after the other

static SEARCHES: LazyLock<Mutex<HashMap<String, Arc<Notify>>>> = LazyLock::new(Default::default);

pub fn cancel_cover_search(id: &str) -> bool {
    match SEARCHES.lock().remove(id) {
        Some(stop) => {
            stop.notify_waiters();
            true
        }
        None => false,
    }
}

pub async fn search_covers_live(wanted: Value, send: impl Fn(&str, Value)) {
    let id = wanted.str("requestId");
    let stop = Arc::new(Notify::new());
    {
        let mut searches = SEARCHES.lock();
        if searches.contains_key(&id) {
            return warn!("[CoverSearchManager] Search with requestId {id} already exists");
        }
        searches.insert(id.clone(), stop.clone());
    }
    let (title, author) = (wanted.s("title"), wanted.s("author"));
    let is_podcast = wanted.b("podcast");
    let names = if is_podcast { vec!["itunes"] } else { providers_for(wanted.opt("provider").unwrap_or("google")) };
    let one = |provider: String| {
        let (send, id) = (&send, &id);
        async move {
            let work = async {
                if is_podcast { providers::podcasts(title, "").await } else { search(&Search { provider: &provider, title, author, ..Default::default() }, None).await }
            };
            match tokio::time::timeout(Duration::from_secs(10), work).await {
                Ok(results) => {
                    let covers = covers_in(&results);
                    if !covers.is_empty() {
                        send("cover_search_result", json!({ "requestId": id, "provider": provider, "total": covers.len(), "covers": covers }));
                    }
                }
                Err(_) => send("cover_search_provider_error", json!({ "requestId": id, "provider": provider, "error": "Provider timeout" })),
            }
        }
    };
    let all: Vec<_> = names.iter().map(|n| one(n.to_string())).collect();
    tokio::select! {
        _ = futures_util::future::join_all(all) => {
            SEARCHES.lock().remove(&id);
            send("cover_search_complete", json!({ "requestId": id }));
        }
        _ = stop.notified() => info!("[CoverSearchManager] Search {id} was cancelled"),
    }
}

// Quick match

/// Details of the best result. `options`: provider, title, author, isbn, asin, overrideCover, overrideDetails.
pub async fn quick_match(item: &Obj, options: &Obj) -> Result<Value> {
    let media = &item["media"];
    let podcast = library::is_podcast(item);
    let provider = options.opt("provider").unwrap_or("google");
    let prefer = settings::server().b("scannerPreferMatchedMetadata") && !options.contains_key("overrideCover") && !options.contains_key("overrideDetails");
    let (new_cover, override_details) = (prefer || options.b("overrideCover"), prefer || options.b("overrideDetails"));
    let pick = |key: &str| options.opt(key).unwrap_or(media.s(key)).to_string();
    let title = pick("title");
    let names = author_names(media);
    let results = if podcast {
        providers::podcasts(&title, "").await
    } else {
        let (isbn, asin) = (pick("isbn"), pick("asin"));
        search(&Search { provider, title: &title, author: options.opt("author").unwrap_or(&names), isbn: &isbn, asin: &asin, more_tries: 2, ..Default::default() }, Some(item)).await
    };
    let Some(found) = results.first() else { return Ok(json!({ "warning": format!("No {provider} match found") })) };
    let mut set = Obj::new();
    let mut updated = false;
    if let Some(url) = found.opt("cover").filter(|_| new_cover || !media.b("coverPath")) {
        match covers::download(url, item.s("id"), covers::item_folder(item), false).await {
            Ok(path) => {
                set.insert("coverPath".into(), path.into());
                updated = true;
            }
            Err(err) => warn!("[Scanner] Match cover \"{url}\" failed to use: {err}"),
        }
    }
    let may_set = |key: &str| override_details || !truthy(media.g(key)) || media.g(key).as_array().is_some_and(Vec::is_empty);
    let as_list = |value: &Value| -> Value {
        match value {
            Value::String(text) => text.split(',').map(str::trim).filter(|v| !v.is_empty()).collect(),
            other => other.clone(),
        }
    };
    let keys: &[(&str, &str)] = if podcast {
        &[
            ("title", "title"), ("artistName", "author"), ("genres", "genres"), ("id", "itunesId"), ("pageUrl", "itunesPageURL"), ("artistId", "itunesArtistId"), ("releaseDate", "releaseDate"), ("cover", "imageURL"),
            ("feedUrl", "feedURL"), ("descriptionPlain", "description"),
        ]
    } else {
        &[
            ("title", "title"), ("subtitle", "subtitle"), ("description", "description"), ("narrator", "narrators"), ("publisher", "publisher"), ("publishedYear", "publishedYear"), ("genres", "genres"), ("tags", "tags"),
            ("language", "language"), ("explicit", "explicit"), ("abridged", "abridged"), ("asin", "asin"), ("isbn", "isbn"),
        ]
    };
    for (from, to) in keys {
        let value = found.g(from);
        if !truthy(value) || value.as_array().is_some_and(Vec::is_empty) || !may_set(to) {
            continue;
        }
        let value = match *to {
            "narrators" | "genres" | "tags" => as_list(value),
            _ if value.is_number() => value.to_string().into(),
            _ => value.clone(),
        };
        if !same(media.g(to), &value) {
            set.insert(to.to_string(), value);
        }
    }
    if let Some(title) = set.opt("title") {
        let sort = util::title_ignore_prefix(title);
        set.insert("titleIgnorePrefix".into(), sort.into());
    }
    let library_id = item.s("libraryId");
    if !podcast {
        if found.b("author") && (override_details || names.is_empty()) {
            let names: Vec<String> = found.s("author").split(',').map(str::trim).filter(|a| !a.is_empty()).map(str::to_string).collect();
            let linked = items::set_authors(media, &names, library_id)?;
            updated |= linked.changed;
            items::remove_empty_authors(&linked.removed)?;
        }
        if !found.arr("series").is_empty() && (override_details || media.arr("series").is_empty()) {
            let series: Vec<Value> = found.arr("series").iter().filter(|s| s.opt("series").is_some()).map(|s| json!({ "name": s["series"], "sequence": s.opt("sequence") })).collect();
            let linked = items::set_series(media, &series, library_id)?;
            updated |= linked.changed;
            items::remove_empty_series(&linked.removed)?;
        }
    }
    updated |= !set.is_empty();
    if !updated {
        return Ok(json!({ "updated": false, "libraryItem": library::expanded_json(item) }));
    }
    let feed = set.opt("feedURL").or(media.opt("feedURL")).unwrap_or("").to_string();
    db().update(if podcast { "podcasts" } else { "books" }, media.s("id"), set)?;
    if podcast && !feed.is_empty() {
        match_episodes(item, &feed, override_details).await?;
    }
    let item = items::item_changed(item.s("id"))?;
    Ok(json!({ "updated": true, "libraryItem": library::expanded_json(&item) }))
}

/// Fills in details of episodes that were not downloaded by this program. Returns how many have changed.
pub async fn match_episodes(item: &Obj, feed_url: &str, override_details: bool) -> Result<i64> {
    let wanted: Vec<&Value> = item["media"].arr("podcastEpisodes").iter().filter(|e| !e.b("enclosureURL")).collect();
    if wanted.is_empty() {
        return Ok(0);
    }
    let Some(feed) = rss::get(feed_url, false).await else {
        error!("[Scanner] quickMatchPodcastEpisodes: Unable to quick match episodes feed not found for \"{feed_url}\"");
        return Ok(0);
    };
    let mut count = 0;
    for episode in wanted {
        let Some(found) = rss::similar(rss::episodes(&feed)?, episode.s("title"), 0.1).first().copied() else { continue };
        let file = found.g("enclosure");
        let mut set = obj(json!({
            "title": found.s("title"), "subtitle": found.s("subtitle"), "description": found.s("description"), "enclosureURL": file.opt("url"), "enclosureSize": file.g("length"), "enclosureType": file.opt("type"),
            "episode": found.s("episode"), "episodeType": found.opt("episodeType").unwrap_or("full"), "season": found.s("season"), "pubDate": found.s("pubDate"), "publishedAt": found.g("publishedAt")
        }));
        set.retain(|key, value| truthy(value) && !same(episode.g(key), value) && (override_details || !truthy(episode.g(key))));
        if !set.is_empty() {
            db().update("podcastEpisodes", episode.s("id"), set)?;
            count += 1;
        }
    }
    if count > 0 {
        info!("[Scanner] quickMatchPodcastEpisodes: Updated {count} episodes for \"{}\"", item["media"].s("title"));
    }
    Ok(count)
}

/// Matches all books of a library
pub async fn match_library(library: Obj) {
    let (id, name) = (library.s("id"), library.s("name"));
    if library.s("mediaType") == "podcast" {
        return error!("[Scanner] matchLibraryItems: Match all not supported for podcasts yet");
    }
    let Some(running) = scan::begin(id) else {
        return error!("[Scanner] Library \"{name}\" is already scanning");
    };
    let mut task = Task::start("library-match-all", tasks::text(format!("Matching books in \"{name}\""), "MessageTaskMatchingBooksInLibrary", &[name]), Value::Null, true, json!({ "libraryId": id }), None);
    let ids = db().texts("SELECT id FROM libraryItems WHERE libraryId = ? ORDER BY createdAt, id", crate::p![id]).unwrap_or_default();
    let settings = &library["settings"];
    let options = obj(json!({ "provider": library.g("provider") }));
    let (mut updated, mut cancelled) = (0, false);
    for (i, item_id) in ids.iter().enumerate() {
        if scan::is_cancelled(id) {
            cancelled = true;
            break;
        }
        let Ok(Some(item)) = library::load_item(item_id) else { continue };
        let book = &item["media"];
        if (book.b("asin") && settings.b("skipMatchingMediaWithAsin")) || (book.b("isbn") && settings.b("skipMatchingMediaWithIsbn")) {
            continue;
        }
        debug!("[Scanner] matchLibraryItems: Quick matching \"{}\" ({} of {})", book.s("title"), i + 1, ids.len());
        match quick_match(&item, &options).await {
            Ok(result) if result.b("warning") => warn!("[Scanner] matchLibraryItems: Match warning {} for library item \"{}\"", result.s("warning"), book.s("title")),
            Ok(result) => updated += result.b("updated") as i64,
            Err(err) => error!("[Scanner] matchLibraryItems: \"{}\": {err:#}", book.s("title")),
        }
    }
    drop(running);
    if ids.is_empty() {
        return task.fail(tasks::text("No items found", "MessageNoItemsFound", &[]));
    }
    let elapsed = now() - task.started_at();
    let text = if updated > 0 { format!("{updated} updated") } else { "No changes needed".into() };
    let text = format!("{text} ({})", util::elapsed_pretty(elapsed as f64 / 1000.0));
    task.set("scanResults", json!({ "added": 0, "updated": updated, "missing": 0, "elapsed": elapsed, "text": text }));
    task.finish(cancelled.then(|| tasks::text("Task canceled by user", "MessageTaskCanceledByUser", &[])));
}

// API

fn problem(message: &str, status: u16) -> Res {
    json_code(status, json!({ "error": message }))
}

fn too_long(req: &Req, names: &[&str]) -> Option<String> {
    names.iter().find(|n| req.q(n).len() > 1000).map(|n| format!("Query parameter \"{n}\" is too long"))
}

pub async fn books(req: Req) -> Res {
    if let Some(message) = too_long(&req, &["provider", "title", "author", "id"]) {
        return problem(&message, 400);
    }
    let item = match req.q("id") {
        "" => None,
        id => match library::load_item(id)?.filter(|i| req.user().can_see_item(i)) {
            Some(item) => Some(item),
            None => return problem(&format!("library item \"{id}\" not found"), 404),
        },
    };
    let provider = if req.q("provider").is_empty() { "google" } else { req.q("provider") };
    json(search(&Search { provider, title: req.q("title"), author: req.q("author"), ..Default::default() }, item.as_ref()).await)
}

pub async fn covers_api(req: Req) -> Res {
    if let Some(message) = too_long(&req, &["provider", "title", "author"]) {
        return problem(&message, 400);
    }
    if !req.query.contains_key("title") {
        return problem("Query parameter \"title\" is required", 400);
    }
    let provider = if req.q("provider").is_empty() { "google" } else { req.q("provider") };
    let results = if req.flag("podcast") { covers_in(&providers::podcasts(req.q("title"), "").await) } else { find_covers(provider, req.q("title"), req.q("author"), 4).await };
    json(json!({ "results": results }))
}

pub async fn podcasts(req: Req) -> Res {
    if !req.query.contains_key("term") {
        return problem("Query parameter \"term\" is required", 400);
    }
    json(providers::podcasts(req.q("term"), if req.q("country").is_empty() { "us" } else { req.q("country") }).await)
}

pub async fn author(req: Req) -> Res {
    if !req.query.contains_key("q") {
        return problem("Query parameter \"q\" is required", 400);
    }
    json(author_by_name(req.q("q"), "").await)
}

pub async fn chapters(req: Req) -> Res {
    let asin = req.q("asin").to_uppercase();
    if !is_valid_asin(&asin) {
        return json(json!({ "error": "Invalid ASIN", "stringKey": "MessageInvalidAsin" }));
    }
    let region = if req.q("region").is_empty() { "us".to_string() } else { req.q("region").to_lowercase() };
    match providers::chapters_by_asin(&asin, &region).await.filter(truthy) {
        Some(chapters) => json(chapters),
        None => json(json!({ "error": "Chapters not found", "stringKey": "MessageChaptersNotFound" })),
    }
}

pub async fn all_providers(_: Req) -> Res {
    let one = |value: &str, text: &str| json!({ "value": value, "text": text });
    let custom = custom_providers::all()?;
    let own = |kind: &'static str| custom.iter().filter(move |p| p.s("mediaType") == kind).map(|p| json!({ "value": format!("custom-{}", p.s("id")), "text": p["name"] }));
    let built_in = || providers::ALL.iter().map(|(value, text)| one(value, text));
    let books: Vec<Value> = built_in().filter(|p| p["value"] != "audiobookcovers").chain(own("book")).collect();
    let covers: Vec<Value> = std::iter::once(one("best", "Best")).chain(built_in()).chain(own("book")).chain(std::iter::once(one("all", "All"))).collect();
    let podcasts: Vec<Value> = std::iter::once(one("itunes", "iTunes")).chain(own("podcast")).collect();
    json(json!({ "providers": { "books": books, "booksCovers": covers, "podcasts": podcasts } }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authors() {
        assert_eq!(clean_author("John B. C. Smith"), "john smith");
        assert_eq!(clean_author("J.K. Rowling"), "j. k. rowling");
        assert_eq!(clean_author("Émile  Zola et al."), "emile zola");
        assert_eq!(clean_author("A. B"), "a. b");
    }

    #[test]
    fn titles() {
        assert_eq!(clean_title("The Book: A Subtitle (Unabridged)", false), "the book");
        assert_eq!(clean_title("Don't  Stop - Now", true), "dont stop - now");
        let found = title_candidates(&["jane doe", "my book 64kbps", "2"], "jane doe");
        assert_eq!(found, ["my book", "my book 64kbps", "2"]);
        assert_eq!(title_candidates(&["my book by jane doe"], "jane doe"), ["my book"]);
    }

    #[test]
    fn scores() {
        let book = json!({ "title": "My Book", "author": "Jane Doe, Joe Roe", "duration": 100 });
        assert!(confidence(&book, Some(100.5), "my book", "jane doe") > 0.999);
        assert!(confidence(&book, Some(200.0), "my book", "jane doe") < 0.31);
        assert!(is_close(&book, "my book", "jane doe", 4) && !is_close(&book, "another title", "jane doe", 4) && !is_close(&book, "my book", "somebody else", 4));
    }
}
