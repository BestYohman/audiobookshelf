//! Looks into audio files, puts them in order, and reads book details and chapters from their tags.
use crate::db::{now, foreign_date};
use crate::json::{num, to_f64, Obj, J};
use crate::scan::ScanLog;
use crate::util::{audio_mime_type, basename, dirname, extname};
use crate::{error, ffmpeg, html, names, parse};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::LazyLock;

/// Name here => names in the file
const TAGS: &[(&str, &[&str])] = &[
    ("tagAlbum", &["album", "talb", "tal"]),
    ("tagAlbumSort", &["album-sort", "tsoa"]),
    ("tagArtist", &["artist", "tpe1", "tp1"]),
    ("tagArtistSort", &["artist-sort", "tsop"]),
    ("tagGenre", &["genre", "tcon", "tco"]),
    ("tagTitle", &["title", "tit2", "tt2"]),
    ("tagTitleSort", &["title-sort", "tsot"]),
    ("tagSeries", &["series", "show", "mvnm"]),
    ("tagSeriesPart", &["series-part", "episode_id", "mvin", "part"]),
    ("tagGrouping", &["grouping", "grp1"]),
    ("tagTrack", &["track", "trck", "trk"]),
    ("tagDisc", &["discnumber", "disc", "disk", "tpos", "tpa"]),
    ("tagSubtitle", &["subtitle", "tit3", "tt3"]),
    ("tagAlbumArtist", &["albumartist", "album_artist", "tpe2"]),
    ("tagDate", &["date", "tyer", "tye"]),
    ("tagComposer", &["composer", "tcom", "tcm"]),
    ("tagPublisher", &["publisher", "tpub", "tpb"]),
    ("tagComment", &["comment", "comm", "com"]),
    ("tagDescription", &["description", "desc"]),
    ("tagEncoder", &["encoder", "tsse", "tss"]),
    ("tagEncodedBy", &["encoded_by", "tenc", "ten"]),
    ("tagIsbn", &["isbn"]),
    ("tagLanguage", &["language", "lang"]),
    ("tagASIN", &["asin", "audible_asin"]),
    ("tagItunesId", &["itunes-id"]),
    ("tagPodcastType", &["podcast-type"]),
    ("tagEpisodeType", &["episode-type"]),
    ("tagOverdriveMediaMarker", &["OverDrive MediaMarkers"]),
    ("tagOriginalYear", &["originalyear"]),
    ("tagReleaseCountry", &["MusicBrainz Album Release Country", "releasecountry"]),
    ("tagReleaseType", &["MusicBrainz Album Type", "releasetype", "musicbrainz_albumtype"]),
    ("tagReleaseStatus", &["MusicBrainz Album Status", "releasestatus", "musicbrainz_albumstatus"]),
    ("tagISRC", &["tsrc", "isrc"]),
    ("tagMusicBrainzTrackId", &["MusicBrainz Release Track Id", "musicbrainz_releasetrackid"]),
    ("tagMusicBrainzAlbumId", &["MusicBrainz Album Id", "musicbrainz_albumid"]),
    ("tagMusicBrainzAlbumArtistId", &["MusicBrainz Album Artist Id", "musicbrainz_albumartistid"]),
    ("tagMusicBrainzArtistId", &["MusicBrainz Artist Id", "musicbrainz_artistid"]),
];

fn tag(tags: &Value, names: &[&str]) -> Option<String> {
    let tags = tags.as_object()?;
    names.iter().find_map(|name| {
        let (_, value) = tags.iter().find(|(key, _)| key.eq_ignore_ascii_case(name))?;
        value.as_str().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string)
    })
}

fn meta_tags(tags: &Value) -> Obj {
    TAGS.iter().filter_map(|(key, names)| Some((key.to_string(), tag(tags, names)?.into()))).collect()
}

fn bit_rate(stream: &Value) -> Option<f64> {
    let tags = stream.g("tags");
    let of = |names: &[&str]| names.iter().find_map(|n| to_f64(tags.g(n)));
    to_f64(stream.g("bit_rate")).filter(|v| *v != 0.0).or_else(|| of(&["BPS", "BPS-eng", "BPS_eng"])).or_else(|| {
        let seconds = of(&["DURATION", "DURATION-eng", "DURATION_eng"])?;
        let bytes = of(&["NUMBER_OF_BYTES", "NUMBER_OF_BYTES-eng", "NUMBER_OF_BYTES_eng"])?;
        Some((bytes * 8.0 / seconds).floor()).filter(|v| *v > 0.0)
    })
}

