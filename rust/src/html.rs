//! Descriptions of books come from many places. Only harmless formatting stays in them.
use std::collections::HashMap;
use std::sync::LazyLock;

const ALLOWED: &[&str] = &["p", "ol", "ul", "li", "a", "strong", "em", "del", "br", "b", "i"];
/// The text inside of these goes too
const DROP_CONTENT: &[&str] = &["script", "style", "textarea", "option"];

static ENTITIES: LazyLock<HashMap<&'static str, String>> = LazyLock::new(|| {
    let to_char = |hex: &str| u32::from_str_radix(hex, 16).ok().and_then(char::from_u32);
    include_str!("../entities.txt").lines().filter_map(|l| l.split_once(' ')).map(|(name, codes)| (name, codes.split(',').filter_map(to_char).collect())).collect()
});

enum Piece<'a> {
    Text(&'a str),
    /// Name in lower case, attributes, "/" at the start, "/" at the end
    Tag { name: String, attributes: Vec<(String, String)>, closing: bool, empty: bool },
}

fn attributes(mut text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    loop {
        text = text.trim_start_matches(|c: char| c.is_whitespace() || c == '/');
        if text.is_empty() {
            return out;
        }
        let end = text.find(|c: char| c.is_whitespace() || c == '=' || c == '/').unwrap_or(text.len());
        if end == 0 {
            text = &text[1..];
            continue;
        }
        let name = text[..end].to_lowercase();
        text = text[end..].trim_start();
        let mut value = "";
        if let Some(rest) = text.strip_prefix('=') {
            let rest = rest.trim_start();
            let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'');
            if let Some(quote) = quote {
                let inner = &rest[1..];
                let end = inner.find(quote).unwrap_or(inner.len());
                value = &inner[..end];
                text = inner.get(end + 1..).unwrap_or("");
            } else {
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                value = &rest[..end];
                text = &rest[end..];
            }
        }
        out.push((name, decode_entities(value)));
    }
}

fn split(html: &str) -> Vec<Piece<'_>> {
    let mut out = Vec::new();
    let mut rest = html;
    while !rest.is_empty() {
        let Some(start) = rest.find('<') else {
            out.push(Piece::Text(rest));
            break;
        };
        if start > 0 {
            out.push(Piece::Text(&rest[..start]));
            rest = &rest[start..];
        }
        if rest.starts_with("<!--") {
            rest = rest.find("-->").map_or("", |end| &rest[end + 3..]);
            continue;
        }
        let next = rest[1..].chars().next().unwrap_or(' ');
        if !(next.is_ascii_alphabetic() || next == '/' || next == '!' || next == '?') {
            out.push(Piece::Text(&rest[..1]));
            rest = &rest[1..];
            continue;
        }
        // The end of the tag, but not a ">" inside of quotes
        let mut quote = None;
        let end = rest.char_indices().skip(1).find(|(_, c)| {
            match quote {
                Some(q) if *c == q => quote = None,
                None if *c == '"' || *c == '\'' => quote = Some(*c),
                _ => {}
            }
            quote.is_none() && *c == '>'
        });
        let Some((end, _)) = end else { break };
        let inner = &rest[1..end];
        rest = &rest[end + 1..];
        if inner.starts_with(['!', '?']) {
            continue;
        }
        let closing = inner.starts_with('/');
        let inner = inner.trim_start_matches('/');
        let name_end = inner.find(|c: char| c.is_whitespace() || c == '/').unwrap_or(inner.len());
        out.push(Piece::Tag { name: inner[..name_end].to_lowercase(), attributes: attributes(&inner[name_end..]), closing, empty: inner.ends_with('/') });
    }
    out
}

/// Text that can not be read as a tag. "&amp;" and the like stay as they are.
fn escape(text: &str, quotes: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, c) in text.char_indices() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if quotes => out.push_str("&quot;"),
            '&' => {
                let rest = &text[i + 1..];
                let is_entity = rest.find(';').is_some_and(|end| end > 0 && end < 20 && rest[..end].trim_start_matches('#').chars().all(|c| c.is_ascii_alphanumeric()));
                out.push_str(if is_entity { "&" } else { "&amp;" });
            }
            c => out.push(c),
        }
    }
    out
}

fn is_safe_link(link: &str) -> bool {
    let link: String = link.chars().filter(|c| !c.is_whitespace() && !c.is_control()).collect::<String>().to_lowercase();
    if link.starts_with("//") {
        return false;
    }
    match link.find(':') {
        Some(i) if link[..i].chars().all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c)) => matches!(&link[..i], "http" | "https" | "mailto"),
        _ => true,
    }
}

