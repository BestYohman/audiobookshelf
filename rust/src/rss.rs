//! Reads the RSS feeds of podcasts, and finds an episode in them by its title.
use crate::cfg::cfg;
use crate::json::J;
use crate::util::timestamp_to_seconds;
use crate::xml::{self, Node};
use crate::{audio, debug, error, html, net};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::time::Duration;

fn categories(node: &Node) -> Vec<String> {
    let mut out = vec![];
    for category in node.all("itunes:category") {
        let Some(text) = category.attribute("text").filter(|t| !t.is_empty()) else { continue };
        let inner = categories(category);
        if inner.is_empty() {
            out.push(text.to_string());
        }
        out.extend(inner.iter().map(|i| format!("{text}:{i}")));
    }
    out
}

/// Text of the first child with this name, also if it is empty
fn text(node: &Node, name: &str) -> Option<String> {
    node.first(name).map(|n| n.text.trim().to_string())
}

fn metadata(channel: &Node) -> Value {
    let image = channel.all("itunes:image").find_map(|i| i.attribute("href")).map(str::to_string).or_else(|| channel.first("image").and_then(|i| i.text_of("url")));
    let description = text(channel, "description").filter(|d| !d.is_empty());
    json!({
        "image": image, "categories": categories(channel), "feedUrl": null, "description": description.as_deref().map(html::sanitize), "descriptionPlain": description.as_deref().map(html::strip_tags),
        "type": text(channel, "itunes:type"), "title": text(channel, "title"), "language": text(channel, "language"), "explicit": text(channel, "itunes:explicit"), "author": text(channel, "itunes:author"),
        "pubDate": text(channel, "pubDate"), "link": text(channel, "link")
    })
}

fn episode(item: &Node) -> Option<Value> {
    let has_url = |n: &&Node| n.attribute("url").is_some_and(|u| !u.trim().is_empty());
    let file = item.all("enclosure").find(has_url).or_else(|| item.all("media:content").filter(has_url).find(|n| n.attribute("type").is_some_and(|t| t.starts_with("audio"))))?;
    let mut enclosure: Value = file.attributes.iter().map(|(k, v)| (k.clone(), Value::from(v.as_str()))).collect::<serde_json::Map<_, _>>().into();
    enclosure["url"] = file.attribute("url")?.trim().into();
    let get = |name: &str| text(item, name).unwrap_or_default();
    let description = get("description");
    let long = Some(get("content:encoded")).filter(|t| !t.is_empty()).unwrap_or_else(|| description.clone());
    let pub_date = get("pubDate");
    let duration = get("itunes:duration");
    let seconds = timestamp_to_seconds(&duration);
    let chapters_link = item.all("podcast:chapters").find(has_url);
    Some(json!({
        "title": get("title"), "subtitle": html::sanitize(&get("itunes:subtitle")), "description": html::sanitize(&long), "descriptionPlain": html::strip_tags(&description), "pubDate": pub_date,
        "episodeType": get("itunes:episodeType"), "season": get("itunes:season"), "episode": get("itunes:episode"), "author": get("itunes:author"), "duration": duration,
        "durationSeconds": seconds.filter(|s| *s > 0.0).map(crate::json::num), "explicit": get("itunes:explicit"), "publishedAt": audio::parse_js_date(&pub_date), "enclosure": enclosure,
        "guid": Some(get("guid")).filter(|g| !g.is_empty()), "chaptersUrl": chapters_link.and_then(|c| c.attribute("url")),
        "chaptersType": chapters_link.map(|c| c.attribute("type").unwrap_or("application/json")), "chapters": chapters(item, seconds.unwrap_or(0.0))
    }))
}

fn chapters(item: &Node, duration: f64) -> Vec<Value> {
    let Some(list) = item.first("psc:chapters").filter(|_| duration > 0.0) else { return vec![] };
    let starts: Option<Vec<(f64, &str)>> = list.all("psc:chapter").map(|c| Some((timestamp_to_seconds(c.attribute("start")?)?, c.attribute("title").filter(|t| !t.is_empty())?))).collect();
    let starts = starts.unwrap_or_default();
    (0..starts.len()).map(|i| json!({ "id": i, "title": starts[i].1, "start": starts[i].0, "end": starts.get(i + 1).map_or(duration, |n| n.0) })).collect()
}

/// "metadata" and "episodes", or "numEpisodes" if only the podcast itself is wanted
pub fn parse(text: &str, without_episodes: bool) -> Option<Value> {
    let root = xml::parse(text).filter(|r| r.name == "rss");
    let Some(channel) = root.as_ref().and_then(|r| r.first("channel")) else {
        error!("[podcastUtils] Invalid XML or RSS feed");
        return None;
    };
    let count = channel.all("item").count();
    if count == 0 {
        error!("[podcastUtil] Invalid podcast no episodes");
        return None;
    }
    Some(if without_episodes {
        json!({ "metadata": metadata(channel), "numEpisodes": count })
    } else {
        json!({ "metadata": metadata(channel), "episodes": channel.all("item").filter_map(episode).collect::<Vec<_>>() })
    })
}

async fn load(url: &str) -> Result<String> {
    let mut agent = format!("{}; like iTMS)", net::USER_AGENT.trim_end_matches(')'));
    if url.starts_with("https://www.cbc.ca") {
        agent.push_str(" - CBC");
    }
    let response = net::get_guarded(url)?
        .header("accept", "application/rss+xml, application/xhtml+xml, application/xml, */*;q=0.8")
        .header("user-agent", agent)
        .timeout(Duration::from_millis(cfg().podcast_download_timeout))
        .send()
        .await
        .map_err(net::short)?;
    if !response.status().is_success() {
        bail!("Request failed with status code {}", response.status().as_u16());
    }
    let kind = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
    let bytes = response.bytes().await.map_err(net::short)?;
    Ok(if kind.contains("iso-8859-1") { bytes.iter().map(|b| *b as char).collect() } else { String::from_utf8_lossy(&bytes).into_owned() })
}