fn chapters_of(raw: &Value) -> Vec<Value> {
    let mut out: Vec<(f64, f64, String)> = raw
        .arr("chapters")
        .iter()
        .map(|c| {
            let base = c.s("time_base").split_once('/').and_then(|(_, b)| b.parse::<f64>().ok()).unwrap_or(1.0);
            let time = |precise: &str, rough: &str| to_f64(c.g(precise)).or_else(|| to_f64(c.g(rough)).map(|v| v / base)).unwrap_or(0.0);
            (time("start_time", "start"), time("end_time", "end"), c.g("tags").s("title").trim().to_string())
        })
        .collect();
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    out.into_iter().enumerate().map(|(i, (start, end, title))| json!({ "start": num(start), "end": num(end), "title": title, "id": i })).collect()
}

/// The first number of "3/12". Empty text is 0, as in the original.
fn first_number(text: Option<&str>) -> Value {
    let Some(text) = text else { return Value::Null };
    let first = text.split('/').next().unwrap_or("").trim();
    if first.is_empty() { json!(0) } else { first.parse::<f64>().map_or(Value::Null, |v| num(v.trunc())) }
}

/// What a file name says: "CD 2 - 05.mp3" is disc 2, track 5
fn numbers_in_name(found: &Obj, file: &Value) -> (Value, Value) {
    static DISC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:disc|cd) ?(\d\d?)\b").expect("fixed pattern"));
    static DISC_FOLDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:cd|dis[ck])\s*(\d{1,3})$").expect("fixed pattern"));
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d{1,4}").expect("fixed pattern"));
    let meta = file.g("metadata");
    let name = meta.s("filename");
    let mut name = name.strip_suffix(extname(name)).unwrap_or(name).to_string();
    let author = found.opt("author").map(str::to_string).or_else(|| found.strings("authors").into_iter().next());
    for part in [found.opt("title").map(str::to_string), author, found.opt("publishedYear").map(str::to_string)].into_iter().flatten() {
        name = name.replacen(&part, "", 1);
    }
    let mut disc = Value::Null;
    if let Some(number) = DISC.captures(&name).and_then(|c| c[1].parse::<i64>().ok()) {
        disc = number.into();
        name = DISC.replacen(&name, 1, "").into_owned();
    }
    if let Some(number) = DISC_FOLDER.captures(basename(dirname(meta.s("path")))).and_then(|c| c[1].parse::<i64>().ok()) {
        disc = number.into();
    }
    let track = NUMBER.find(&name).and_then(|m| m.as_str().parse::<i64>().ok()).map_or(Value::Null, Value::from);
    (track, disc)
}

