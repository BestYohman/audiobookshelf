//! Reads one book: its sound files, details, chapters and cover.
use crate::db::{db, now};
use crate::json::{obj, same, truthy, Obj, J};
use crate::parse::{self, Ebook};
use crate::scan::{kind_of, path_of, Changes, ScanItem, ScanLog, Sound};
use crate::util::{basename, format_of, title_ignore_prefix};
use crate::{audio, cfg, covers, files, find, html, items, library, names, p, settings, socket, upgrade};
use anyhow::{Context, Result};
use serde_json::{json, Value};

const DEFAULT_ORDER: &[&str] = &["folderStructure", "audioMetatags", "nfoFile", "txtFiles", "opfFile", "absMetadata"];

/// Takes over what is not empty
fn take(details: &mut Obj, found: Obj) {
    for (key, value) in found {
        if truthy(&value) && value.as_array().is_none_or(|a| !a.is_empty()) {
            details.insert(key, value);
        }
    }
}

/// metadata.json of this or an older version
pub fn metadata_file(text: &str, podcast: bool) -> Obj {
    let Ok(Value::Object(mut data)) = serde_json::from_str::<Value>(text) else {
        crate::error!("[abmetadataGenerator] Invalid metadata.json JSON");
        return Obj::new();
    };
    if let Some(Value::Object(inner)) = data.remove("metadata") {
        for (key, value) in inner {
            let key = match key.as_str() {
                "feedUrl" => "feedURL".into(),
                "imageUrl" => "imageURL".into(),
                "itunesPageUrl" => "itunesPageURL".into(),
                "type" => "podcastType".into(),
                _ => key,
            };
            data.insert(key, value);
        }
    }
    let (texts, lists, flags): (&[&str], &[&str], &[&str]) = if podcast {
        (
            &["title", "author", "description", "releaseDate", "feedURL", "imageURL", "itunesPageURL", "itunesId", "itunesArtistId", "language", "podcastType"],
            &["tags", "genres"],
            &["explicit"],
        )
    } else {
        (
            &["title", "subtitle", "publishedYear", "publishedDate", "publisher", "description", "isbn", "asin", "language"],
            &["tags", "authors", "narrators", "series", "genres"],
            &["explicit", "abridged"],
        )
    };
    let mut out = Obj::new();
    for key in texts {
        match data.g(key) {
            Value::String(s) => drop(out.insert(key.to_string(), s.clone().into())),
            Value::Number(n) => drop(out.insert(key.to_string(), n.to_string().into())),
            _ => {}
        }
    }
    for key in lists {
        if let Some(list) = data.g(key).as_array() {
            let list = names::dedupe(&list.iter().filter_map(Value::as_str).collect::<Vec<_>>());
            let value: Value = if *key == "series" { list.iter().filter_map(|s| parse::series(s)).collect() } else { list.into() };
            out.insert(key.to_string(), value);
        }
    }
    for key in flags {
        let value = match data.g(key) {
            Value::Bool(b) => *b,
            Value::String(s) if s.eq_ignore_ascii_case("true") => true,
            Value::String(s) if s.eq_ignore_ascii_case("false") => false,
            _ => continue,
        };
        out.insert(key.to_string(), value.into());
    }
    if let Some(chapters) = data.g("chapters").as_array().filter(|_| !podcast) {
        let valid = chapters.iter().all(|c| c.g("start").is_number() && c.g("end").is_number() && c.opt("title").is_some());
        if valid {
            out.insert("chapters".into(), chapters.iter().enumerate().map(|(i, c)| json!({ "id": i, "start": c["start"], "end": c["end"], "title": c["title"] })).collect());
        }
    }
    out
}

