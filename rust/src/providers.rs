//! Services on the internet that know books. Each gives a list of results in one common form.
use crate::json::{num, obj, to_f64, truthy, Obj, J};
use crate::util::{encode_uri, is_valid_asin, levenshtein};
use crate::{custom_providers, debug, error, html, info, net, warn};
use anyhow::{bail, Context, Result};
use futures_util::future::join_all;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);

pub const ALL: &[(&str, &str)] = &[
    ("google", "Google Books"),
    ("itunes", "iTunes"),
    ("openlibrary", "Open Library"),
    ("fantlab", "FantLab.ru"),
    ("audiobookcovers", "AudiobookCovers.com"),
    ("audible", "Audible.com"),
    ("audible.ca", "Audible.ca"),
    ("audible.uk", "Audible.co.uk"),
    ("audible.au", "Audible.com.au"),
    ("audible.fr", "Audible.fr"),
    ("audible.de", "Audible.de"),
    ("audible.jp", "Audible.co.jp"),
    ("audible.it", "Audible.it"),
    ("audible.in", "Audible.in"),
    ("audible.es", "Audible.es"),
];

async fn get(name: &str, url: &str, query: &[(&str, &str)]) -> Option<Value> {
    debug!("[{name}] {url} {query:?}");
    net::json_of(net::client().get(url).query(query), TIMEOUT).await.inspect_err(|err| error!("[{name}] search error: {err:#}")).ok()
}

/// Leaves out what the service does not say
fn clean(value: Value, optional: &[&str]) -> Value {
    let mut out = obj(value);
    out.retain(|key, value| !(value.is_null() && optional.contains(&key.as_str())));
    out.into()
}

fn joined(list: &Value, key: &str) -> Option<String> {
    list.as_array().map(|l| l.iter().map(|a| a.s(key)).collect::<Vec<_>>().join(", "))
}

fn year_of(date: &Value) -> Option<String> {
    date.as_str().and_then(|d| d.split('-').next()).filter(|y| !y.is_empty()).map(str::to_string)
}

// Audible, by way of Audnexus

fn audible_domain(region: &str) -> Option<&'static str> {
    Some(match region {
        "us" => ".com",
        "ca" => ".ca",
        "uk" => ".co.uk",
        "au" => ".com.au",
        "fr" => ".fr",
        "de" => ".de",
        "jp" => ".co.jp",
        "it" => ".it",
        "in" => ".in",
        "es" => ".es",
        _ => return None,
    })
}

/// "Book 2.5" => "2.5"
fn clean_sequence(text: &str) -> String {
    static NUMBER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"\.\d+|\d+(?:\.\d+)?").expect("fixed pattern"));
    NUMBER.find(text).map_or(text, |m| m.as_str()).to_string()
}

fn audible_result(item: &Value) -> Value {
    let mut series = vec![];
    for key in ["seriesPrimary", "seriesSecondary"] {
        if let Some(name) = item.g(key).opt("name") {
            series.push(json!({ "series": name, "sequence": clean_sequence(item[key].s("position")) }));
        }
    }
    let named = |kind: &str| {
        let mut out: Vec<&str> = vec![];
        for genre in item.arr("genres").iter().filter(|g| g.s("type") == kind) {
            if !out.contains(&genre.s("name")) {
                out.push(genre.s("name"));
            }
        }
        if out.is_empty() { Value::Null } else { json!(out) }
    };
    let language = item.opt("language").map(|l| l.chars().next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default() + l.get(1..).unwrap_or(""));
    let out = json!({
        "title": item.g("title"), "subtitle": item.opt("subtitle"), "author": joined(item.g("authors"), "name"), "narrator": joined(item.g("narrators"), "name"), "publisher": item.g("publisherName"),
        "publishedYear": year_of(item.g("releaseDate")), "description": item.opt("summary"), "cover": item.g("image"), "asin": item.g("asin"), "isbn": item.g("isbn"), "genres": named("genre"), "tags": named("tag"),
        "series": if series.is_empty() { Value::Null } else { series.into() }, "language": language, "duration": num(to_f64(item.g("runtimeLengthMin")).unwrap_or(0.0)), "region": item.opt("region"),
        "rating": if item.b("rating") { item["rating"].clone() } else { Value::Null }, "abridged": item.s("formatType") == "abridged", "explicit": item.b("isAdult")
    });
    clean(out, &["title", "publisher", "cover", "asin", "isbn"])
}

