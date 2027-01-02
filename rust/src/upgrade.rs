//! Replacing a book with a better copy. The book keeps its id, and with it progress, bookmarks, lists and links,
//! also if the new copy is in another folder or has other files.
use crate::cfg::metadata_path;
use crate::db::db;
use crate::json::{num, obj, Obj, J};
use crate::scan::ScanLog;
use crate::work::STEP;
use crate::util::{basename, format_of, is_same_or_sub_path, AUDIO_TYPES};
use crate::{covers, error, feeds, files, items, library, p, playback, share, socket};
use anyhow::Result;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::LazyLock;
use unicode_normalization::UnicodeNormalization;

/// Progress below this is only a first look at a file
const BARELY_STARTED: f64 = 60.0;

fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("fixed pattern")
}

/// Lower case letters and numbers, without accents
fn normalize(text: &str) -> String {
    let text: String = text.nfkd().filter(|c| !matches!(*c as u32, 0x300..=0x36f)).collect::<String>().to_lowercase();
    let text = text.replace(['\'', '’', '`'], "").replace('&', " and ");
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

/// A title without the words that only say how the copy was made
fn normalize_title(title: &str) -> String {
    static YEAR: LazyLock<Regex> = LazyLock::new(|| pattern(r"[(\[{]\s*(19|20)\d{2}\s*[)\]}]"));
    static COPY: LazyLock<Regex> = LazyLock::new(|| pattern(r"\b(unabridged|audiobook|audio book|retail|m4b|m4a|mp3|flac|aac|opus|\d{2,3} ?kbps)\b"));
    let words = COPY.replace_all(&normalize(&YEAR.replace_all(title, " ")), " ").split_whitespace().collect::<Vec<_>>().join(" ");
    let short = ["the ", "a ", "an "].iter().find_map(|w| words.strip_prefix(w)).filter(|w| !w.is_empty()).unwrap_or(&words);
    if short.is_empty() { normalize(title) } else { short.to_string() }
}

/// "J. R. R. Tolkien" and "J.R.R. Tolkien" are the same
fn normalize_name(name: &str) -> String {
    normalize(name).replace(' ', "")
}

fn numbers_in(text: &str) -> Vec<u64> {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| pattern(r"\d+"));
    let mut out: Vec<u64> = NUMBER.find_iter(&normalize(text)).filter_map(|m| m.as_str().parse().ok()).collect();
    out.sort();
    out
}

/// "en" and "eng" can be the same. "en" and "english" are not compared.
fn is_other_language(a: &str, b: &str) -> bool {
    let first = |text: &str| normalize(text).split(' ').next().unwrap_or("").to_string();
    let (a, b) = (first(a), first(b));
    if a.is_empty() || b.is_empty() || (a.len() <= 3) != (b.len() <= 3) {
        return false;
    }
    let same_code = a.len() <= 3 && a.chars().take(2).eq(b.chars().take(2));
    a != b && !same_code
}

#[derive(Clone, Default, Debug)]
pub struct Identity {
    pub title: String,
    pub subtitle: String,
    pub asin: String,
    pub language: String,
    pub duration: f64,
    pub abridged: bool,
    pub narrators: Vec<String>,
    pub authors: Vec<String>,
    /// Name and number
    pub series: Vec<(String, String)>,
}

impl Identity {
    fn of(book: &Value) -> Identity {
        Identity {
            title: book.str("title"),
            subtitle: book.str("subtitle"),
            asin: book.str("asin"),
            language: book.str("language"),
            duration: book.f("duration"),
            abridged: book.b("abridged"),
            narrators: book.strings("narrators"),
            authors: book.arr("authors").iter().map(|a| a.str("name")).collect(),
            series: book.arr("series").iter().map(|s| (s.str("name"), s.g("bookSeries").str("sequence"))).collect(),
        }
    }
    fn full_title(&self) -> String {
        normalize_title(&[&self.title, &self.subtitle].into_iter().filter(|t| !t.is_empty()).map(String::as_str).collect::<Vec<_>>().join(" "))
    }
}

fn clean_id(id: &str) -> String {
    id.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_uppercase()
}

