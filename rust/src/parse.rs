//! Reads the files that come with books: OPF, NFO, EPUB, comics, and markers of OverDrive.
use crate::json::{num, obj, Obj, J};
use crate::util::{extname, natural_cmp, IMAGE_TYPES};
use crate::xml::{self, Node};
use crate::{debug, error, html, warn};
use anyhow::{bail, Context, Result};
use regex::Regex;
use serde_json::{json, Value};
use std::io::{Read, Seek};
use std::sync::LazyLock;

fn unique(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for name in names {
        let name = name.trim().to_string();
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// "Mistborn #1.5"
pub fn series(text: &str) -> Option<Value> {
    static SEQUENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r" #([^#\s]+)$").expect("fixed pattern"));
    if text.is_empty() {
        return None;
    }
    Some(match SEQUENCE.captures(text) {
        Some(found) => json!({ "name": &text[..text.len() - found[0].len()], "sequence": &found[1] }),
        None => json!({ "name": text, "sequence": null }),
    })
}

// OPF, in e-books and next to books

pub fn opf(text: &str) -> Option<Obj> {
    opf_details(&xml::parse(text)?)
}

fn opf_details(package: &Node) -> Option<Obj> {
    if package.name.rsplit(':').next() != Some("package") {
        return None;
    }
    let meta = package.local_first("metadata")?;
    let metas: Vec<&Node> = meta.children.iter().filter(|c| c.name.rsplit(':').next() == Some("meta")).collect();
    let refined = |id: Option<&str>, property: &str| {
        let id = format!("#{}", id?);
        metas.iter().find(|m| m.attribute("refines") == Some(&id) && m.attribute("property") == Some(property)).map(|m| m.text.trim().to_string())
    };
    let by_role = |role: &str| {
        let people = meta.all("dc:creator").filter(|c| refined(c.attribute("id"), "role").or_else(|| c.local_attribute("role").map(str::to_string)).as_deref() == Some(role));
        unique(people.map(|c| c.text.clone()))
    };
    let named = |name: &str| metas.iter().find(|m| m.attribute("name") == Some(name)).and_then(|m| m.attribute("content"));
    let mut narrators = by_role("nrt");
    if narrators.is_empty() {
        let custom = named("calibre:user_metadata:#narrators").and_then(|t| serde_json::from_str::<Value>(&t.replace("&quot;", "\"")).ok());
        narrators = custom.map(|c| unique(c.strings("#value#"))).unwrap_or_default();
    }
    let identifier = |scheme: &str| meta.all("dc:identifier").find(|i| i.local_attribute("scheme") == Some(scheme)).map(|i| i.text.trim().to_string()).filter(|t| !t.is_empty());
    let year = meta.text_of("dc:date").and_then(|d| d.split('-').next().map(str::to_string)).filter(|y| y.len() == 4 && y.bytes().all(|b| b.is_ascii_digit()));
    let description = meta.text_of("dc:description").map(|d| html::strip_tags(&d.replace("&lt;", "<").replace("&gt;", ">")));
    Some(obj(json!({
        "title": meta.text_of("dc:title"), "subtitle": meta.text_of("dc:subtitle"), "authors": by_role("aut"), "narrators": narrators, "publishedYear": year,
        "publisher": meta.text_of("dc:publisher"), "isbn": identifier("ISBN"), "asin": identifier("ASIN"), "description": description,
        "genres": unique(meta.all("dc:subject").map(|n| n.text.clone())), "language": meta.text_of("dc:language"), "series": calibre_series(&metas),
        "tags": unique(meta.all("dc:tag").map(|n| n.text.clone()))
    })))
}