async fn audible_by_asin(asin: &str, region: &str) -> Option<Value> {
    let query: Vec<(&str, &str)> = if region.is_empty() { vec![] } else { vec![("region", region)] };
    get("Audible", &format!("https://api.audnex.us/books/{}", encode_uri(&asin.to_uppercase())), &query).await.filter(|b| b.b("asin"))
}

async fn audible(title: &str, author: &str, asin: &str, region: &str) -> Vec<Value> {
    let region = if audible_domain(region).is_some() { region } else { "" };
    for asin in [asin, title] {
        if is_valid_asin(&asin.to_uppercase()) {
            if let Some(book) = audible_by_asin(asin, region).await {
                return vec![audible_result(&book)];
            }
        }
    }
    let mut query = vec![("num_results", "10"), ("products_sort_by", "Relevance"), ("title", title)];
    if !author.is_empty() {
        query.push(("author", author));
    }
    let url = format!("https://api.audible{}/1.0/catalog/products", audible_domain(region).unwrap_or(".com"));
    let Some(found) = get("Audible", &url, &query).await else { return vec![] };
    let books: Vec<_> = found.arr("products").iter().filter_map(|p| p.opt("asin")).map(|asin| audible_by_asin(asin, region)).collect();
    join_all(books).await.iter().flatten().map(audible_result).collect()
}

// Audnexus: authors and chapters. It allows only so many requests.

async fn audnexus(path: &str, query: &[(&str, &str)]) -> Result<Value> {
    static LAST: tokio::sync::Mutex<Option<Instant>> = tokio::sync::Mutex::const_new(None);
    let query: Vec<&(&str, &str)> = query.iter().filter(|(_, v)| !v.is_empty()).collect();
    for _ in 0..5 {
        {
            let mut last = LAST.lock().await;
            if let Some(wait) = last.and_then(|l| Duration::from_millis(150).checked_sub(l.elapsed())) {
                tokio::time::sleep(wait).await;
            }
            *last = Some(Instant::now());
        }
        let response = net::client().get(format!("https://api.audnex.us{path}")).query(&query).timeout(Duration::from_secs(30)).send().await.map_err(net::short)?;
        if response.status().as_u16() == 429 {
            let wait = response.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()).unwrap_or(5u64).clamp(1, 60);
            warn!("[Audnexus] Rate limit exceeded. Retrying in {wait} seconds.");
            tokio::time::sleep(Duration::from_secs(wait)).await;
            continue;
        }
        if !response.status().is_success() {
            bail!("Request failed with status code {}", response.status().as_u16());
        }
        return serde_json::from_slice(&response.bytes().await.map_err(net::short)?).context("The answer is not JSON");
    }
    bail!("Too many requests")
}

/// Authors with a similar name: "name" and "asin"
pub async fn authors_by_name(name: &str, region: &str) -> Vec<Value> {
    info!("[Audnexus] Searching for author \"{name}\"");
    match audnexus("/authors", &[("name", name), ("region", region)]).await {
        Ok(Value::Array(found)) => found,
        Ok(_) => vec![],
        Err(err) => {
            error!("[Audnexus] Author ASIN request failed for {name}: {err:#}");
            vec![]
        }
    }
}

pub async fn author_by_asin(asin: &str, region: &str) -> Option<Value> {
    let asin = asin.to_uppercase();
    if !is_valid_asin(&asin) {
        return None;
    }
    let author = audnexus(&format!("/authors/{asin}"), &[("region", region)]).await.inspect_err(|err| error!("[Audnexus] Author request failed for {asin}: {err:#}")).ok()?;
    Some(json!({ "asin": author.g("asin"), "description": author.g("description"), "image": author.opt("image"), "name": author.g("name") }))
}