/// If two entries are the same book in two copies. In doubt they are not. Ok and Err have the reason.
pub fn compare(missing: &Identity, found: &Identity) -> Result<&'static str, &'static str> {
    let names = |list: &[String]| -> Vec<String> { list.iter().map(|n| normalize_name(n)).filter(|n| !n.is_empty()).collect() };
    let common = |a: &[String], b: &[String]| a.iter().any(|x| b.contains(x));
    let (missing_asin, found_asin) = (clean_id(&missing.asin), clean_id(&found.asin));
    let same_asin = !missing_asin.is_empty() && missing_asin == found_asin;
    let (missing_full, found_full) = (missing.full_title(), found.full_title());
    if missing.title.is_empty() || found.title.is_empty() {
        return Err("no title");
    }
    if !same_asin && normalize_title(&missing.title) != normalize_title(&found.title) && missing_full != found_full {
        return Err("different title");
    }
    if !same_asin && !common(&names(&missing.authors), &names(&found.authors)) {
        return Err("different author");
    }
    let (missing_numbers, found_numbers) = (numbers_in(&missing_full), numbers_in(&found_full));
    if !missing_numbers.is_empty() && !found_numbers.is_empty() && missing_numbers != found_numbers {
        return Err("different number in the title");
    }
    for (name, sequence) in &missing.series {
        let other = found.series.iter().find(|(n, _)| normalize_title(n) == normalize_title(name));
        if other.is_some_and(|(_, other)| !other.is_empty() && !sequence.is_empty() && normalize(other) != normalize(sequence)) {
            return Err("different number in the series");
        }
    }
    if same_asin {
        return Ok("same ASIN");
    }
    if is_other_language(&missing.language, &found.language) {
        return Err("different language");
    }
    if missing.abridged != found.abridged {
        return Err("abridged and unabridged");
    }
    let (missing_narrators, found_narrators) = (names(&missing.narrators), names(&found.narrators));
    let same_narrator = common(&missing_narrators, &found_narrators);
    if !missing_narrators.is_empty() && !found_narrators.is_empty() && !same_narrator {
        return Err("different narrator");
    }
    let (missing_subtitle, found_subtitle) = (normalize_title(&missing.subtitle), normalize_title(&found.subtitle));
    let other_subtitle = missing_full != found_full && missing_subtitle != found_subtitle;
    if other_subtitle && !missing_subtitle.is_empty() && !found_subtitle.is_empty() {
        return Err("different subtitle");
    }
    if missing.duration > 0.0 && found.duration > 0.0 {
        if found.duration < missing.duration * 0.8 {
            return Err("much shorter");
        }
        let close = (found.duration - missing.duration).abs() <= missing.duration * 0.05;
        if !missing_asin.is_empty() && !found_asin.is_empty() && !same_narrator && !close {
            return Err("different ASIN and length");
        }
        if other_subtitle && !close {
            return Err("subtitle in one of them and different length");
        }
    } else if other_subtitle {
        return Err("subtitle in one of them and unknown length");
    }
    Ok("same title and author")
}

/// The same place in a copy with another length
fn map_position(time: f64, old: f64, new: f64) -> f64 {
    if time <= 0.0 {
        0.0
    } else if new <= 0.0 || time < new {
        time
    } else if old > time {
        time / old * new
    } else {
        new
    }
}

/// Chapters for a new copy: the saved ones if they fit, as they may be corrected by hand
pub fn choose_chapters(saved: &[Value], from_audio: &[Value], duration: f64) -> Vec<Value> {
    let difference = (saved.last().map_or(0.0, |c| c.f("end")) - duration).abs();
    let fits = !saved.is_empty() && difference <= 2.0 && from_audio.len() <= saved.len();
    if !fits && !from_audio.is_empty() {
        return from_audio.to_vec();
    }
    if !fits && (saved.is_empty() || difference > (duration * 0.01).max(2.0)) {
        return vec![];
    }
    let mut kept: Vec<Value> = saved.iter().filter(|c| c.f("start") < duration).cloned().collect();
    let last = kept.len().saturating_sub(1);
    for (i, chapter) in kept.iter_mut().enumerate() {
        let end = if i == last { duration } else { chapter.f("end").min(duration) };
        chapter["id"] = i.into();
        chapter["end"] = num(end);
    }
    kept
}