pub async fn get(url: &str, without_episodes: bool) -> Option<Value> {
    debug!("[podcastUtils] getPodcastFeed for \"{url}\"");
    let text = load(url).await.inspect_err(|err| error!("[podcastUtils] getPodcastFeed Error for \"{url}\": {err:#}")).ok()?;
    let mut feed = tokio::task::block_in_place(|| parse(&text, without_episodes))?;
    // A private feed can name its public address
    feed["metadata"]["feedUrl"] = url.into();
    Some(feed)
}

// Titles that are nearly the same

/// How well `pattern` fits somewhere into `text`: 0 is exact, 1 is nothing in common. A place further back counts a little less.
fn distance(pattern: &[char], text: &[char]) -> f64 {
    if pattern.is_empty() {
        return 1.0;
    }
    // From the end to the start, so that every column says where the match begins
    let mut column: Vec<usize> = (0..=pattern.len()).collect();
    let mut best = 1.0f64;
    for start in (0..text.len()).rev() {
        let mut diagonal = column[0];
        for (i, wanted) in pattern.iter().rev().enumerate() {
            let substitution = diagonal + (*wanted != text[start]) as usize;
            diagonal = column[i + 1];
            column[i + 1] = substitution.min(column[i] + 1).min(column[i + 1] + 1);
        }
        best = best.min(column[pattern.len()] as f64 / pattern.len() as f64 + start as f64 / 100.0);
    }
    best
}

/// Episodes with a similar title, the best first. `limit`: 0 for an exact title only, 1 for everything.
pub fn similar<'a>(episodes: &'a [Value], title: &str, limit: f64) -> Vec<&'a Value> {
    let clean = |t: &str| -> Vec<char> { crate::db::unaccent(t).to_lowercase().chars().collect() };
    let pattern = clean(title.trim());
    let mut out: Vec<(f64, &Value)> = vec![];
    for episode in episodes {
        let mut total = 1.0f64;
        let mut fits = false;
        for (key, weight) in [("title", 0.7), ("subtitle", 0.3)] {
            let text = episode.s(key);
            let score = distance(&pattern, &clean(text));
            if text.is_empty() || score > limit {
                continue;
            }
            fits = true;
            // A match in a long text says less
            let norm = 1.0 / (text.split_whitespace().count().max(1) as f64).sqrt();
            total *= score.max(f64::EPSILON).powf(weight * norm);
        }
        if fits {
            out.push((total, episode));
        }
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    out.into_iter().map(|(_, e)| e).collect()
}

pub fn episodes(feed: &Value) -> Result<&[Value]> {
    feed.g("episodes").as_array().map(Vec::as_slice).context("The feed has no episodes")
}

#[cfg(test)]
mod tests {
    use super::*;

    const FEED: &str = r#"<?xml version="1.0"?><rss version="2.0" xmlns:itunes="x"><channel><title>My &amp; Show</title><description><![CDATA[<p>Hi</p>]]></description><itunes:image href="https://a/i.jpg"/>
        <itunes:category text="Arts"><itunes:category text="Books"/></itunes:category><itunes:category text="News"/>
        <item><title>One</title><enclosure url=" https://a/1.mp3 " length="5" type="audio/mpeg"/><pubDate>Fri, 01 Jan 2027 10:00:00 +0100</pubDate><itunes:duration>1:00</itunes:duration><guid isPermaLink="false">g1</guid>
        <psc:chapters><psc:chapter start="0" title="A"/><psc:chapter start="0:30" title="B"/></psc:chapters></item>
        <item><title>No file</title></item></channel></rss>"#;

    #[test]
    fn feed() {
        let feed = parse(FEED, false).unwrap();
        let m = &feed["metadata"];
        assert_eq!((m.s("title"), m.s("description"), m.s("descriptionPlain"), m.s("image")), ("My & Show", "<p>Hi</p>", "Hi", "https://a/i.jpg"));
        assert_eq!(m["categories"], json!(["Arts:Books", "News"]));
        let list = episodes(&feed).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!((list[0]["enclosure"].s("url"), list[0].s("guid"), list[0].i("publishedAt"), list[0].i("durationSeconds")), ("https://a/1.mp3", "g1", 1798794000000, 60));
        assert_eq!(list[0]["chapters"][1], json!({ "id": 1, "title": "B", "start": 30.0, "end": 60.0 }));
        assert_eq!(parse(FEED, true).unwrap()["numEpisodes"], json!(2));
        assert!(parse("<html/>", false).is_none());
    }

    #[test]
    fn titles() {
        let list: Vec<Value> = ["Episode 12: The Long Way Home", "Episode 13: Café Society", "Something else"].iter().map(|t| json!({ "title": t, "subtitle": "" })).collect();
        let find = |text: &str, limit: f64| similar(&list, text, limit).iter().map(|e| e.s("title").to_string()).collect::<Vec<_>>();
        assert_eq!(find("The long way home", 0.4)[0], "Episode 12: The Long Way Home");
        assert_eq!(find("Episode 13: Cafe Society", 0.1), ["Episode 13: Café Society"]);
        assert!(find("Completely different words", 0.1).is_empty());
    }
}
