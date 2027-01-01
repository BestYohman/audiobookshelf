//! Which files make one book, and what the names of folders say about it.
use crate::files::Found;
use crate::json::Obj;
use crate::util::{basename, extname, format_of, AUDIO_TYPES, EBOOK_TYPES, IMAGE_TYPES};
use crate::{names, settings};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::LazyLock;

/// Files of one item. `files` are relative to `path`. For a single file without a folder, `single` is set and `files` has only it.
#[derive(Debug, PartialEq)]
pub struct Group {
    pub path: String,
    pub files: Vec<String>,
    pub single: bool,
}

pub fn is_audio(path: &str) -> bool {
    AUDIO_TYPES.contains(&format_of(path).as_str())
}

fn is_media(podcast: bool, audio_only: bool, path: &str) -> bool {
    is_audio(path) || (!podcast && !audio_only && EBOOK_TYPES.contains(&format_of(path).as_str()))
}

fn is_companion(path: &str) -> bool {
    let format = format_of(path);
    IMAGE_TYPES.contains(&format.as_str()) || ["txt", "nfo", "opf", "abs", "xml", "json"].contains(&format.as_str())
}

/// "CD 1", "Disc 12"
fn is_disc(name: &str) -> bool {
    static DISC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(cd|dis[ck])\s*\d{1,3}$").expect("fixed pattern"));
    DISC.is_match(name)
}

/// Puts files together that belong to one item. The highest folder with a media file is the item.
/// `also_others`: after changes, a text or a picture alone is a reason to look at a folder too.
pub fn group(podcast: bool, files: &[Found], audio_only: bool, also_others: bool) -> Vec<Group> {
    let mut out: Vec<Group> = vec![];
    let mut index: HashMap<String, usize> = HashMap::new();
    let usable = files.iter().filter(|f| f.deep > 0 || (!podcast && is_media(podcast, audio_only, &f.path)));
    let (media, others): (Vec<&Found>, Vec<&Found>) = usable.partition(|f| is_media(podcast, audio_only, &f.path) || (also_others && is_companion(&f.path)));
    for file in media {
        let parts: Vec<&str> = file.dir().split('/').filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            index.insert(file.path.clone(), out.len());
            out.push(Group { path: file.path.clone(), files: vec![file.path.clone()], single: true });
            continue;
        }
        for i in 1..=parts.len() {
            let path = parts[..i].join("/");
            let rest = || file.path[path.len() + 1..].to_string();
            if let Some(at) = index.get(&path) {
                out[*at].files.push(rest());
                break;
            }
            if i == parts.len() || (i + 1 == parts.len() && is_disc(parts[i])) {
                let files = vec![rest()];
                index.insert(path.clone(), out.len());
                out.push(Group { path, files, single: false });
                break;
            }
        }
    }
    for file in others {
        let parts: Vec<&str> = file.dir().split('/').collect();
        for i in 1..=parts.len() {
            let path = parts[..i].join("/");
            if let Some(at) = index.get(&path).filter(|at| !out[**at].single) {
                out[*at].files.push(file.path[path.len() + 1..].to_string());
                break;
            }
        }
    }
    out
}

/// "/author/series/Vol 1 - 1999 - Title - Subtitle {Narrator} [B00ABCDEFG]"
pub fn book_details(rel_path: &str) -> Obj {
    static NARRATOR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.*) \{(.*)\}$").expect("fixed pattern"));
    static ASIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^| )\[([A-Z0-9]{10})\]( |$)").expect("fixed pattern"));
    static YEAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^ *\(?([0-9]{4})\)? * - *(.+)").expect("fixed pattern"));
    let mut parts: Vec<&str> = rel_path.split('/').collect();
    let mut title = parts.pop().unwrap_or("").to_string();
    let series = if parts.len() > 1 { parts.pop() } else { None };
    let author = parts.pop();

    let mut asin = None;
    if let Some(found) = ASIN.captures(&title) {
        asin = Some(found[1].to_string());
        let range = found.get(0).expect("the whole match").range();
        title = format!("{}{}{}", &title[..range.start], &found[2], &title[range.end..]);
    }
    let mut title = title.trim().to_string();
    let mut narrators = vec![];
    if let Some(found) = NARRATOR.captures(&title).map(|f| (f[1].to_string(), f[2].to_string())) {
        narrators = names::parse(&found.1);
        title = found.0;
    }
    let mut sequence = None;
    if series.is_some() {
        (title, sequence) = take_sequence(&title);
    }
    let mut year = None;
    if let Some(found) = YEAR.captures(&title).map(|f| (f[1].to_string(), f[2].to_string())) {
        (year, title) = (Some(found.0), found.1);
    }
    let mut subtitle = None;
    if settings::server().get("scannerParseSubtitle").is_some_and(crate::json::truthy) {
        if let Some((first, rest)) = title.split_once(" - ").map(|(a, b)| (a.to_string(), b.to_string())) {
            (title, subtitle) = (first, Some(rest));
        }
    }
    let Value::Object(out) = json!({
        "title": title, "subtitle": subtitle, "asin": asin, "authors": author.map(names::parse).unwrap_or_default(), "narrators": narrators,
        "series": series.map(|name| vec![json!({ "name": name, "sequence": sequence })]).unwrap_or_default(), "publishedYear": year
    }) else {
        unreachable!("an object")
    };
    out
}