/// Files of another kind with the same length were put next to the old ones
pub fn is_second_copy(before: &[&Value], added: &[&Value]) -> bool {
    let ext = |f: &Value| f.g("metadata").s("ext").to_lowercase();
    let total = |files: &[&Value]| files.iter().map(|f| f.f("duration")).sum::<f64>();
    if before.is_empty() || added.is_empty() || added.iter().any(|a| before.iter().any(|b| ext(a) == ext(b))) {
        return false;
    }
    let (old, new) = (total(before), total(added));
    old > 0.0 && new > 0.0 && (new - old).abs() <= (old * 0.02).max(5.0)
}

// Finding the new copy

struct Available {
    item_id: String,
    path: String,
    identity: Identity,
}

/// What two copies of a book have in common: title, title with subtitle, or ASIN
fn keys_of(book: &Identity) -> Vec<String> {
    let mut out = vec![format!("t:{}", normalize_title(&book.title)), format!("f:{}", book.full_title())];
    let asin = clean_id(&book.asin);
    if !asin.is_empty() {
        out.push(format!("a:{asin}"));
    }
    out
}

/// Finds the few books that are worth a close look
#[derive(Default)]
struct Index(HashMap<String, Vec<usize>>);

impl Index {
    fn add(&mut self, at: usize, book: &Identity) {
        for key in keys_of(book) {
            self.0.entry(key).or_default().push(at);
        }
    }
    fn find(&self, book: &Identity) -> BTreeSet<usize> {
        keys_of(book).iter().filter_map(|key| self.0.get(key)).flatten().copied().collect()
    }
}

/// Books of a library that can be played
fn available_books(library_id: &str) -> Result<Vec<Available>> {
    let mut rows = db().all(
        "SELECT li.id AS item, li.path, b.id, b.title, b.subtitle, b.asin, b.language, b.duration, b.abridged, b.narrators FROM libraryItems li JOIN books b ON b.id = li.mediaId \
         WHERE li.libraryId = ? AND li.mediaType = 'book' AND coalesce(li.isMissing, 0) = 0 AND coalesce(li.isInvalid, 0) = 0 AND b.duration > 0",
        p![library_id],
    )?;
    library::add_people(&mut rows.iter_mut().collect::<Vec<_>>())?;
    Ok(rows.into_iter().map(|row| Available { item_id: row.str("item"), path: row.str("path"), identity: Identity::of(&row.into()) }).collect())
}

/// If the files are really gone, and not only the drive
fn are_files_gone(item: &Obj, reachable: &mut HashMap<String, bool>) -> Result<bool> {
    let folder_id = item.str("libraryFolderId");
    if !reachable.contains_key(&folder_id) {
        let folder = db().get("libraryFolders", &folder_id)?;
        let has_content = folder.is_some_and(|f| std::fs::read_dir(f.s("path")).is_ok_and(|mut entries| entries.next().is_some()));
        reachable.insert(folder_id.clone(), has_content);
    }
    if !reachable[&folder_id] {
        return Ok(false);
    }
    let path = item.s("path");
    if !files::exists(path) {
        return Ok(true);
    }
    Ok(!item.b("isFile") && !files::list_all(path).iter().any(|f| AUDIO_TYPES.contains(&format_of(&f.path).as_str())))
}