pub async fn author_by_name(name: &str, region: &str) -> Option<Value> {
    if name.is_empty() {
        return None;
    }
    let found = authors_by_name(name, region).await;
    let (distance, best) = found.iter().map(|a| (levenshtein(a.s("name"), name), a)).min_by_key(|(d, _)| *d)?;
    if distance > 3 {
        return None;
    }
    author_by_asin(best.s("asin"), region).await.filter(|a| a.b("name"))
}

pub async fn chapters_by_asin(asin: &str, region: &str) -> Option<Value> {
    let path = format!("/books/{}/chapters", encode_uri(&asin.to_uppercase()));
    audnexus(&path, &[("region", region)]).await.inspect_err(|err| error!("[Audnexus] Chapter ASIN request failed for {asin}/{region}: {err:#}")).ok()
}

// Google Books

async fn google(title: &str, author: &str) -> Vec<Value> {
    let mut query = format!("q=intitle:{}", encode_uri(title));
    if !author.is_empty() {
        query += &format!("+inauthor:{}", encode_uri(author));
    }
    let found = get("GoogleBooks", &format!("https://www.googleapis.com/books/v1/volumes?{query}"), &[]).await.unwrap_or_default();
    let result = |item: &Value| {
        let v = item.g("volumeInfo").as_object()?;
        let cover = v.g("imageLinks").as_object().and_then(|l| l.values().next_back()).and_then(Value::as_str).map(|l| l.replacen("http:", "https:", 1));
        let isbn = ["ISBN_13", "ISBN_10"].iter().find_map(|kind| v.arr("industryIdentifiers").iter().find(|i| i.s("type") == *kind)).and_then(|i| i.opt("identifier"));
        let out = json!({
            "id": item.g("id"), "title": v.g("title"), "subtitle": v.opt("subtitle"), "author": v.g("authors").as_array().map(|_| v.strings("authors").join(", ")), "publisher": v.g("publisher"),
            "publishedYear": year_of(v.g("publisherDate")).or(year_of(v.g("publishedDate"))), "description": v.g("description"), "cover": cover, "genres": v.g("categories"), "isbn": isbn
        });
        Some(clean(out, &["publisher", "description"]))
    };
    found.arr("items").iter().filter_map(result).collect()
}

// iTunes

async fn itunes(term: &str, kind: &str, country: &str) -> Vec<Value> {
    if term.is_empty() {
        return vec![];
    }
    let mut query = vec![("term", term), ("media", kind), ("entity", kind)];
    if !country.is_empty() {
        query.push(("country", country));
    }
    get("iTunes", "https://itunes.apple.com/search", &query).await.map(|f| f.arr("results").to_vec()).unwrap_or_default()
}

fn itunes_cover(data: &Value) -> Option<String> {
    if let Some(url) = data.opt("artworkUrl600") {
        return Some(url.to_string());
    }
    let sizes: Vec<(i64, &str)> = data.as_object()?.iter().filter_map(|(k, v)| Some((k.strip_prefix("artworkUrl")?.parse().ok()?, v.as_str()?))).collect();
    if let Some((_, url)) = sizes.iter().find(|(size, _)| *size > 600) {
        return Some(url.to_string());
    }
    let square = sizes.iter().find_map(|(size, url)| {
        let part = format!("{size}x{size}bb");
        url.contains(&part).then(|| url.replacen(&part, "600x600bb", 1))
    });
    square.or(sizes.last().map(|(_, url)| url.to_string()))
}

/// "A, B & C" => "A, B, C". A part without a space, like "Jr.", belongs to the name before it.
fn itunes_authors(text: &str) -> String {
    let without_commas = |name: &str| name.replace(',', "").split_whitespace().collect::<Vec<_>>().join(" ");
    let Some((first, last)) = text.trim().rsplit_once(" & ") else { return without_commas(text) };
    let mut names: Vec<String> = vec![];
    for piece in first.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        match names.last_mut() {
            Some(before) if !piece.contains(' ') => *before = format!("{before} {piece}"),
            _ => names.push(piece.to_string()),
        }
    }
    names.push(without_commas(last));
    names.retain(|n| !n.is_empty());
    names.join(", ")
}