/// The entry of "audioFiles" for a file. `found` has the details from the folder name. None if it is no sound.
pub async fn examine(is_book: bool, file: &Value, found: &Obj) -> Option<Value> {
    let path = file.g("metadata").s("path");
    let raw = match ffmpeg::probe_raw(path).await {
        Ok(raw) => raw,
        Err(err) => {
            error!("[AudioFileScanner] {err:#}");
            return None;
        }
    };
    let streams = raw.arr("streams");
    let sounds: Vec<&Value> = streams.iter().filter(|s| s.s("codec_type") == "audio").collect();
    let is_default = |s: &&&Value| to_f64(s.g("disposition").g("default")) == Some(1.0);
    let Some(sound) = sounds.iter().find(is_default).or(sounds.first()) else {
        error!("[AudioFileScanner] Invalid audio file no audio stream: \"{path}\"");
        return None;
    };
    let format = raw.g("format");
    let tags = meta_tags(if format.has("tags") { &format["tags"] } else { sound.g("tags") });
    let (track_in_name, disc_in_name) = if is_book { numbers_in_name(found, file) } else { (Value::Null, Value::Null) };
    let mut meta = Obj::new();
    for key in ["filename", "ext", "path", "relPath", "size", "mtimeMs", "ctimeMs", "birthtimeMs"] {
        meta.insert(key.into(), file.g("metadata").g(key).clone());
    }
    let mut format_name = format.opt("format_long_name").or(format.opt("name")).unwrap_or("Unknown").to_string();
    if format_name.is_empty() {
        format_name = "Unknown".into();
    }
    Some(json!({
        "index": null, "ino": file.g("ino"), "metadata": meta, "addedAt": now(), "updatedAt": now(),
        "trackNumFromMeta": first_number(tags.opt("tagTrack")), "discNumFromMeta": first_number(tags.opt("tagDisc")), "trackNumFromFilename": track_in_name, "discNumFromFilename": disc_in_name,
        "manuallyVerified": false, "exclude": false, "error": null, "format": format_name, "duration": to_f64(format.g("duration")).map_or(Value::Null, num),
        // Without any information it is taken for 112 kbit
        "bitRate": num(bit_rate(sound).or_else(|| to_f64(format.g("bit_rate")).filter(|v| *v > 0.0 && !sound.has("tags"))).unwrap_or(112000.0)), "language": tag(sound.g("tags"), &["language"]), "codec": sound.g("codec_name"), "timeBase": sound.g("time_base"),
        "channels": sound.g("channels"), "channelLayout": sound.opt("channel_layout").map(|l| l.split('(').next().unwrap_or("").to_string()), "chapters": chapters_of(&raw),
        "embeddedCoverArt": streams.iter().find(|s| s.s("codec_type") == "video").and_then(|s| s.opt("codec_name")), "metaTags": tags,
        "mimeType": audio_mime_type(file.g("metadata").s("ext")).unwrap_or("audio/mpeg")
    }))
}

/// Examines many files, a few at a time
pub async fn examine_all(is_book: bool, files: &[Value], found: &Obj) -> Vec<Value> {
    let at_once = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(2, 8);
    let mut out = vec![];
    for few in files.chunks(at_once) {
        let jobs: Vec<_> = few.iter().map(|f| examine(is_book, f, found)).collect();
        out.extend(futures_util::future::join_all(jobs).await.into_iter().flatten());
    }
    out
}

/// A file that was changed: the new values, but what the user has set stays. Returns if something is different.
pub fn update_examined(old: &mut Value, new: &Value) -> bool {
    let mut changed = false;
    for (key, value) in new.as_object().into_iter().flatten() {
        if ["manuallyVerified", "addedAt", "updatedAt", "index", "exclude"].contains(&key.as_str()) {
            continue;
        }
        if !crate::json::same(old.g(key), value) {
            old[key] = value.clone();
            changed = true;
        }
    }
    changed
}

fn is_sequential(numbers: &[f64]) -> bool {
    !numbers.is_empty() && numbers.windows(2).all(|w| w[1] - w[0] <= 1.0)
}

/// Puts files in the order in which they are played, by disc and track
pub fn put_in_order(files: &mut [Value]) {
    let numbers = |key: &str| {
        let mut out: Vec<f64> = files.iter().filter_map(|f| f.g(key).as_f64()).collect();
        out.sort_by(f64::total_cmp);
        out
    };
    let count = |key: &str| {
        let mut all = numbers(key);
        all.dedup();
        all.len()
    };
    let complete = |key: &str| {
        let all = numbers(key);
        all.len() == files.len() && is_sequential(&all)
    };
    let disc = ["discNumFromMeta", "discNumFromFilename"].into_iter().find(|key| complete(key));
    let track = if count("trackNumFromFilename") > count("trackNumFromMeta") { "trackNumFromFilename" } else { "trackNumFromMeta" };
    files.sort_by(|a, b| disc.map_or(std::cmp::Ordering::Equal, |key| a.f(key).total_cmp(&b.f(key))).then_with(|| a.f(track).total_cmp(&b.f(track))));
    for (i, file) in files.iter_mut().enumerate() {
        file["index"] = (i + 1).into();
    }
}

fn genres(text: &str) -> Vec<String> {
    for separator in ["/", ";"] {
        if text.contains(separator) {
            return text.split(separator).map(str::trim).filter(|g| !g.is_empty()).map(str::to_string).collect();
        }
    }
    vec![text.to_string()]
}

fn parts(text: &str) -> Vec<&str> {
    text.split(';').map(str::trim).filter(|p| !p.is_empty()).collect()
}