fn calibre_series(metas: &[&Node]) -> Vec<Value> {
    let content = |m: &&Node, name: &str| m.attribute("name").filter(|n| *n == name).and(m.attribute("content")).map(str::trim).filter(|c| !c.is_empty()).map(str::to_string);
    let mut out: Vec<(String, Option<String>)> = vec![];
    for (i, meta) in metas.iter().enumerate() {
        if let Some(name) = content(meta, "calibre:series").filter(|n| !out.iter().any(|(o, _)| o == n)) {
            out.push((name, metas.get(i + 1).and_then(|m| content(m, "calibre:series_index"))));
        }
    }
    if let [(_, sequence @ None)] = &mut out[..] {
        *sequence = metas.iter().find_map(|m| content(m, "calibre:series_index"));
    }
    out.into_iter().map(|(name, sequence)| json!({ "name": name, "sequence": sequence })).collect()
}

// NFO

pub fn nfo(text: &str) -> Obj {
    static KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.*?):(.*)$").expect("fixed pattern"));
    static YEAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d{4}").expect("fixed pattern"));
    let list = |text: &str| text.split(',').map(str::trim).filter(|v| !v.is_empty()).map(Value::from).collect::<Vec<_>>();
    let mut out = Obj::new();
    let mut description: Option<String> = None;
    for line in text.lines() {
        if line.trim().eq_ignore_ascii_case("book description") {
            description.get_or_insert_default();
            continue;
        }
        if let Some(description) = description.as_mut() {
            if line.trim().is_empty() || !line.trim().chars().all(|c| c == '=') {
                description.push_str(line);
                description.push('\n');
            }
            continue;
        }
        let Some(found) = KEY.captures(line) else { continue };
        let (key, value) = (found[1].trim().to_lowercase(), found[2].trim().to_string());
        if value.is_empty() {
            continue;
        }
        let (name, value): (&str, Value) = match key.as_str() {
            "title" => match value.split_once(": ") {
                Some((title, subtitle)) => {
                    out.insert("subtitle".into(), subtitle.trim().into());
                    ("title", title.trim().into())
                }
                None => ("title", value.into()),
            },
            "author" => ("authors", list(&value).into()),
            "narrator" | "read by" => ("narrators", list(&value).into()),
            "series name" => ("seriesName", value.into()),
            "position in series" => ("sequence", value.into()),
            "genre" => ("genres", list(&value).into()),
            "tags" => ("tags", list(&value).into()),
            "copyright" | "audible.com release" | "audiobook copyright" | "book copyright" | "recording copyright" | "release date" | "date" => match YEAR.find_iter(&value).last() {
                Some(year) => ("publishedYear", year.as_str().into()),
                None => continue,
            },
            "unabridged" => ("abridged", (value.to_lowercase() != "yes").into()),
            "abridged" => ("abridged", (value.to_lowercase() != "no").into()),
            "publisher" => ("publisher", value.into()),
            "asin" => ("asin", value.into()),
            "isbn" | "isbn-10" | "isbn-13" => ("isbn", value.into()),
            "language" | "lang" => ("language", value.into()),
            _ => continue,
        };
        out.insert(name.into(), value);
    }
    if let Some(description) = description.filter(|d| !d.trim().is_empty()) {
        out.insert("description".into(), description.trim().into());
    }
    if let Some(name) = out.remove("seriesName") {
        let sequence = out.remove("sequence").unwrap_or_default();
        out.insert("series".into(), json!([{ "name": name, "sequence": sequence }]));
    }
    out.remove("sequence");
    out
}

// E-books

/// What is found in an e-book: details, and the path of its cover inside of the file
pub struct Ebook {
    pub details: Obj,
    pub cover: Option<String>,
}

fn zip_text(zip: &mut zip::ZipArchive<impl Read + Seek>, name: &str) -> Result<String> {
    let mut data = vec![];
    zip.by_name(name).with_context(|| format!("No {name}"))?.take(50 * 1024 * 1024).read_to_end(&mut data)?;
    Ok(String::from_utf8_lossy(&data).into_owned())
}

fn open_zip(path: &str) -> Result<zip::ZipArchive<std::io::BufReader<std::fs::File>>> {
    Ok(zip::ZipArchive::new(std::io::BufReader::new(std::fs::File::open(path)?))?)
}

/// "OEBPS" and "../images/a.jpg" => "images/a.jpg"
fn join_inside(folder: &str, name: &str) -> String {
    let mut parts: Vec<&str> = folder.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    for part in name.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(parts.pop()),
            part => parts.push(part),
        }
    }
    parts.join("/")
}