async fn itunes_books(title: &str) -> Vec<Value> {
    let result = |d: &Value| {
        let out = json!({
            "id": d.g("collectionId"), "artistId": d.g("artistId"), "title": d.g("collectionName"), "author": itunes_authors(d.s("artistName")), "description": d.opt("description"),
            "publishedYear": year_of(d.g("releaseDate")), "genres": d.opt("primaryGenreName").map(|g| vec![g]), "cover": itunes_cover(d)
        });
        clean(out, &["id", "artistId", "title"])
    };
    itunes(title, "audiobook", "").await.iter().map(result).collect()
}

pub async fn podcasts(term: &str, country: &str) -> Vec<Value> {
    let result = |d: &Value| {
        let out = json!({
            "id": d.g("collectionId"), "artistId": if d.b("artistId") { d["artistId"].clone() } else { Value::Null }, "title": d.g("collectionName"), "artistName": d.g("artistName"),
            "description": html::sanitize(d.s("description")), "descriptionPlain": html::strip_tags(d.s("description")), "releaseDate": d.g("releaseDate"), "genres": d.arr("genres"), "cover": itunes_cover(d),
            "trackCount": d.g("trackCount"), "feedUrl": d.g("feedUrl"), "pageUrl": d.g("collectionViewUrl"), "explicit": d.s("trackExplicitness") == "explicit"
        });
        clean(out, &["id", "title", "artistName", "releaseDate", "trackCount", "feedUrl", "pageUrl"])
    };
    itunes(term, "podcast", country).await.iter().map(result).collect()
}

// Open Library

/// `fits` is asked before more is loaded, as there can be a hundred results
async fn open_library(title: &str, fits: impl Fn(&Value) -> bool) -> Vec<Value> {
    let found = get("OpenLibrary", "https://openlibrary.org/search.json", &[("title", title)]).await.unwrap_or_default();
    let result = |doc: Value| async move {
        let key = doc.str("key");
        let work = get("OpenLibrary", &format!("https://openlibrary.org{key}.json"), &[]).await;
        let edition = doc.opt("cover_edition_key");
        let year = to_f64(doc.g("first_publish_year")).filter(|y| *y > 0.0).map(|y| y.to_string()).or_else(|| year_of(work.as_ref()?.g("first_publish_date")).filter(|y| y.parse::<i64>().is_ok()));
        let mut out = json!({
            "title": doc.g("title"), "author": doc.g("author_name").as_array().map(|_| doc.strings("author_name").join(", ")), "publishedYear": year, "edition": edition,
            "cover": edition.map(|e| format!("https://covers.openlibrary.org/b/OLID/{e}-L.jpg"))
        });
        if let Some(work) = work {
            let covers: Vec<String> = work.arr("covers").iter().filter_map(Value::as_i64).filter(|c| *c > 0).map(|c| format!("https://covers.openlibrary.org/b/id/{c}-L.jpg")).collect();
            out["id"] = key.rsplit('/').next().into();
            out["key"] = key.as_str().into();
            out["covers"] = covers.into();
            out["first_publish_date"] = work.g("first_publish_date").clone();
            out["description"] = work.opt("description").or(work.g("description").opt("value")).into();
        }
        clean(out, &["edition", "first_publish_date"])
    };
    let books = found.arr("docs").iter().filter(|doc| fits(&json!({ "title": doc.g("title"), "author": doc.strings("author_name").join(", ") }))).take(20).cloned().map(result);
    join_all(books.collect::<Vec<_>>()).await
}

// FantLab

