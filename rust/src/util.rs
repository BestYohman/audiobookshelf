//! Small helpers for titles, names, times and paths.
use crate::json::J;
use crate::settings;
use std::path::Path;

/// Paths are kept with forward slashes, on Windows too
pub fn posix(path: &Path) -> String {
    posix_str(&path.to_string_lossy())
}

pub fn posix_str(path: &str) -> String {
    if !cfg!(windows) {
        return path.to_string();
    }
    match path.strip_prefix("\\\\") {
        Some(rest) => format!("\\\\{}", rest.replace('\\', "/")),
        None => path.replace('\\', "/"),
    }
}

pub fn basename(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

pub fn dirname(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    match path.rfind('/') {
        Some(0) => "/",
        Some(i) => &path[..i],
        None => ".",
    }
}

/// With the dot, as Node does it: ".mp3", and nothing for ".hidden"
pub fn extname(path: &str) -> &str {
    let name = basename(path);
    match name.rfind('.') {
        Some(0) | None => "",
        Some(i) => &name[i..],
    }
}

/// Extension in lower case without the dot
pub fn format_of(path: &str) -> String {
    extname(path).trim_start_matches('.').to_lowercase()
}

pub fn join(a: &str, b: &str) -> String {
    format!("{}/{}", a.trim_end_matches('/'), b.trim_start_matches('/'))
}

/// True if `child` is `parent` or inside it. ".." can not be used to get out.
pub fn is_same_or_sub_path(parent: &str, child: &str) -> bool {
    let clean = |path: &str| {
        let mut parts: Vec<String> = Vec::new();
        for part in posix_str(path).split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                part if cfg!(windows) => parts.push(part.to_lowercase()),
                part => parts.push(part.to_string()),
            }
        }
        parts
    };
    clean(child).starts_with(&clean(parent))
}

pub fn is_strict_sub_path(parent: &str, child: &str) -> bool {
    is_same_or_sub_path(parent, child) && !is_same_or_sub_path(child, parent)
}

fn title_parts(title: &str) -> (String, Option<String>) {
    for prefix in settings::server().strings("sortingPrefixes") {
        let count = prefix.chars().count();
        if title.to_lowercase().starts_with(&format!("{prefix} ")) {
            let mut letters = prefix.chars();
            let first = letters.next().map(|c| c.to_uppercase().to_string()).unwrap_or_default();
            return (title.chars().skip(count + 1).collect(), Some(format!("{first}{}", letters.as_str())));
        }
    }
    (title.to_string(), None)
}

/// "The Book" => "Book"
pub fn title_ignore_prefix(title: &str) -> String {
    title_parts(title).0
}

/// "The Book" => "Book, The"
pub fn title_prefix_at_end(title: &str) -> String {
    match title_parts(title) {
        (rest, Some(prefix)) => format!("{rest}, {prefix}"),
        (rest, None) => rest,
    }
}

pub fn elapsed_pretty(seconds: f64) -> String {
    if seconds > 0.0 && seconds < 1.0 {
        return format!("{} ms", (seconds * 1000.0).floor());
    }
    if seconds < 60.0 {
        return format!("{} sec", seconds.floor());
    }
    let mut minutes = (seconds / 60.0).floor() as i64;
    if minutes < 70 {
        return format!("{minutes} min");
    }
    let mut hours = minutes / 60;
    minutes -= hours * 60;
    let days = hours / 24;
    hours -= days * 24;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days} d"));
    }
    if hours > 0 || (days > 0 && minutes > 0) {
        parts.push(format!("{hours} hr"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes} min"));
    }
    parts.join(" ")
}

pub fn seconds_to_timestamp(seconds: f64, include_ms: bool, always_hours: bool) -> String {
    let whole = seconds.floor() as i64;
    let (h, m, s) = (whole / 3600, whole / 60 % 60, whole % 60);
    let ms = if include_ms { format!(".{:03}", ((seconds - seconds.floor()) * 1000.0).round().min(999.0) as i64) } else { String::new() };
    if always_hours {
        format!("{h:02}:{m:02}:{s:02}{ms}")
    } else if h == 0 {
        format!("{m}:{s:02}{ms}")
    } else {
        format!("{h}:{m:02}:{s:02}{ms}")
    }
}

/// "1:02:03" => 3723
pub fn timestamp_to_seconds(text: &str) -> Option<f64> {
    let parts: Vec<f64> = text.split(':').map(|p| p.trim().parse().ok()).collect::<Option<_>>()?;
    match parts[..] {
        [s] => Some(s),
        [m, s] => Some(m * 60.0 + s),
        [h, m, s] => Some(h * 3600.0 + m * 60.0 + s),
        _ => None,
    }
}

pub fn is_uuid(text: &str) -> bool {
    text.len() == 36 && uuid::Uuid::parse_str(text).is_ok()
}