/// "Vol. 2 - Title" => ("Title", "2")
fn take_sequence(folder: &str) -> (String, Option<String>) {
    static SEQUENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(vol\.? |volume |book )?(\d{0,3}(?:\.\d{1,2})?)(\.?)(?: (.*))?$").expect("fixed pattern"));
    let mut parts: Vec<String> = folder.split(" - ").map(str::to_string).collect();
    for i in 0..parts.len() {
        let Some(found) = SEQUENCE.captures(&parts[i]) else { continue };
        let (label, number, dot, suffix) = (found.get(1).is_some(), found[2].to_string(), !found[3].is_empty(), found.get(4).map(|s| s.as_str().to_string()));
        // "12 Monkeys" is a title
        if suffix.as_ref().is_some_and(|s| !s.is_empty()) && !label && !dot {
            continue;
        }
        match suffix.filter(|s| !s.is_empty()) {
            Some(suffix) => parts[i] = suffix,
            None => drop(parts.remove(i)),
        }
        let sequence = if number.is_empty() { Some("0".into()) } else { Some(number.parse::<f64>().map_or(number.clone(), |n| n.to_string())) };
        return (parts.join(" - "), sequence);
    }
    (folder.to_string(), None)
}

/// Details from the path of an item
pub fn details(podcast: bool, rel_path: &str, single: bool) -> Obj {
    if single || podcast {
        let name = basename(rel_path);
        let title = if single { name.strip_suffix(extname(name)).unwrap_or(name) } else { name };
        return [("title".to_string(), Value::from(title))].into_iter().collect();
    }
    book_details(rel_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::J;

    fn found(paths: &[&str]) -> Vec<Found> {
        let mut files: Vec<Found> = paths.iter().map(|p| Found::of_update(&format!("/lib/{p}"), p)).collect();
        files.sort_by_key(|f| f.deep);
        files
    }

    #[test]
    fn groups() {
        let files = found(&["Alone.m4b", "note.txt", "Author/Book/01.mp3", "Author/Book/CD 2/02.mp3", "Author/Book/cover.jpg", "Author/Series/Other/CD 1/a.mp3", "Author/Series/Other/CD 2/b.mp3", "Author/author.jpg"]);
        let groups: Vec<(String, Vec<String>, bool)> = group(false, &files, false, false).into_iter().map(|g| (g.path, g.files, g.single)).collect();
        let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(groups, [
            ("Alone.m4b".into(), list(&["Alone.m4b"]), true),
            ("Author/Book".into(), list(&["01.mp3", "CD 2/02.mp3", "cover.jpg"]), false),
            ("Author/Series/Other".into(), list(&["CD 1/a.mp3", "CD 2/b.mp3"]), false),
        ]);
        assert_eq!(group(false, &found(&["A/B/desc.txt"]), false, false), []);
        assert_eq!(group(false, &found(&["A/B/desc.txt"]), false, true).len(), 1);
        assert_eq!(group(true, &found(&["a.mp3", "Show/1.mp3"]), false, false).len(), 1);
    }

    #[test]
    fn folder_names() {
        let d = book_details("Brandon Sanderson/Stormlight/Book 1 - 2010 - The Way of Kings {Kate Reading, Michael Kramer} [B003ZWFO7E]");
        assert_eq!((d.s("title"), d.s("publishedYear"), d.s("asin")), ("The Way of Kings", "2010", "B003ZWFO7E"));
        assert_eq!(d["authors"], json!(["Brandon Sanderson"]));
        assert_eq!(d["narrators"], json!(["Kate Reading", "Michael Kramer"]));
        assert_eq!(d["series"], json!([{ "name": "Stormlight", "sequence": "1" }]));
        let d = book_details("Author/12 Monkeys");
        assert_eq!((d.s("title"), d["series"].clone()), ("12 Monkeys", json!([])));
        assert_eq!(take_sequence("Title - Vol. 2"), ("Title".into(), Some("2".into())));
        assert_eq!(take_sequence("1.5. Title"), ("Title".into(), Some("1.5".into())));
        assert_eq!(take_sequence("12 Monkeys"), ("12 Monkeys".into(), None));
    }
}