fn read_epub(path: &str) -> Result<Ebook> {
    let mut zip = open_zip(path)?;
    let container = xml::parse(&zip_text(&mut zip, "META-INF/container.xml")?).context("Broken container.xml")?;
    let package_path = container.first("rootfiles").and_then(|r| r.first("rootfile")).and_then(|r| r.attribute("full-path")).context("No package in container.xml")?.to_string();
    let package = xml::parse(&zip_text(&mut zip, &package_path)?).context("Broken package")?;
    let details = opf_details(&package).context("No details in the package")?;
    let cover_id = package
        .local_first("metadata")
        .and_then(|m| m.children.iter().find(|m| m.name.ends_with("meta") && m.attribute("name") == Some("cover")))
        .and_then(|m| m.attribute("content").map(str::to_string));
    let items: Vec<&Node> = package.local_first("manifest").map(|m| m.children.iter().collect()).unwrap_or_default();
    let cover = items
        .iter()
        .find(|i| cover_id.is_some() && i.attribute("id") == cover_id.as_deref())
        .or_else(|| items.iter().find(|i| i.attribute("properties").is_some_and(|p| p.split(' ').any(|p| p == "cover-image"))))
        .or_else(|| items.iter().find(|i| i.attribute("media-type").is_some_and(|t| t.starts_with("image/"))))
        .and_then(|i| i.attribute("href"));
    let folder = package_path.rfind('/').map_or("", |i| &package_path[..i]);
    let cover = cover.map(|href| {
        let plain = join_inside(folder, href);
        // Some books write %20 in the list, others do not
        if zip.index_for_name(&plain).is_some() { plain } else { join_inside(folder, &crate::util::decode_uri(href)) }
    });
    if cover.is_none() {
        warn!("Cover image not found in manifest for epub at \"{path}\"");
    }
    Ok(Ebook { details, cover })
}

fn is_rar(path: &str) -> bool {
    let mut start = [0u8; 4];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut start)).is_ok() && &start == b"Rar!"
}

fn names_inside(path: &str) -> Result<Vec<String>> {
    if is_rar(path) {
        let entries = unrar::Archive::new(path).open_for_listing()?;
        return Ok(entries.flatten().filter(|e| e.is_file()).map(|e| e.filename.to_string_lossy().into_owned()).collect());
    }
    Ok(open_zip(path)?.file_names().filter(|n| !n.ends_with('/')).map(str::to_string).collect())
}

/// One file out of an e-book or comic
pub fn extract(path: &str, name: &str) -> Result<Vec<u8>> {
    if is_rar(path) {
        let mut archive = unrar::Archive::new(path).open_for_processing()?;
        while let Some(header) = archive.read_header()? {
            if header.entry().filename.to_string_lossy() == name {
                return Ok(header.read()?.0);
            }
            archive = header.skip()?;
        }
        bail!("No {name} in {path}");
    }
    let mut zip = open_zip(path)?;
    let mut out = vec![];
    zip.by_name(name).with_context(|| format!("No {name} in {path}"))?.read_to_end(&mut out)?;
    Ok(out)
}

fn read_comic(path: &str) -> Result<Ebook> {
    let mut names = names_inside(path)?;
    names.sort_by(|a, b| natural_cmp(a, b));
    let mut details = Obj::new();
    if names.iter().any(|n| n == "ComicInfo.xml") {
        if let Some(info) = xml::parse(&String::from_utf8_lossy(&extract(path, "ComicInfo.xml")?)) {
            let (name, number) = (info.text_of("Series"), info.text_of("Number"));
            if let Some(name) = name {
                details.insert("title".into(), number.as_ref().map_or(name.clone(), |n| format!("{name} {n}")).into());
                details.insert("series".into(), json!([{ "name": name, "sequence": number }]));
            }
            details.insert("description".into(), info.text_of("Summary").into());
        }
    }
    let cover = names.into_iter().find(|n| IMAGE_TYPES.contains(&extname(n).to_lowercase().trim_start_matches('.')));
    Ok(Ebook { details, cover })
}