/// Links missing books with new copies. Returns how many.
pub async fn relink_missing(library: &Obj, log: &mut ScanLog) -> Result<i64> {
    let id = library.s("id");
    let allowed = library["settings"].get("relinkReplacedBooks").is_none_or(|v| v != false);
    if library.s("mediaType") != "book" || !allowed {
        return Ok(0);
    }
    let missing = library::load_items("li.libraryId = ? AND li.mediaType = 'book' AND li.isMissing = 1 ORDER BY li.createdAt", p![id])?;
    if missing.is_empty() {
        return Ok(0);
    }
    let mut reachable = HashMap::new();
    let mut available = available_books(id)?;
    let mut index = Index::default();
    available.iter().enumerate().for_each(|(i, book)| index.add(i, &book.identity));
    let mut count = 0;
    for item in missing {
        let book = &item["media"];
        if book.b("ebookFile") && book.arr("audioFiles").is_empty() {
            continue;
        }
        let identity = Identity::of(book);
        let mut matches: Vec<(usize, &str)> = index.find(&identity).into_iter().filter_map(|i| Some((i, compare(&identity, &available[i].identity).ok()?))).collect();
        if matches.len() > 1 && matches.iter().filter(|(_, why)| *why == "same ASIN").count() == 1 {
            matches.retain(|(_, why)| *why == "same ASIN");
        }
        let (at, reason) = match matches[..] {
            [] => continue,
            [only] => only,
            _ => {
                let paths: Vec<String> = matches.iter().map(|(i, _)| format!("\"{}\"", available[*i].path)).collect();
                log.info(format!("Missing book \"{}\" has {} possible replacements, so none was chosen: {}", identity.title, matches.len(), paths.join(", ")));
                continue;
            }
        };
        let found = &available[at];
        if playback::is_playing_now(&found.item_id) {
            log.info(format!("Replacement for missing book \"{}\" is being played. It will be linked in a later scan", identity.title));
            continue;
        }
        if !are_files_gone(&item, &mut reachable)? || !files::exists(&found.path) {
            continue;
        }
        let _turn = STEP.lock().await;
        match run(item.s("id"), &found.item_id, log, true) {
            Ok(Some(new_id)) => {
                if let Some(updated) = library::load_item(&new_id)? {
                    log.info(format!("Book \"{}\" was replaced ({reason}): \"{}\" => \"{}\"", identity.title, item.s("path"), updated.s("path")));
                    available[at] = Available { item_id: new_id, path: updated.str("path"), identity: Identity::of(&updated["media"]) };
                    index.add(at, &available[at].identity);
                }
                count += 1;
            }
            Ok(None) => {}
            Err(err) => error!("[BookUpgradeManager] Failed to link \"{}\" to \"{}\": {err:#}", identity.title, found.path),
        }
    }
    Ok(count)
}

/// Books that could be the new copy of a missing one, the best first. `query` are words that somebody has typed.
pub fn possible_replacements(item: &Obj, query: &str) -> Result<Vec<Value>> {
    let words_of = |text: &str| -> Vec<String> { normalize_title(text).split(' ').filter(|w| !w.is_empty()).map(str::to_string).collect() };
    let wanted = Identity::of(&item["media"]);
    let wanted_words = words_of(&wanted.title);
    let wanted_authors: Vec<String> = wanted.authors.iter().map(|a| normalize_name(a)).collect();
    let query = words_of(query);
    let mut out: Vec<(f64, Value)> = vec![];
    for book in available_books(item.s("libraryId"))? {
        let found = &book.identity;
        let words = words_of(&found.title);
        if !query.is_empty() {
            let mut all = words.clone();
            all.extend([&found.subtitle, &book.path].into_iter().chain(&found.authors).flat_map(|t| words_of(t)));
            let text = all.join(" ");
            if !query.iter().all(|w| text.contains(w.as_str())) {
                continue;
            }
        }
        let shared = words.iter().filter(|w| wanted_words.contains(w)).count();
        let mut score = if words.is_empty() || wanted_words.is_empty() { 0.0 } else { 2.0 * shared as f64 / (words.len() + wanted_words.len()) as f64 };
        if query.is_empty() && score <= 0.5 {
            continue;
        }
        if found.authors.iter().any(|a| wanted_authors.contains(&normalize_name(a))) {
            score += 0.5;
        }
        if compare(&wanted, found).is_ok() {
            score += 1.0;
        }
        out.push((score, json!({
            "libraryItemId": book.item_id, "path": book.path, "title": found.title, "subtitle": found.subtitle, "authors": found.authors, "narrators": found.narrators, "duration": num(found.duration), "score": score
        })));
    }
    out.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| crate::util::natural_cmp(a.1.s("title"), b.1.s("title"))));
    Ok(out.into_iter().take(20).map(|(_, book)| book).collect())
}

// Replacing

/// Gives the files of `replacement` to the missing book, chosen by hand
pub fn replace(missing_id: &str, replacement_id: &str, log: &mut ScanLog) -> Result<bool> {
    Ok(run(missing_id, replacement_id, log, false)?.is_some())
}