pub fn is_valid_asin(text: &str) -> bool {
    text.len() == 10 && text.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

pub fn levenshtein(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.to_lowercase().chars().collect(), b.to_lowercase().chars().collect());
    let mut row: Vec<usize> = (0..=a.len()).collect();
    for (j, cb) in b.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = j + 1;
        for (i, ca) in a.iter().enumerate() {
            let substitution = diagonal + (ca != cb) as usize;
            diagonal = row[i + 1];
            row[i + 1] = substitution.min(row[i] + 1).min(row[i + 1] + 1);
        }
    }
    row[a.len()]
}

/// 1 for the same text, 0 for nothing in common
pub fn similarity(a: &str, b: &str) -> f64 {
    let longest = a.chars().count().max(b.chars().count());
    if longest == 0 {
        return 1.0;
    }
    1.0 - levenshtein(a, b) as f64 / longest as f64
}

/// A name for a file that every system accepts
pub fn sanitize_filename(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let name: String = name.nfc().collect();
    let name = name.replacen(':', " - ", 1);
    let mut name: String = name.chars().filter(|c| !matches!(c, '/' | '?' | '<' | '>' | '\\' | ':' | '*' | '|' | '"') && !matches!(*c as u32, 0..=0x1f | 0x80..=0x9f)).collect();
    if name.chars().all(|c| c == '.') {
        name.clear();
    }
    let stem = name.split('.').next().unwrap_or("").to_lowercase();
    let numbered = |p: &str| stem.strip_prefix(p).is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit());
    if ["con", "prn", "aux", "nul"].contains(&stem.as_str()) || numbered("com") || numbered("lpt") {
        name.clear();
    }
    let name = name.trim_end_matches(['.', ' ']);
    let mut out = String::new();
    for c in name.chars() {
        if !(c.is_whitespace() && out.ends_with(' ')) {
            out.push(if c.is_whitespace() { ' ' } else { c });
        }
    }
    // 255 bytes in UTF-16, like the original
    let size = |s: &str| s.encode_utf16().count() * 2;
    let ext = extname(&out).to_string();
    if size(&out) > 255 {
        let base = &out[..out.len() - ext.len()];
        let mut short = String::new();
        for c in base.chars() {
            if size(&short) + c.len_utf16() * 2 > 255usize.saturating_sub(size(&ext)) {
                break;
            }
            short.push(c);
        }
        out = format!("{}{ext}", short.trim());
    }
    out
}

pub fn audio_mime_type(ext: &str) -> Option<&'static str> {
    Some(match ext.trim_start_matches('.').to_lowercase().as_str() {
        "mp3" | "mpeg" | "mpg" => "audio/mpeg",
        "m4b" | "m4a" | "mp4" => "audio/mp4",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "wma" => "audio/x-ms-wma",
        "aiff" | "aif" => "audio/x-aiff",
        "webm" | "webma" => "audio/webm",
        "mka" => "audio/x-matroska",
        "awb" => "audio/amr-wb",
        "caf" => "audio/x-caf",
        _ => return None,
    })
}

pub fn mime_type(path: &str) -> &'static str {
    let ext = format_of(path);
    if let Some(audio) = audio_mime_type(&ext) {
        return audio;
    }
    match ext.as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "map" => "application/json",
        "txt" | "nfo" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "wasm" => "application/wasm",
        "xml" | "opf" | "abs" => "application/xml",
        "wav" => "audio/wav",
        "epub" => "application/epub+zip",
        "pdf" => "application/pdf",
        "mobi" => "application/x-mobipocket-ebook",
        "azw3" => "application/vnd.amazon.mobi8-ebook",
        "cbr" => "application/vnd.comicbook-rar",
        "cbz" => "application/vnd.comicbook+zip",
        "zip" => "application/zip",
        "m3u8" => "application/vnd.apple.mpegurl",
        "ts" => "video/mp2t",
        "m4s" => "video/iso.segment",
        _ => "application/octet-stream",
    }
}

pub const IMAGE_TYPES: &[&str] = &["png", "jpg", "jpeg", "webp"];
pub const AUDIO_TYPES: &[&str] = &["m4b", "mp3", "m4a", "flac", "opus", "ogg", "oga", "mp4", "aac", "wma", "aiff", "aif", "wav", "webm", "webma", "mka", "awb", "caf", "mpg", "mpeg"];
pub const EBOOK_TYPES: &[&str] = &["epub", "pdf", "mobi", "azw3", "cbr", "cbz"];

pub fn file_type(format: &str) -> &'static str {
    match format {
        f if IMAGE_TYPES.contains(&f) => "image",
        f if AUDIO_TYPES.contains(&f) => "audio",
        f if EBOOK_TYPES.contains(&f) => "ebook",
        "txt" | "nfo" => "text",
        "opf" | "abs" | "xml" | "json" => "metadata",
        _ => "unknown",
    }
}