pub fn ebook(path: &str, format: &str) -> Option<Ebook> {
    debug!("Parsing metadata from {format} at \"{path}\"");
    let result = match format {
        "epub" => read_epub(path),
        "cbz" | "cbr" => read_comic(path),
        _ => return None,
    };
    result.inspect_err(|err| error!("Failed to read the e-book \"{path}\": {err:#}")).ok()
}

// Chapters of OverDrive

pub fn overdrive_chapters(files: &[Value]) -> Vec<Value> {
    static EXTRA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[(]\d|[cC]ontinued").expect("fixed pattern"));
    let marks: Vec<Node> = files.iter().filter_map(|f| f.g("metaTags").opt("tagOverdriveMediaMarker")).filter_map(xml::parse).collect();
    if marks.is_empty() || marks.len() != files.len() {
        return vec![];
    }
    let mut start = 0.0;
    let mut out: Vec<Value> = vec![];
    for (file, marks) in files.iter().zip(&marks) {
        for mark in marks.all("Marker") {
            let (name, time) = (mark.text_of("Name").unwrap_or_default(), mark.text_of("Time").unwrap_or_default());
            if !EXTRA.is_match(&name) {
                let time = time.split(':').fold(0.0, |sum, part| sum * 60.0 + part.trim().parse::<f64>().unwrap_or(0.0));
                out.push(json!({ "id": out.len(), "start": num(start + time), "title": name }));
            }
        }
        start += file.f("duration");
    }
    for i in 0..out.len() {
        out[i]["end"] = out.get(i + 1).map_or_else(|| num(start), |next| next["start"].clone());
    }
    out
}

/// Feeds in a list of podcasts of another app
pub fn opml(text: &str) -> Vec<Value> {
    let mut out = vec![];
    if let Some(root) = xml::parse(text) {
        root.visit(&mut |node| {
            if node.name.eq_ignore_ascii_case("outline") && node.attribute("type") == Some("rss") {
                if let Some(url) = node.attribute("xmlUrl") {
                    let title = node.attribute("title").filter(|t| !t.is_empty()).or(node.attribute("text")).unwrap_or("");
                    out.push(json!({ "title": title, "feedUrl": url }));
                }
            }
        });
    }
    out
}

// Browsers

/// Name of the browser, system and device of a listener
pub fn user_agent(text: &str) -> Obj {
    let after = |mark: &str| text.split_once(mark).map(|(_, rest)| rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '_').collect::<String>().replace('_', "."));
    let mut out = Obj::new();
    let mut set = |key: &str, value: String| {
        if !value.is_empty() {
            out.insert(key.into(), value.into());
        }
    };
    let mobile = text.contains("Mobile");
    let browsers = [
        ("Edg/", "Edge"), ("EdgA/", "Edge"), ("EdgiOS/", "Edge"), ("OPR/", "Opera"), ("SamsungBrowser/", "Samsung Internet"), ("Vivaldi/", "Vivaldi"), ("Firefox/", "Firefox"),
        ("FxiOS/", "Firefox"), ("Electron/", "Electron"), ("CriOS/", "Chrome"), ("Chrome/", "Chrome"), ("Version/", "Safari"),
    ];
    if let Some((mark, name)) = browsers.iter().find(|(mark, name)| text.contains(mark) && (*name != "Safari" || text.contains("Safari/"))) {
        let name = match *name {
            "Chrome" if text.contains("; wv)") => "Chrome WebView",
            "Safari" | "Firefox" | "Chrome" if mobile && (*name != "Chrome" || text.contains("Android")) => &format!("Mobile {name}"),
            name => name,
        };
        set("browserName", name.into());
        set("browserVersion", after(mark).unwrap_or_default());
    }
    if text.contains("Windows NT") {
        set("osName", "Windows".into());
        let version = after("Windows NT ").unwrap_or_default();
        set("osVersion", match version.as_str() { "6.1" => "7".into(), "6.2" => "8".into(), "6.3" => "8.1".into(), "10.0" => "10".into(), _ => version });
    } else if let Some(device) = ["iPhone", "iPad", "iPod"].iter().find(|d| text.contains(*d)) {
        set("osName", "iOS".into());
        set("osVersion", after(" OS ").unwrap_or_default());
        set("deviceType", if *device == "iPad" { "tablet" } else { "mobile" }.into());
        set("model", device.to_string());
        set("vendor", "Apple".into());
    } else if text.contains("Mac OS X") {
        set("osName", "Mac OS".into());
        set("osVersion", after("Mac OS X ").unwrap_or_default());
        set("model", "Macintosh".into());
        set("vendor", "Apple".into());
    } else if text.contains("Android") {
        set("osName", "Android".into());
        set("osVersion", after("Android ").unwrap_or_default());
        set("deviceType", if mobile { "mobile" } else { "tablet" }.into());
        let model = text.split_once("Android ").and_then(|(_, r)| r.split_once("; ")).and_then(|(_, r)| r.split([')', ';']).next()).map(|m| m.split(" Build").next().unwrap_or("").trim().to_string());
        set("model", model.unwrap_or_default());
    } else if text.contains("CrOS") {
        set("osName", "Chromium OS".into());
    } else if text.contains("Linux") {
        set("osName", "Linux".into());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn series_text() {
        assert_eq!(series("Mistborn #1.5").unwrap(), json!({ "name": "Mistborn", "sequence": "1.5" }));
        assert_eq!(series("Mistborn").unwrap(), json!({ "name": "Mistborn", "sequence": null }));
    }

    #[test]
    fn opf_file() {
        let found = opf(r##"<?xml version="1.0"?><package xmlns="x"><metadata xmlns:dc="d" xmlns:opf="o">
            <dc:title>Book</dc:title><dc:creator opf:role="aut">A One</dc:creator><dc:creator opf:role="aut">B Two</dc:creator><dc:creator id="n">N Three</dc:creator>
            <meta refines="#n" property="role">nrt</meta><dc:date>1999-01-02</dc:date><dc:identifier opf:scheme="ISBN">123</dc:identifier>
            <dc:description>&lt;p&gt;Text&lt;/p&gt;</dc:description><dc:subject>X</dc:subject><dc:subject>X</dc:subject>
            <meta name="calibre:series" content="S"/><meta name="calibre:series_index" content="2"/></metadata></package>"##)
        .unwrap();
        assert_eq!(found["authors"], json!(["A One", "B Two"]));
        assert_eq!(found["narrators"], json!(["N Three"]));
        assert_eq!((found.s("title"), found.s("publishedYear"), found.s("isbn"), found.s("description")), ("Book", "1999", "123", "Text"));
        assert_eq!(found["genres"], json!(["X"]));
        assert_eq!(found["series"], json!([{ "name": "S", "sequence": "2" }]));
    }

    #[test]
    fn nfo_file() {
        let found = nfo("Title: Dune: Part One\nAuthor: Frank Herbert\nSeries Name: Dune\nPosition in Series: 1\nUnabridged: Yes\nCopyright: 1965\n\nBook Description\n================\nSand.\n");
        assert_eq!((found.s("title"), found.s("subtitle"), found.s("publishedYear"), found.s("description")), ("Dune", "Part One", "1965", "Sand."));
        assert_eq!(found["series"], json!([{ "name": "Dune", "sequence": "1" }]));
        assert_eq!(found["abridged"], json!(false));
    }

    #[test]
    fn browsers() {
        let ua = user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36");
        assert_eq!((ua.s("browserName"), ua.s("browserVersion"), ua.s("osName"), ua.s("osVersion")), ("Chrome", "120.0.0.0", "Windows", "10"));
        let ua = user_agent("Mozilla/5.0 (iPhone; CPU iPhone OS 17_2 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.2 Mobile/15E148 Safari/604.1");
        assert_eq!((ua.s("browserName"), ua.s("osName"), ua.s("osVersion"), ua.s("deviceType")), ("Mobile Safari", "iOS", "17.2", "mobile"));
    }
}