/// Details of a book from the tags of its first file
pub fn book_details(title: &str, files: &[Value], details: &mut Obj, log: &mut ScanLog) {
    let tags = files[0].g("metaTags");
    let first = |names: &[&str]| names.iter().find_map(|n| tags.opt(n)).map(str::trim).filter(|v| !v.is_empty());
    for (key, names) in [
        ("description", &["tagDescription", "tagComment"][..]),
        ("publisher", &["tagPublisher"]),
        ("publishedYear", &["tagDate"]),
        ("subtitle", &["tagSubtitle"]),
        ("title", &["tagAlbum", "tagTitle"]),
        ("isbn", &["tagIsbn"]),
        ("language", &["tagLanguage"]),
        ("asin", &["tagASIN"]),
    ] {
        if let Some(value) = first(names) {
            details.insert(key.into(), value.into());
        }
    }
    if let Some(value) = first(&["tagComposer"]) {
        details.insert("narrators".into(), names::parse(value).into());
    }
    if let Some(value) = first(&["tagArtist", "tagAlbumArtist"]) {
        details.insert("authors".into(), names::parse(value).into());
    }
    if let Some(value) = first(&["tagGenre"]) {
        details.insert("genres".into(), genres(value).into());
    }
    if let Some(name) = first(&["tagSeries"]) {
        let part = tags.opt("tagSeriesPart");
        let (names, sequences) = (parts(name), parts(part.unwrap_or("")));
        let series: Vec<Value> = if names.len() > 1 && names.len() == sequences.len() {
            names.iter().zip(sequences).map(|(name, sequence)| json!({ "name": name, "sequence": sequence })).collect()
        } else {
            vec![json!({ "name": name, "sequence": part })]
        };
        details.insert("series".into(), series.into());
    } else if let Some(grouping) = first(&["tagGrouping"]) {
        let series: Vec<Value> = parts(grouping).into_iter().filter_map(parse::series).collect();
        if !series.is_empty() {
            details.insert("series".into(), series.into());
        }
    }
    let chapters = book_chapters(title, files, log);
    if !chapters.is_empty() {
        details.insert("chapters".into(), chapters.into());
    }
}

pub fn podcast_details(file: &Value, details: &mut Obj, log: &mut ScanLog) {
    let tags = file.g("metaTags");
    for (key, names) in [
        ("title", &["tagAlbum", "tagSeries"][..]),
        ("author", &["tagAlbumArtist", "tagArtist"]),
        ("genres", &["tagGenre"]),
        ("language", &["tagLanguage"]),
        ("itunesId", &["tagItunesId"]),
        ("podcastType", &["tagPodcastType"]),
    ] {
        if let Some((name, value)) = names.iter().find_map(|n| Some((n, tags.opt(n)?.trim()))) {
            log.debug(format!("Mapping metadata to key {name} => {key}: {value}"));
            details.insert(key.into(), if key == "genres" { genres(value).into() } else { value.into() });
        }
    }
}

/// Details of an episode from the tags of its file
pub fn episode_details(episode: &mut Obj, log: &mut ScanLog) {
    let tags = episode["audioFile"].g("metaTags").clone();
    for (key, names) in [
        ("description", &["tagComment", "tagDescription"][..]),
        ("subtitle", &["tagSubtitle"]),
        ("pubDate", &["tagDate"]),
        ("season", &["tagDisc"]),
        ("episode", &["tagTrack", "tagSeriesPart"]),
        ("title", &["tagTitle"]),
        ("episodeType", &["tagEpisodeType"]),
    ] {
        let Some((name, value)) = names.iter().find_map(|n| Some((n, tags.opt(n)?.trim().to_string()))) else { continue };
        let value = if key == "description" || key == "subtitle" { html::sanitize(&value) } else { value };
        if key == "pubDate" {
            let Some(date) = parse_js_date(&value) else {
                log.warn(format!("Mapping pubDate with tag {name} has invalid date \"{value}\""));
                continue;
            };
            episode.insert("publishedAt".into(), date.into());
        }
        if key == "episodeType" && !["full", "trailer", "bonus"].contains(&value.as_str()) {
            log.warn(format!("Mapping episodeType with invalid value \"{value}\". Must be one of [full, trailer, bonus]."));
            continue;
        }
        log.debug(format!("Mapping metadata to key {name} => {key}: {value}"));
        episode.insert(key.into(), value.into());
    }
}