fn clean(html: &str, allowed: &[&str]) -> String {
    let mut out = String::with_capacity(html.len());
    let mut open: Vec<String> = Vec::new();
    let mut dropping: Option<String> = None;
    for piece in split(html) {
        match piece {
            Piece::Text(text) if dropping.is_none() => out.push_str(&escape(text, false)),
            Piece::Text(_) => {}
            Piece::Tag { name, closing, .. } if dropping.is_some() => {
                if closing && dropping.as_deref() == Some(&name) {
                    dropping = None;
                }
            }
            Piece::Tag { name, closing: false, empty, .. } if DROP_CONTENT.contains(&name.as_str()) => {
                if !empty {
                    dropping = Some(name);
                }
            }
            Piece::Tag { name, .. } if !allowed.contains(&name.as_str()) => {}
            Piece::Tag { name, closing: true, .. } => {
                if let Some(at) = open.iter().rposition(|n| *n == name) {
                    for name in open.drain(at..).rev() {
                        out.push_str(&format!("</{name}>"));
                    }
                }
            }
            Piece::Tag { name, attributes, empty, .. } => {
                out.push('<');
                out.push_str(&name);
                if name == "a" {
                    for (key, value) in &attributes {
                        if matches!(key.as_str(), "name" | "target") || (key == "href" && is_safe_link(value)) {
                            out.push_str(&format!(" {key}=\"{}\"", escape(value, true)));
                        }
                    }
                }
                if name == "br" {
                    out.push_str(" />");
                } else {
                    out.push('>');
                    if empty {
                        out.push_str(&format!("</{name}>"));
                    } else {
                        open.push(name);
                    }
                }
            }
        }
    }
    for name in open.iter().rev() {
        out.push_str(&format!("</{name}>"));
    }
    out
}

pub fn sanitize(html: &str) -> String {
    clean(html, ALLOWED)
}

pub fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = rest.char_indices().skip(1).take(40).find(|(_, c)| *c == ';').map(|(i, _)| i + 1);
        let decoded = end.and_then(|end| {
            let name = &rest[..end];
            let number = name.strip_prefix("&#").map(|n| n.trim_end_matches(';')).and_then(|n| match n.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok(),
                None => n.parse().ok(),
            });
            let value = number.and_then(char::from_u32).map(String::from).or_else(|| ENTITIES.get(name).cloned())?;
            Some((value, end))
        });
        match decoded {
            Some((value, end)) => {
                out.push_str(&value);
                rest = &rest[end..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Plain text. Tags that only appear after decoding are removed too.
pub fn strip_tags(html: &str) -> String {
    let mut text = clean(html, &[]);
    for _ in 0..5 {
        let decoded = decode_entities(&text);
        if decoded == text {
            return text;
        }
        if !decoded.contains('<') {
            text = decoded;
            continue;
        }
        let stripped = clean(&decoded, &[]);
        if stripped == text {
            return decoded;
        }
        text = stripped;
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harmless_tags_stay() {
        assert_eq!(sanitize("<p>A <b>bold</b><br>line</p>"), "<p>A <b>bold</b><br />line</p>");
        assert_eq!(sanitize("<div onclick=x()>Text</div>"), "Text");
        assert_eq!(sanitize("<a href=\"https://a.b/?x=1&y=2\" onclick='x'>link</a>"), "<a href=\"https://a.b/?x=1&amp;y=2\">link</a>");
        assert_eq!(sanitize("<p>open"), "<p>open</p>");
    }

    #[test]
    fn harmful_tags_go() {
        assert_eq!(sanitize("a<script>alert(1)</script>b"), "ab");
        assert_eq!(sanitize("<a href=\"java\nscript:alert(1)\">x</a>"), "<a>x</a>");
        assert_eq!(sanitize("<a href=\"//evil\">x</a>"), "<a>x</a>");
        assert_eq!(sanitize("1 < 2 & 3 &amp; 4"), "1 &lt; 2 &amp; 3 &amp; 4");
        assert_eq!(strip_tags("&lt;img src=x onerror=alert(1)&gt;Hi"), "Hi");
        assert_eq!(strip_tags("<p>Tom &amp; Jerry&nbsp;&#8211; 2</p>"), "Tom & Jerry\u{a0}\u{2013} 2");
    }
}