async fn fantlab(title: &str, author: &str) -> Vec<Value> {
    const NOT_BOOKS: &[i64] = &[7, 11, 12, 22, 23, 24, 25, 26, 46, 47, 49, 51, 52, 55, 56, 57];
    const ADDRESS: &str = "https://api.fantlab.ru";
    let text = format!("{title} {author}");
    let text = url::form_urlencoded::byte_serialize(text.trim().as_bytes()).collect::<String>().replace('+', "%20");
    let found = get("FantLab", &format!("{ADDRESS}/search-works?q={text}&page=1&onlymatches=1"), &[]).await.unwrap_or_default();
    let result = |id: Value| async move {
        let work = get("FantLab", &format!("{ADDRESS}/work/{id}/extended"), &[]).await.filter(Value::is_object)?;
        let editions = ["30", "10"].iter().find_map(|kind| Some(work.g("editions_blocks").g(kind)).filter(|e| !e.is_null()));
        let edition = editions.and_then(|e| e.arr("list").last());
        let mut image = None;
        if let Some(id) = edition.map(|e| e.g("edition_id")).filter(|id| truthy(id)) {
            image = get("FantLab", &format!("{ADDRESS}/edition/{id}"), &[]).await.and_then(|e| e.opt("image").map(str::to_string));
        }
        let image = image.or(work.opt("image").map(str::to_string));
        let names: Vec<&str> = work.arr("authors").iter().map(|a| a.s("name").trim()).filter(|n| !n.is_empty()).collect();
        let genre = work.g("classificatory").arr("genre_group").iter().find(|g| to_f64(g.g("genre_group_id")) == Some(1.0)).and_then(|g| g.arr("genre").first());
        let genres: Vec<&str> = genre.into_iter().flat_map(|g| std::iter::once(g.s("label")).chain(g.arr("genre").iter().map(|s| s.s("label")))).filter(|l| !l.is_empty()).collect();
        let out = json!({
            "id": work.g("work_id"), "title": work.g("work_name"), "subtitle": work.arr("work_name_alts").first().and_then(Value::as_str).filter(|s| !s.is_empty()),
            "author": if names.is_empty() { Value::Null } else { names.join(", ").into() }, "publisher": null, "publishedYear": work.g("work_year"), "description": work.g("work_description"),
            "cover": image.map(|i| format!("https://fantlab.ru{i}")), "genres": genres, "isbn": edition.and_then(|e| e.opt("isbn"))
        });
        Some(clean(out, &["publishedYear", "description"]))
    };
    let works = found.as_array().into_iter().flatten().filter(|i| !NOT_BOOKS.contains(&i.i("work_type_id"))).map(|i| result(i.g("work_id").clone()));
    join_all(works.collect::<Vec<_>>()).await.into_iter().flatten().collect()
}

async fn audiobook_covers(text: &str) -> Vec<Value> {
    let found = get("AudiobookCovers", "https://api.audiobookcovers.com/cover/bytext/", &[("q", text)]).await.unwrap_or_default();
    found.as_array().into_iter().flatten().filter_map(|i| Some(json!({ "cover": i.g("versions").g("png").opt("original")? }))).collect()
}

// Services that were added by an admin

fn as_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Array(list) => list.iter().map(|v| if v.is_array() { None } else { as_text(v) }).collect::<Option<Vec<_>>>().map(|l| l.join(",")),
        _ => None,
    }
}

fn custom_result(found: &Value) -> Value {
    let mut out = Obj::new();
    for key in ["title", "subtitle", "author", "narrator", "publisher", "publishedYear", "cover", "isbn", "asin", "language"] {
        if let Some(text) = as_text(found.g(key)) {
            out.insert(key.into(), text.into());
        }
    }
    if let Some(text) = found.opt("description") {
        out.insert("description".into(), html::sanitize(text).into());
    }
    for key in ["genres", "tags"] {
        let list: Vec<String> = match found.g(key) {
            Value::String(text) => text.split(',').map(str::to_string).collect(),
            Value::Array(list) if list.iter().all(Value::is_string) => found.strings(key),
            _ => continue,
        };
        let mut clean: Vec<String> = vec![];
        for name in list.iter().map(|n| n.trim()).filter(|n| !n.is_empty()) {
            if !clean.iter().any(|c| c == name) {
                clean.push(name.to_string());
            }
        }
        if !clean.is_empty() {
            out.insert(key.into(), clean.into());
        }
    }
    if !found.arr("series").is_empty() {
        let series = found.arr("series").iter().filter_map(|s| {
            let mut one = json!({ "series": s.opt("series")? });
            if let Some(sequence) = as_text(s.g("sequence")).filter(|t| !t.is_empty() && t != "0") {
                one["sequence"] = sequence.into();
            }
            Some(one)
        });
        out.insert("series".into(), series.collect());
    }
    if let Some(duration) = to_f64(found.g("duration")) {
        out.insert("duration".into(), num(duration));
    }
    out.into()
}

