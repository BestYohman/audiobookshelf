//! The web pages. They are inside of the program.
use crate::cfg::cfg;
use crate::http::{content, redirect, text, with, Res};
use crate::util;
use axum::body::Body;
use axum::http::{HeaderMap, Method};
use rust_embed::{EmbeddedFile, RustEmbed};

#[derive(RustEmbed)]
#[folder = "../client/dist"]
struct Files;

/// Pages for one book, one library and so on. The web page finds out itself which one it is.
const DYNAMIC: &[&str] = &[
    "/item/:", "/author/:", "/audiobook/:/chapters", "/audiobook/:/edit", "/audiobook/:/manage", "/library/:", "/library/:/search", "/library/:/bookshelf/:?", "/library/:/authors",
    "/library/:/narrators", "/library/:/stats", "/library/:/series/:?", "/library/:/podcast/search", "/library/:/podcast/latest", "/library/:/podcast/download-queue",
    "/config/users/:", "/config/users/:/sessions", "/config/item-metadata-utils/:", "/collection/:", "/playlist/:", "/share/:",
];

fn is_dynamic(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    DYNAMIC.iter().any(|route| {
        let route: Vec<&str> = route.split('/').filter(|p| !p.is_empty()).collect();
        let required = route.iter().filter(|p| **p != ":?").count();
        (required..=route.len()).contains(&parts.len()) && route.iter().zip(&parts).all(|(r, p)| r.starts_with(':') || r.eq_ignore_ascii_case(p))
    })
}

fn send(file: EmbeddedFile, name: &str, headers: &HeaderMap, method: &Method) -> Res {
    let hash: String = file.metadata.sha256_hash()[..12].iter().map(|b| format!("{b:02x}")).collect();
    let etag = format!("W/\"{hash}\"");
    let same = headers.get("if-none-match").and_then(|v| v.to_str().ok()).is_some_and(|v| v.split(',').any(|t| t.trim() == etag));
    let length = file.data.len();
    let body = match file.data {
        _ if same || method == Method::HEAD => Body::empty(),
        std::borrow::Cow::Borrowed(data) => Body::from(data),
        std::borrow::Cow::Owned(data) => Body::from(data),
    };
    let mut response = content(util::mime_type(name), body);
    if same {
        *response.status_mut() = axum::http::StatusCode::NOT_MODIFIED;
    } else {
        response = with(response, "content-length", &length.to_string());
    }
    Ok(with(with(response, "etag", &etag), "cache-control", "public, max-age=0"))
}

pub fn serve(method: &Method, path: &str, original: &str, headers: &HeaderMap) -> Res {
    if method == Method::GET || method == Method::HEAD {
        let (before, query) = original.split_once('?').map_or((original, String::new()), |(p, q)| (p, format!("?{q}")));
        if before == cfg().base && !before.is_empty() {
            return redirect(301, &format!("{before}/{query}"));
        }
        let name = util::decode_uri(path.trim_start_matches('/'));
        if !name.is_empty() && !name.ends_with('/') {
            if let Some(file) = Files::get(&name) {
                return send(file, &name, headers, method);
            }
        }
        let index = format!("{}index.html", if name.is_empty() || name.ends_with('/') { name.clone() } else { format!("{name}/") });
        if let Some(file) = Files::get(&index) {
            if name.is_empty() || name.ends_with('/') {
                return send(file, &index, headers, method);
            }
            return redirect(301, &format!("{before}/{query}"));
        }
        if is_dynamic(path) {
            if let Some(file) = Files::get("index.html") {
                return send(file, "index.html", headers, method);
            }
        }
    }
    let shown = if original.starts_with(&cfg().base) { path } else { original };
    text(404, format!("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>Error</title>\n</head>\n<body>\n<pre>Cannot {method} {}</pre>\n</body>\n</html>\n", crate::html::strip_tags(shown)))
}