/// Makes one book of two. With `keep_oldest` the older entry stays, so that ids stay after going back to an older copy.
fn run(missing_id: &str, replacement_id: &str, log: &mut ScanLog, keep_oldest: bool) -> Result<Option<String>> {
    let (Some(missing), Some(replacement)) = (library::load_item(missing_id)?, library::load_item(replacement_id)?) else { return Ok(None) };
    let usable = missing_id != replacement_id && !library::is_podcast(&missing) && !library::is_podcast(&replacement) && missing["libraryId"] == replacement["libraryId"];
    if !usable || !missing.b("isMissing") || replacement.b("isMissing") {
        return Ok(None);
    }
    let keep_replacement = keep_oldest && replacement.i("createdAt") < missing.i("createdAt");
    let (item, other) = if keep_replacement { (&replacement, &missing) } else { (&missing, &replacement) };
    let (id, other_id) = (item.s("id"), other.s("id"));
    let (book, other_book) = (&item["media"], &other["media"]);
    let (book_id, other_book_id) = (book.s("id"), other_book.s("id"));
    let cover = cover_after(item, other)?;
    let users = db().transaction(|| {
        let users = move_user_data(item, other, replacement["media"].f("duration"))?;
        let mut row = obj(json!({ "isMissing": false, "isInvalid": false }));
        for key in ["libraryFolderId", "ino", "path", "relPath", "isFile", "mtime", "ctime", "birthtime", "size", "libraryFiles", "lastScan", "lastScanVersion"] {
            row.insert(key.into(), replacement.g(key).clone());
        }
        // The other item goes first, as two items can not have the same path
        db().delete("libraryItems", other_id)?;
        db().update("libraryItems", id, row)?;
        let mut set = obj(json!({ "coverPath": cover }));
        if !keep_replacement {
            set.insert("chapters".into(), choose_chapters(book.arr("chapters"), other_book.arr("chapters"), other_book.f("duration")).into());
            for key in ["audioFiles", "ebookFile", "duration"] {
                set.insert(key.into(), other_book.g(key).clone());
            }
        }
        for key in ["subtitle", "publishedYear", "publishedDate", "publisher", "description", "isbn", "asin", "language"] {
            if !book.b(key) && other_book.b(key) {
                set.insert(key.into(), other_book[key].clone());
            }
        }
        for key in ["narrators", "genres", "tags"] {
            if book.arr(key).is_empty() && !other_book.arr(key).is_empty() {
                set.insert(key.into(), other_book[key].clone());
            }
        }
        db().update("books", book_id, set)?;
        if book.arr("authors").is_empty() {
            db().exec("UPDATE bookAuthors SET bookId = ? WHERE bookId = ?", p![book_id, other_book_id])?;
        }
        if book.arr("series").is_empty() {
            db().exec("UPDATE bookSeries SET bookId = ? WHERE bookId = ?", p![book_id, other_book_id])?;
        }
        db().delete("books", other_book_id)?;
        Ok(users)
    })?;
    share::media_replaced(other_id);
    playback::item_replaced(other_id, id);
    feeds::close_of(other_id)?;
    covers::purge_cover(other_id);
    covers::purge_cover(id);
    files::remove(&metadata_path(&["items", other_id]));
    items::save_metadata_file(id)?;
    for author in other_book.arr("authors") {
        log.authors_changed.insert(author.str("id"));
        log.authors_removed.push(author.str("id"));
    }
    log.series_removed.extend(other_book.arr("series").iter().map(|s| s.str("id")));
    socket::emit_library("item_removed", json!({ "id": other_id, "libraryId": other["libraryId"] }), other.s("libraryId"));
    socket::emit_item_id("item_updated", id);
    refresh(&users)?;
    Ok(Some(id.to_string()))
}

/// The cover of the book that stays, or that of the other one
fn cover_after(item: &Obj, other: &Obj) -> Result<Option<String>> {
    if let Some(cover) = item["media"].opt("coverPath").filter(|c| files::exists(c)) {
        return Ok(Some(cover.to_string()));
    }
    let Some(cover) = other["media"].opt("coverPath").filter(|c| files::exists(c)) else { return Ok(None) };
    if !is_same_or_sub_path(&metadata_path(&["items", other.s("id")]), cover) {
        return Ok(Some(cover.to_string()));
    }
    let path = metadata_path(&["items", item.s("id"), basename(cover)]);
    std::fs::create_dir_all(crate::util::dirname(&path))?;
    std::fs::copy(cover, &path)?;
    Ok(Some(path))
}

fn use_second(first: &Obj, second: &Obj) -> bool {
    let barely = |p: &Obj| !p.b("isFinished") && p.f("currentTime") < BARELY_STARTED;
    if barely(first) != barely(second) { barely(first) } else { second.i("updatedAt") > first.i("updatedAt") }
}