/// The time zone of this computer, such as "America/New_York"
pub fn time_zone() -> String {
    let chosen = std::env::var("TZ").ok().filter(|tz| tz.contains('/') || tz == "UTC");
    chosen.or_else(|| iana_time_zone::get_timezone().ok()).unwrap_or_else(|| "UTC".into())
}

/// Text in a web address
pub fn encode_uri(text: &str) -> String {
    const KEEP: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'!').remove(b'~').remove(b'*').remove(b'\'').remove(b'(').remove(b')');
    percent_encoding::utf8_percent_encode(text, KEEP).to_string()
}

pub fn decode_uri(text: &str) -> String {
    percent_encoding::percent_decode_str(text).decode_utf8_lossy().into_owned()
}

/// Order of titles and names as people expect it: 2 before 10, upper and lower case and accents make no difference
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    const SIGNS: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    let rank = |c: char| match c {
        c if c.is_whitespace() => (0, 0),
        c if c.is_alphanumeric() => (2, c as u32),
        c => (1, SIGNS.find(c).map_or(1000 + c as u32, |i| i as u32)),
    };
    let (a, b) = (crate::db::unaccent(a).to_lowercase(), crate::db::unaccent(b).to_lowercase());
    let (mut a, mut b) = (a.as_str(), b.as_str());
    let digits = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    loop {
        let (x, y) = match (a.chars().next(), b.chars().next()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) => (x, y),
        };
        if x.is_ascii_digit() && y.is_ascii_digit() {
            let (na, nb) = (digits(a), digits(b));
            let (va, vb) = (a[..na].trim_start_matches('0'), b[..nb].trim_start_matches('0'));
            match va.len().cmp(&vb.len()).then_with(|| va.cmp(vb)) {
                Ordering::Equal => {}
                different => return different,
            }
            a = &a[na..];
            b = &b[nb..];
            continue;
        }
        match rank(x).cmp(&rank(y)) {
            Ordering::Equal => {}
            different => return different,
        }
        a = &a[x.len_utf8()..];
        b = &b[y.len_utf8()..];
    }
}

/// Filters are sent as base64 in a web address
pub fn decode_filter(text: &str) -> String {
    use base64::Engine;
    let text: String = decode_uri(text).chars().filter(|c| !c.is_whitespace() && *c != '=').map(|c| if c == '-' { '+' } else if c == '_' { '/' } else { c }).collect();
    let bytes = base64::engine::general_purpose::STANDARD_NO_PAD.decode(&text).unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(extname("a/b.c/Book One.M4B"), ".M4B");
        assert_eq!(extname("a/.hidden"), "");
        assert_eq!(dirname("/a/b"), "/a");
        assert_eq!(dirname("b"), ".");
        assert!(is_same_or_sub_path("/a/b", "/a/b/"));
        assert!(!is_same_or_sub_path("/a/b", "/a/bc"));
        assert!(!is_same_or_sub_path("/a/b", "/a/b/../c"));
        assert!(!is_strict_sub_path("/a/b", "/a/b"));
    }

    #[test]
    fn times() {
        assert_eq!(elapsed_pretty(0.5), "500 ms");
        assert_eq!(elapsed_pretty(4200.0), "1 hr 10 min");
        assert_eq!(elapsed_pretty(90000.0), "1 d 1 hr");
        assert_eq!(seconds_to_timestamp(3723.5, true, false), "1:02:03.500");
        assert_eq!(seconds_to_timestamp(63.0, false, true), "00:01:03");
        assert_eq!(timestamp_to_seconds("1:02:03"), Some(3723.0));
    }

    #[test]
    fn file_names() {
        assert_eq!(sanitize_filename("Saga: Book 1?"), "Saga - Book 1");
        assert_eq!(sanitize_filename("con.txt"), "");
        assert_eq!(sanitize_filename("..."), "");
        assert_eq!(sanitize_filename("a  b. "), "a b");
        assert!(sanitize_filename(&format!("{}.mp3", "x".repeat(300))).ends_with("x.mp3"));
    }

    #[test]
    fn natural_order() {
        let mut names = vec!["Book 10", "book 2", "Éclair", "eagle", "Zoo", "1.5", "1", "", "_x"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["", "_x", "1", "1.5", "book 2", "Book 10", "eagle", "Éclair", "Zoo"]);
        assert_eq!(decode_filter("RmFudGFzeQ%3D%3D"), "Fantasy");
    }

    #[test]
    fn distances() {
        assert_eq!(levenshtein("kitten", "Sitting"), 3);
        assert_eq!(similarity("", ""), 1.0);
    }
}