/// Dates in tags are often only a year or a year and a month
pub fn parse_js_date(text: &str) -> Option<i64> {
    foreign_date(text).or_else(|| match text.len() {
        4 => foreign_date(&format!("{text}-01-01")),
        7 => foreign_date(&format!("{text}-01")),
        8 if text.bytes().all(|b| b.is_ascii_digit()) => foreign_date(&format!("{}-{}-{}", &text[..4], &text[4..6], &text[6..])),
        _ => None,
    })
}

fn stem(name: &str) -> &str {
    name.strip_suffix(extname(name)).unwrap_or(name)
}

pub fn book_chapters(title: &str, files: &[Value], log: &mut ScanLog) -> Vec<Value> {
    let marked = parse::overdrive_chapters(files);
    if !marked.is_empty() {
        log.debug("Overdrive Media Markers and preference found! Using these for chapter definitions".into());
        return marked;
    }
    let first = files[0].arr("chapters");
    let mut start = 0.0;
    let mut out = vec![];
    if !first.is_empty() {
        // The same chapters in the first two files: every file has those of the whole book
        let same = files.len() > 1 && files[1].arr("chapters").len() == first.len() && first.iter().zip(files[1].arr("chapters")).all(|(a, b)| a["title"] == b["title"]);
        if files.len() == 1 || same {
            return first.to_vec();
        }
        for file in files.iter().filter(|f| f.b("duration")) {
            for chapter in file.arr("chapters").iter().filter(|c| c.f("end") - c.f("start") >= 0.1) {
                out.push(json!({ "start": num(chapter.f("start") + start), "end": num(chapter.f("end") + start), "title": chapter.g("title"), "id": out.len() }));
            }
            start += file.f("duration");
        }
        return out;
    }
    if files.len() > 1 {
        let mut titles: Vec<&str> = files.iter().filter_map(|f| f.g("metaTags").opt("tagTitle")).filter(|t| *t != title).collect();
        titles.sort();
        titles.dedup();
        let by_tag = titles.len() == files.len();
        for file in files.iter().filter(|f| f.b("duration")) {
            let end = start + file.f("duration");
            let name = if by_tag { file["metaTags"].s("tagTitle") } else { stem(file.g("metadata").s("filename")) };
            out.push(json!({ "id": out.len(), "start": num(start), "end": num(end), "title": name }));
            start = end;
        }
    }
    out
}

/// Sum of all files that are played
pub fn duration_of(files: &[Value]) -> f64 {
    files.iter().filter(|f| !f.b("exclude")).map(|f| f.f("duration")).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::obj;

    fn file(name: &str, path: &str) -> Value {
        json!({ "metadata": { "filename": name, "path": path } })
    }

    #[test]
    fn numbers() {
        let none = Obj::new();
        assert_eq!(numbers_in_name(&none, &file("05 - Chapter.mp3", "/b/CD 2/05 - Chapter.mp3")), (json!(5), json!(2)));
        assert_eq!(numbers_in_name(&none, &file("Disc 1 Track 07.mp3", "/b/x.mp3")), (json!(7), json!(1)));
        let found = obj(json!({ "title": "1984", "publishedYear": "1949" }));
        assert_eq!(numbers_in_name(&found, &file("1984 (1949) 03.mp3", "/b/x.mp3")), (json!(3), Value::Null));
        assert_eq!(first_number(Some("3/12")), json!(3));
        assert_eq!(first_number(Some("x")), Value::Null);
    }

    #[test]
    fn order() {
        let f = |disc: Value, track: i64| json!({ "discNumFromMeta": disc, "trackNumFromMeta": track, "trackNumFromFilename": null });
        let mut files = vec![f(json!(2), 1), f(json!(1), 2), f(json!(1), 1)];
        put_in_order(&mut files);
        let order: Vec<(i64, i64, i64)> = files.iter().map(|f| (f.i("index"), f.i("discNumFromMeta"), f.i("trackNumFromMeta"))).collect();
        assert_eq!(order, [(1, 1, 1), (2, 1, 2), (3, 2, 1)]);
    }

    #[test]
    fn dates() {
        assert_eq!(parse_js_date("1970"), Some(0));
        assert_eq!(parse_js_date("1970-02"), Some(31 * 86_400_000));
        assert_eq!(parse_js_date("someday"), None);
    }
}