/// Moves what people have done with `other` to `item`. Returns their ids.
fn move_user_data(item: &Obj, other: &Obj, duration: f64) -> Result<Vec<String>> {
    let (item_id, other_id) = (item.s("id"), other.s("id"));
    let (book_id, other_book_id) = (item["media"].s("id"), other["media"].s("id"));
    let mut users = BTreeSet::new();
    let progress_of = |book: &str| db().all("SELECT * FROM mediaProgresses WHERE mediaItemId = ?", p![book]);
    let mut kept = progress_of(book_id)?;
    for theirs in progress_of(other_book_id)? {
        users.insert(theirs.str("userId"));
        let at = kept.iter().position(|m| m["userId"] == theirs["userId"]);
        if at.is_some_and(|at| !use_second(&kept[at], &theirs)) {
            db().delete("mediaProgresses", theirs.s("id"))?;
            continue;
        }
        let mut theirs = theirs;
        theirs["extraData"] = Value::Object(obj(theirs["extraData"].clone()));
        theirs["extraData"]["libraryItemId"] = item_id.into();
        let mut set = obj(json!({ "mediaItemId": book_id, "extraData": theirs["extraData"] }));
        if let Some(mine) = at.map(|at| kept.remove(at)) {
            db().delete("mediaProgresses", mine.s("id"))?;
            if !theirs.b("ebookLocation") && mine.b("ebookLocation") {
                set.insert("ebookLocation".into(), mine["ebookLocation"].clone());
                set.insert("ebookProgress".into(), mine["ebookProgress"].clone());
            }
        }
        db().update_silent("mediaProgresses", theirs.s("id"), set)?;
        update_duration(&theirs, duration)?;
    }
    for mine in &kept {
        users.insert(mine.str("userId"));
        update_duration(mine, duration)?;
    }
    db().exec(
        "UPDATE playbackSessions SET mediaItemId = ?, extraData = json_set(COALESCE(extraData, '{}'), '$.libraryItemId', ?) WHERE mediaItemId = ? AND mediaItemType = 'book'",
        p![book_id, item_id, other_book_id],
    )?;
    for user in db().all("SELECT id, bookmarks FROM users", p![])? {
        let (mut bookmarks, theirs): (Vec<Value>, Vec<Value>) = user.arr("bookmarks").iter().cloned().partition(|b| b.s("libraryItemId") != other_id);
        if theirs.is_empty() {
            continue;
        }
        for mut bookmark in theirs {
            if !bookmarks.iter().any(|b| b.s("libraryItemId") == item_id && b["time"] == bookmark["time"]) {
                bookmark["libraryItemId"] = item_id.into();
                bookmarks.push(bookmark);
            }
        }
        db().update_silent("users", user.s("id"), obj(json!({ "bookmarks": bookmarks })))?;
        users.insert(user.str("id"));
    }
    for (table, media, list) in [("playlistMediaItems", "mediaItemId", "playlistId"), ("collectionBooks", "bookId", "collectionId")] {
        db().exec(&format!("DELETE FROM {table} WHERE {media} = ? AND {list} IN (SELECT {list} FROM {table} WHERE {media} = ?)"), p![other_book_id, book_id])?;
        db().exec(&format!("UPDATE {table} SET {media} = ? WHERE {media} = ?"), p![book_id, other_book_id])?;
    }
    db().exec("UPDATE mediaItemShares SET mediaItemId = ? WHERE mediaItemId = ? AND mediaItemType = 'book'", p![book_id, other_book_id])?;
    Ok(users.into_iter().collect())
}

/// Progress after the length of a book has changed. The place from before stays known, for a copy that comes in several steps.
fn update_duration(progress: &Obj, duration: f64) -> Result<bool> {
    if duration <= 0.0 || (progress.f("duration") - duration).abs() < 0.5 {
        return Ok(false);
    }
    let mut extra = obj(progress["extraData"].clone());
    let before = extra.remove("positionBefore").unwrap_or_default();
    let listened_since = before.is_null() || (progress.f("currentTime") - before.f("movedTo")).abs() > 1.0;
    let (time, old) = if listened_since { (progress.f("currentTime"), progress.f("duration")) } else { (before.f("currentTime"), before.f("duration")) };
    let moved = map_position(time, old, duration);
    if moved != time {
        extra.insert("positionBefore".into(), json!({ "currentTime": num(time), "duration": num(old), "movedTo": num(moved) }));
    }
    extra.insert("progress".into(), num(if progress.b("isFinished") { 1.0 } else { (moved / duration).min(1.0) }));
    db().update_silent("mediaProgresses", progress.s("id"), obj(json!({ "duration": num(duration), "currentTime": num(moved), "extraData": extra })))?;
    Ok(true)
}