/// Adds the content of metadata.json, from the folder of the item or from the folder of the server
pub fn take_metadata_file(details: &mut Obj, item: &ScanItem, item_id: Option<&str>, log: &mut ScanLog) {
    let in_folder = item.files.iter().find(|f| basename(&f.rel) == "metadata.json").map(|f| f.path.clone());
    let own = item_id.map(|id| cfg::metadata_path(&["items", id, "metadata.json"]));
    for path in [in_folder, own].into_iter().flatten() {
        let text = std::fs::read(&path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        if text.is_empty() {
            continue;
        }
        log.info(format!("Found metadata file \"{path}\""));
        for (key, value) in metadata_file(&text, item.podcast) {
            // Lists of names may be emptied on purpose only for narrators and series
            if !(["authors", "genres", "tags", "chapters"].contains(&key.as_str()) && value.as_array().is_some_and(Vec::is_empty)) {
                details.insert(key, value);
            }
        }
        return;
    }
}

/// The picture "cover.jpg", or the first picture
pub fn image_of(item: &ScanItem) -> Option<String> {
    let images: Vec<&str> = item.files.iter().map(|f| f.path.as_str()).filter(|p| crate::util::IMAGE_TYPES.contains(&format_of(p).as_str())).collect();
    let is_cover = |p: &&&str| basename(p).strip_prefix("cover.").is_some_and(|ext| !ext.contains('.'));
    images.iter().find(is_cover).or(images.first()).map(|p| p.to_string())
}

fn read_text(item: &ScanItem, fits: impl Fn(&str) -> bool) -> Option<String> {
    let file = item.files.iter().find(|f| fits(basename(&f.rel)))?;
    let text = String::from_utf8_lossy(&std::fs::read(&file.path).ok()?).into_owned();
    (!text.trim().is_empty()).then_some(text)
}

/// Everything that is found out about a book, from all sources in their order
fn details_of(item: &ScanItem, audio_files: &[Value], ebook: Option<&Ebook>, settings: &Value, item_id: Option<&str>, log: &mut ScanLog) -> Obj {
    let mut out = obj(json!({ "title": item.found.g("title") }));
    let order = settings.strings("metadataPrecedence");
    let order: Vec<&str> = if order.is_empty() { DEFAULT_ORDER.to_vec() } else { order.iter().map(String::as_str).collect() };
    for source in order {
        match source {
            "folderStructure" => take(&mut out, item.found.clone()),
            "audioMetatags" if !audio_files.is_empty() => {
                let title = out.str("title");
                audio::book_details(&title, audio_files, &mut out, log);
            }
            "audioMetatags" => take(&mut out, ebook.map(|e| e.details.clone()).unwrap_or_default()),
            "nfoFile" => take(&mut out, read_text(item, |n| n.to_lowercase().ends_with(".nfo")).map(|t| parse::nfo(&t)).unwrap_or_default()),
            "txtFiles" => {
                if let Some(text) = read_text(item, |n| n == "desc.txt") {
                    out.insert("description".into(), text.trim().into());
                }
                if let Some(text) = read_text(item, |n| n == "reader.txt") {
                    let names = names::parse(text.lines().next().unwrap_or("").trim());
                    if !names.is_empty() {
                        out.insert("narrators".into(), names.into());
                    }
                }
            }
            "opfFile" => take(&mut out, read_text(item, |n| n.to_lowercase().ends_with(".opf")).and_then(|t| parse::opf(&t)).unwrap_or_default()),
            "absMetadata" => take_metadata_file(&mut out, item, item_id, log),
            other => log.error(format!("Invalid metadata source \"{other}\"")),
        }
    }
    if let Some(image) = image_of(item) {
        out.insert("coverPath".into(), image.into());
    }
    if let Some(description) = out.opt("description").map(html::sanitize) {
        out.insert("description".into(), description.into());
    }
    out.insert("authors".into(), names::dedupe(&out.strings("authors")).into());
    let mut series: Vec<Value> = vec![];
    for one in out.arr("series") {
        if one.opt("name").is_some() && !series.iter().any(|s| s["name"] == one["name"]) {
            series.push(one.clone());
        }
    }
    out.insert("series".into(), series.into());
    out
}

/// The e-book that is opened by "Read": the first EPUB, or the first of another kind
fn choose_ebook(files: &[Value], settings: &Value) -> Option<Value> {
    if settings.b("audiobooksOnly") {
        return None;
    }
    let ebooks: Vec<&Value> = files.iter().filter(|f| kind_of(f) == "ebook").collect();
    let format = |f: &Value| format_of(&format!("x{}", f.g("metadata").s("ext")));
    let file = ebooks.iter().find(|f| format(f) == "epub").or(ebooks.first())?;
    let mut chosen = library::library_file_json(file);
    chosen["isSupplementary"] = Value::Null;
    chosen["ebookFormat"] = format(file).into();
    Some(chosen)
}

fn read_ebook(ebook: Option<&Value>) -> Option<Ebook> {
    let ebook = ebook?;
    tokio::task::block_in_place(|| parse::ebook(path_of(ebook), ebook.s("ebookFormat")))
}

/// A cover from inside of the sound files or the e-book, or from the internet
async fn find_cover(audio_files: &[Value], ebook_path: Option<&str>, ebook: Option<&Ebook>, item_id: &str, folder: Option<&str>, title: &str, authors: &str, log: &mut ScanLog) -> Option<String> {
    if let Some(file) = audio_files.iter().find(|f| f.b("embeddedCoverArt")) {
        if let Some(path) = covers::from_audio(path_of(file), file.s("embeddedCoverArt"), item_id, folder).await {
            log.debug(format!("Extracted embedded cover from audio file at \"{path}\" for book \"{title}\""));
            return Some(path);
        }
    }
    if let (Some(book_path), Some(inside)) = (ebook_path, ebook.and_then(|e| e.cover.as_deref())) {
        if let Some(path) = covers::path_for_ebook(inside, item_id, folder) {
            let written = tokio::task::block_in_place(|| parse::extract(book_path, inside).and_then(|data| Ok(std::fs::write(&path, data)?)));
            match written {
                Ok(()) => {
                    covers::purge_cover(item_id);
                    return Some(path);
                }
                Err(err) => log.error(format!("Failed to extract the cover of \"{book_path}\": {err:#}")),
            }
        }
    }
    if settings::server().b("scannerFindCovers") {
        let provider = settings::server().str("scannerCoverProvider");
        for url in find::find_covers(&provider, title, authors, 2).await.into_iter().take(2) {
            match covers::download(&url, item_id, folder, false).await {
                Ok(path) => return Some(path),
                Err(err) => log.error(format!("Failed to download cover from url \"{url}\": {err}")),
            }
        }
    }
    None
}

/// The e-books that only come with the book are marked. Returns if something changed.
fn mark_ebooks(files: &mut [Value], primary: &Value) -> bool {
    let mut changed = false;
    for file in files.iter_mut().filter(|f| kind_of(f) == "ebook") {
        let other = primary.is_null() || file["ino"] != primary["ino"];
        if file.g("isSupplementary") != &Value::Bool(other) {
            file["isSupplementary"] = other.into();
            changed = true;
        }
    }
    changed
}

/// Links a book with authors and series. Returns if something changed.
fn link_people(book: &Value, details: &Obj, library_id: &str, log: &mut ScanLog) -> Result<bool> {
    let book_id = book.s("id");
    let same_name = |a: &str, b: &str| a.to_lowercase() == b.to_lowercase();
    let mut changed = false;
    let time = now();
    let authors = details.strings("authors");
    if !authors.is_empty() {
        for (i, name) in authors.iter().enumerate().filter(|(_, n)| !book.arr("authors").iter().any(|a| same_name(a.s("name"), n))) {
            let (author, created) = library::find_or_create_author(name, library_id)?;
            if db().count("SELECT COUNT(*) FROM bookAuthors WHERE bookId = ? AND authorId = ?", p![book_id, author.s("id")])? > 0 {
                continue;
            }
            // The order of authors is the order in which they were added
            db().insert("bookAuthors", obj(json!({ "bookId": book_id, "authorId": author["id"], "createdAt": time + i as i64 })))?;
            if created {
                socket::emit_library("author_added", library::author_json(&author), library_id);
            } else {
                log.authors_changed.insert(author.str("id"));
            }
            log.debug(format!("Updating book \"{}\" added author \"{name}\"", details.s("title")));
            changed = true;
        }
        for author in book.arr("authors").iter().filter(|a| !authors.iter().any(|n| same_name(n, a.s("name")))) {
            db().exec("DELETE FROM bookAuthors WHERE bookId = ? AND authorId = ?", p![book_id, author.s("id")])?;
            log.debug(format!("Updating book \"{}\" removed author \"{}\"", details.s("title"), author.s("name")));
            log.authors_changed.insert(author.str("id"));
            log.authors_removed.push(author.str("id"));
            changed = true;
        }
    }
    let series = details.arr("series");
    if !series.is_empty() {
        for (i, wanted) in series.iter().enumerate() {
            let (name, sequence) = (wanted.s("name"), wanted.opt("sequence"));
            if let Some(known) = book.arr("series").iter().find(|s| same_name(s.s("name"), name)) {
                let link = known.g("bookSeries");
                if sequence.is_some() && link["sequence"].as_str() != sequence {
                    db().exec("UPDATE bookSeries SET sequence = ? WHERE id = ?", p![sequence, link.s("id")])?;
                    changed = true;
                }
                continue;
            }
            let (found, _) = library::find_or_create_series(name, library_id)?;
            if db().count("SELECT COUNT(*) FROM bookSeries WHERE bookId = ? AND seriesId = ?", p![book_id, found.s("id")])? == 0 {
                db().insert("bookSeries", obj(json!({ "bookId": book_id, "seriesId": found["id"], "sequence": sequence, "createdAt": time + i as i64 })))?;
                log.debug(format!("Updating book \"{}\" added series \"{name}\"", details.s("title")));
                changed = true;
            }
        }
        for known in book.arr("series").iter().filter(|s| !series.iter().any(|w| same_name(w.s("name"), s.s("name")))) {
            db().exec("DELETE FROM bookSeries WHERE bookId = ? AND seriesId = ?", p![book_id, known.s("id")])?;
            log.debug(format!("Updating book \"{}\" removed series \"{}\"", details.s("title"), known.s("name")));
            log.series_removed.push(known.str("id"));
            changed = true;
        }
    }
    Ok(changed)
}

/// A new book. Returns the id of its item.
pub async fn add(item: &ScanItem, settings: &Value, log: &mut ScanLog) -> Result<Option<String>> {
    let mut row = item.new_row();
    let all = row.arr("libraryFiles").to_vec();
    let sounds: Vec<Value> = all.iter().filter(|f| kind_of(f) == "audio").cloned().collect();
    let mut audio_files = audio::examine_all(true, &sounds, &item.found).await;
    audio::put_in_order(&mut audio_files);
    let ebook_file = choose_ebook(&all, settings);
    if audio_files.is_empty() && ebook_file.is_none() {
        log.warn(format!("Library item at path \"{}\" has no audio files and no ebook file - ignoring", item.rel_path));
        return Ok(None);
    }
    let ebook = read_ebook(ebook_file.as_ref());
    let details = details_of(item, &audio_files, ebook.as_ref(), settings, None, log);
    let id = row.str("id");
    let title = details.str("title");
    let authors = details.strings("authors");
    let mut cover = details.opt("coverPath").map(str::to_string);
    if cover.is_none() {
        let folder = (!item.is_file).then_some(item.path.as_str());
        cover = find_cover(&audio_files, ebook_file.as_ref().map(path_of), ebook.as_ref(), &id, folder, &title, &authors.join(", "), log).await;
    }
    let mut book = details.clone();
    for key in ["authors", "series"] {
        book.remove(key);
    }
    for key in ["narrators", "genres", "tags", "chapters"] {
        book.entry(key).or_insert(json!([]));
    }
    book.extend(obj(json!({
        "titleIgnorePrefix": title_ignore_prefix(&title), "explicit": details.b("explicit"), "abridged": details.b("abridged"), "coverPath": cover, "duration": audio::duration_of(&audio_files),
        "audioFiles": audio_files, "ebookFile": ebook_file
    })));
    mark_ebooks(row["libraryFiles"].as_array_mut().context("a list")?, &ebook_file.unwrap_or_default());
    row.insert("title".into(), title.clone().into());
    row.insert("titleIgnorePrefix".into(), title_ignore_prefix(&title).into());
    row.insert("authorNamesFirstLast".into(), authors.join(", ").into());
    row.insert("authorNamesLastFirst".into(), authors.iter().map(|a| names::last_first(a)).collect::<Vec<_>>().join(", ").into());
    db().transaction(|| {
        let book = db().insert("books", book)?;
        row.insert("mediaId".into(), book["id"].clone());
        db().insert("libraryItems", row)?;
        link_people(&json!({ "id": book["id"] }), &details, &item.library_id, log)
    })?;
    items::save_metadata_file(&id)?;
    Ok(Some(id))
}

/// A book that is known already. Returns if something changed.
pub async fn rescan(row: &Obj, item: &ScanItem, changes: &Changes, settings: &Value, log: &mut ScanLog) -> Result<bool> {
    let id = row.s("id");
    let Some(loaded) = library::load_item(id)? else { return Ok(false) };
    let book = &loaded["media"];
    let title = book.str("title");
    let mut set = Obj::new();
    let mut audio_files = book.arr("audioFiles").to_vec();
    let all_files = loaded.arr("libraryFiles");

    // Sound
    let sound = Sound::of(changes, &audio_files, all_files);
    let audio_changed = sound.has_changed();
    let Sound { removed, modified, added } = sound;
    let (mut replaced, mut chapters_from_audio, mut same_sound) = (false, false, false);
    let used = |files: &[Value]| -> Vec<Value> { files.iter().filter(|f| !f.b("exclude")).cloned().collect() };
    if audio_changed {
        let before = used(&audio_files);
        if !before.is_empty() {
            let was = audio::book_chapters(&title, &before, log);
            let now = book.arr("chapters");
            chapters_from_audio = was.len() == now.len() && was.iter().zip(now).all(|(a, b)| a["title"] == b["title"] && (a.f("start") - b.f("start")).abs() < 1.0);
        }
        replaced = !removed.is_empty() || !modified.is_empty() || audio_files.is_empty();
        let paths_before: Vec<String> = audio_files.iter().map(|f| path_of(f).to_string()).collect();
        let lengths_before: Vec<f64> = audio_files.iter().map(|f| f.f("duration")).collect();
        audio_files.retain(|f| !removed.iter().any(|r| path_of(r) == path_of(f) || r["ino"] == f["ino"]));
        for new in audio::examine_all(true, &modified, &item.found).await {
            let at = audio_files.iter().position(|f| path_of(f) == path_of(&new)).or_else(|| audio_files.iter().position(|f| f["ino"] == new["ino"]));
            match at {
                Some(at) => drop(audio::update_examined(&mut audio_files[at], &new)),
                None => audio_files.push(new),
            }
        }
        audio_files.extend(audio::examine_all(true, &added, &item.found).await);
        // Only tags were written, so the order and the chapters that somebody has made still fit
        same_sound = removed.is_empty() && audio_files.len() == lengths_before.len() && audio_files.iter().zip(&lengths_before).all(|(f, length)| (f.f("duration") - length).abs() < 1.0);
        if !same_sound || !audio_files.iter().any(|f| f.b("manuallyVerified")) {
            audio::put_in_order(&mut audio_files);
        }

        let is_old = |f: &&Value| paths_before.iter().any(|p| p == path_of(f));
        let playable: Vec<&Value> = audio_files.iter().filter(|f| !f.b("exclude")).collect();
        let (old, new): (Vec<&Value>, Vec<&Value>) = playable.into_iter().partition(is_old);
        if upgrade::is_second_copy(&old, &new) {
            log.info(format!("Book \"{title}\" has a second copy in {} new file(s). Excluding the {} file(s) of the old copy", new.len(), old.len()));
            let old: Vec<String> = old.iter().map(|f| f.str("ino")).collect();
            for file in audio_files.iter_mut().filter(|f| old.iter().any(|ino| f["ino"] == *ino)) {
                file["exclude"] = true.into();
            }
            replaced = true;
        } else if !audio_files.is_empty() && used(&audio_files).is_empty() {
            audio_files.iter_mut().for_each(|f| f["exclude"] = false.into());
        }
        set.insert("duration".into(), crate::json::num(audio::duration_of(&audio_files)));
        set.insert("audioFiles".into(), audio_files.clone().into());
    }

    // Cover
    let mut cover = book.opt("coverPath").map(str::to_string);
    if let Some(path) = &cover {
        if changes.removed_of("image").iter().any(|f| path_of(f) == path) && !files::exists(path) {
            cover = None;
        } else if let Some((_, new)) = changes.modified_of("image").iter().find(|(old, _)| path_of(old) == path) {
            cover = Some(path_of(new).to_string());
            covers::purge_cover(id);
        }
    }

    // E-book
    let mut ebook_file = book.g("ebookFile").clone();
    let still_there = |e: &Value| all_files.iter().any(|f| kind_of(f) == "ebook" && (path_of(f) == path_of(e) || f["ino"] == e["ino"]));
    if !ebook_file.is_null() && (settings.b("audiobooksOnly") || !still_there(&ebook_file)) {
        ebook_file = Value::Null;
    }
    if let Some((_, new)) = changes.modified_of("ebook").iter().find(|(old, _)| !ebook_file.is_null() && path_of(old) == path_of(&ebook_file)) {
        ebook_file = choose_ebook(std::slice::from_ref(new), settings).unwrap_or_default();
    }
    if ebook_file.is_null() {
        ebook_file = choose_ebook(all_files, settings).unwrap_or_default();
    }
    set.insert("ebookFile".into(), ebook_file.clone());
    let ebook = read_ebook((!ebook_file.is_null()).then_some(&ebook_file));

    // Details
    let mut details = details_of(item, &audio_files, ebook.as_ref(), settings, Some(id), log);
    let playable = used(&audio_files);
    let own_chapters_fit = same_sound && !chapters_from_audio && !book.arr("chapters").is_empty();
    if own_chapters_fit {
        details.remove("chapters");
    } else if audio_changed && (replaced || chapters_from_audio) && !playable.is_empty() {
        let from_audio = audio::book_chapters(details.s("title"), &playable, log);
        let chapters = if chapters_from_audio && !from_audio.is_empty() { from_audio } else { upgrade::choose_chapters(book.arr("chapters"), &from_audio, set.f("duration")) };
        if chapters.is_empty() && !book.arr("chapters").is_empty() {
            log.info(format!("Removing chapters of book \"{title}\" because they do not fit the new audio"));
            set.insert("chapters".into(), json!([]));
        }
        details.insert("chapters".into(), chapters.into());
    }
    let people_changed = link_people(book, &details, &item.library_id, log)?;
    for (key, value) in &details {
        if value.as_array().is_some_and(Vec::is_empty) || ["authors", "series"].contains(&key.as_str()) {
            continue;
        }
        match key.as_str() {
            "coverPath" => {
                if cover.as_ref().is_none_or(|c| !files::exists(c)) {
                    cover = value.as_str().map(str::to_string);
                }
            }
            // The order of names does not matter
            "genres" | "tags" | "narrators" => {
                let (old, new) = (book.arr(key), value.as_array().map(Vec::as_slice).unwrap_or(&[]));
                if old.iter().any(|v| !new.contains(v)) || new.iter().any(|v| !old.contains(v)) {
                    set.insert(key.clone(), value.clone());
                }
            }
            _ => drop(set.insert(key.clone(), value.clone())),
        }
    }
    if let Some(title) = details.opt("title") {
        set.insert("titleIgnorePrefix".into(), title_ignore_prefix(title).into());
    }
    if cover.is_none() {
        let folder = (!item.is_file).then_some(item.path.as_str());
        let authors = details.strings("authors");
        let authors = if authors.is_empty() { library::author_names(book) } else { authors.join(", ") };
        let ebook_path = (!ebook_file.is_null()).then(|| path_of(&ebook_file));
        cover = find_cover(&audio_files, ebook_path, ebook.as_ref(), id, folder, details.opt("title").unwrap_or(&title), &authors, log).await;
    }
    set.insert("coverPath".into(), cover.into());

    set.retain(|key, value| {
        let changed = !same(book.g(key), value) && !(value.is_null() && book.g(key).is_null());
        if changed && !value.is_array() && !value.is_object() {
            log.debug(format!("Updating book {key} {} => {value} for book \"{title}\"", book.g(key)));
        }
        changed
    });
    let media_changed = !set.is_empty() || audio_changed;
    let duration = set.get("duration").map(|d| d.as_f64().unwrap_or(0.0));
    if !set.is_empty() {
        db().update("books", book.s("id"), set)?;
    }
    if let Some(duration) = duration {
        upgrade::update_progress_of_book(book.s("id"), duration)?;
    }

    // The item itself
    let mut item_changes = Obj::new();
    let empty = audio_files.is_empty() && ebook_file.is_null();
    if empty != loaded.b("isMissing") {
        log.info(format!("Book \"{title}\" {}", if empty { "has no audio files and no ebook file. Setting library item as missing" } else { "was missing but now has media files" }));
        item_changes.insert("isMissing".into(), empty.into());
    }
    let mut list = all_files.to_vec();
    if mark_ebooks(&mut list, &ebook_file) {
        item_changes.insert("libraryFiles".into(), list.into());
    }
    let item_changed = !item_changes.is_empty();
    if item_changed || media_changed || people_changed {
        db().update("libraryItems", id, item_changes)?;
    }
    if media_changed || people_changed {
        items::save_metadata_file(id)?;
    }
    Ok(media_changed || people_changed || item_changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_json() {
        let found = metadata_file(r#"{"title":"T","publishedYear":1999,"authors":["A","A"," "],"series":["S #2"],"explicit":"true","abridged":null,"chapters":[{"start":0,"end":5,"title":"One"}],"isbn":false}"#, false);
        assert_eq!((found.s("title"), found.s("publishedYear")), ("T", "1999"));
        assert_eq!(found["authors"], json!(["A"]));
        assert_eq!(found["series"], json!([{ "name": "S", "sequence": "2" }]));
        assert_eq!(found["explicit"], json!(true));
        assert!(!found.contains_key("abridged") && !found.contains_key("isbn"));
        assert_eq!(found["chapters"][0]["id"], json!(0));
        let old = metadata_file(r#"{"metadata":{"feedUrl":"x","type":"serial"}}"#, true);
        assert_eq!((old.s("feedURL"), old.s("podcastType")), ("x", "serial"));
    }
}