pub async fn custom(slug: &str, title: &str, author: &str, isbn: &str) -> Result<Vec<Value>> {
    let provider = custom_providers::find(slug)?.context("Custom provider not found for the given id")?;
    let mut query = vec![("mediaType", "book"), ("query", title)];
    for (key, value) in [("author", author), ("isbn", isbn)] {
        if !value.is_empty() {
            query.push((key, value));
        }
    }
    let mut request = net::client().get(format!("{}/search", provider.s("url").trim_end_matches('/'))).query(&query);
    if let Some(value) = provider.opt("authHeaderValue") {
        request = request.header("authorization", value);
    }
    let found = net::json_of(request, TIMEOUT).await?;
    let matches = found.g("matches").as_array().context("Custom provider returned malformed response")?;
    Ok(matches.iter().map(custom_result).collect())
}

/// Asks one of the built-in services
pub async fn search(provider: &str, title: &str, author: &str, asin: &str, fits: impl Fn(&Value) -> bool) -> Vec<Value> {
    debug!("Book Search: title: \"{title}\", author: \"{author}\", provider: {provider}");
    let mut books = match provider {
        "itunes" => itunes_books(title).await,
        "openlibrary" => open_library(title, fits).await,
        "fantlab" => fantlab(title, author).await,
        "audiobookcovers" => audiobook_covers(title).await,
        p if p.starts_with("audible") => audible(title, author, asin, p.split_once('.').map_or("", |(_, region)| region)).await,
        _ => google(title, author).await,
    };
    for book in &mut books {
        if let Some(text) = book.opt("description").map(html::sanitize) {
            book["descriptionPlain"] = html::strip_tags(&text).into();
            book["description"] = text.into();
        }
    }
    books
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn itunes_details() {
        assert_eq!(itunes_authors("Sammy Davis, Jr."), "Sammy Davis Jr.");
        assert_eq!(itunes_authors("Ann Lee, Bob Ray, Jr. & Cid Fox"), "Ann Lee, Bob Ray Jr., Cid Fox");
        assert_eq!(itunes_cover(&json!({ "artworkUrl60": "x/60x60bb.jpg", "artworkUrl100": "x/100x100bb.jpg" })).as_deref(), Some("x/600x600bb.jpg"));
    }

    #[test]
    fn audible_details() {
        let book = audible_result(&json!({
            "asin": "B0", "title": "T", "authors": [{ "name": "A" }, { "name": "B" }], "releaseDate": "2010-08-31T00:00:00", "language": "english", "runtimeLengthMin": "120",
            "seriesPrimary": { "name": "S", "position": "Book 1.5" }, "genres": [{ "type": "genre", "name": "G" }, { "type": "tag", "name": "T" }], "formatType": "unabridged"
        }));
        assert_eq!((book.s("author"), book.s("publishedYear"), book.s("language")), ("A, B", "2010", "English"));
        assert_eq!((book["duration"].clone(), book["series"].clone(), book["tags"].clone()), (json!(120), json!([{ "series": "S", "sequence": "1.5" }]), json!(["T"])));
    }

    #[test]
    fn custom_details() {
        let book = custom_result(&json!({ "title": "T", "publishedYear": 1999, "narrator": ["A", "B"], "genres": "X, Y,X", "series": [{ "series": "S", "sequence": 2 }, {}], "duration": "90", "cover": null }));
        assert_eq!(book, json!({ "title": "T", "narrator": "A,B", "publishedYear": "1999", "genres": ["X", "Y"], "series": [{ "series": "S", "sequence": "2" }], "duration": 90 }));
    }
}