/// The files of a book have changed in place
pub fn update_progress_of_book(book_id: &str, duration: f64) -> Result<()> {
    let mut users = vec![];
    for progress in db().all("SELECT * FROM mediaProgresses WHERE mediaItemId = ?", p![book_id])? {
        if update_duration(&progress, duration)? {
            users.push(progress.str("userId"));
        }
    }
    refresh(&users)
}

fn refresh(users: &[String]) -> Result<()> {
    for id in users {
        crate::users::reload(id)?;
        socket::emit_user_updated(id);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn book(title: &str, author: &str, duration: f64) -> Identity {
        Identity { title: title.into(), authors: vec![author.into()], duration, ..Default::default() }
    }
    fn fits(a: &Identity, b: &Identity) -> bool {
        compare(a, b).is_ok()
    }

    #[test]
    fn same_book() {
        let old = book("The Way of Kings", "Brandon Sanderson", 1000.0);
        assert!(fits(&old, &book("Way of Kings (Unabridged) [M4B]", "brandon sanderson", 1003.0)));
        assert!(fits(&old, &book("The Way of Kings (2010)", "Brandon Sanderson", 1000.0)));
        assert!(fits(&book("Élan Vital", "J. R. R. Tolkien", 0.0), &book("elan vital", "J.R.R. Tolkien", 0.0)));
        let (mut a, mut b) = (book("One", "X", 10.0), book("Other", "Y", 10.0));
        a.asin = "B00ABCDEFG".into();
        b.asin = "b00abcdefg".into();
        assert_eq!(compare(&a, &b), Ok("same ASIN"));
    }

    #[test]
    fn other_book() {
        let old = book("Dune", "Frank Herbert", 1000.0);
        assert!(!fits(&old, &book("Dune Messiah", "Frank Herbert", 1000.0)));
        assert!(!fits(&old, &book("Dune", "Brian Herbert", 1000.0)));
        assert!(!fits(&old, &book("Dune", "Frank Herbert", 500.0)));
        assert!(!fits(&book("Saga 1", "A", 10.0), &book("Saga 2", "A", 10.0)));
        let change = |f: fn(&mut Identity)| {
            let (mut a, mut b) = (old.clone(), old.clone());
            (a.language, a.narrators, a.series) = ("English".into(), vec!["N".into()], vec![("S".into(), "1".into())]);
            (b.language, b.narrators, b.series) = (a.language.clone(), a.narrators.clone(), a.series.clone());
            assert!(fits(&a, &b));
            f(&mut b);
            fits(&a, &b)
        };
        assert!(!change(|b| b.language = "German".into()));
        assert!(!change(|b| b.abridged = true));
        assert!(!change(|b| b.narrators = vec!["M".into()]));
        assert!(!change(|b| b.series[0].1 = "2".into()));
    }

    #[test]
    fn positions() {
        assert_eq!(map_position(500.0, 1000.0, 1100.0), 500.0);
        assert_eq!(map_position(950.0, 1000.0, 900.0), 855.0);
        assert_eq!(map_position(1200.0, 1000.0, 900.0), 900.0);
        assert_eq!(map_position(-1.0, 1000.0, 900.0), 0.0);
    }

    #[test]
    fn chapters() {
        let c = |start: f64, end: f64| json!({ "start": start, "end": end, "title": "x" });
        let saved = [c(0.0, 50.0), c(50.0, 100.0)];
        assert_eq!(choose_chapters(&saved, &[c(0.0, 101.0)], 101.0)[1]["end"], json!(101));
        assert_eq!(choose_chapters(&saved, &[c(0.0, 200.0)], 200.0).len(), 1);
        assert!(choose_chapters(&saved, &[], 200.0).is_empty());
    }

    #[test]
    fn second_copies() {
        let f = |ext: &str, duration: f64| json!({ "metadata": { "ext": ext }, "duration": duration });
        let (a, b, m) = (f(".mp3", 50.0), f(".mp3", 50.0), f(".m4b", 101.0));
        assert!(is_second_copy(&[&a, &b], &[&m]));
        assert!(!is_second_copy(&[&a], &[&b]));
        assert!(!is_second_copy(&[&a], &[&m]));
    }
}
