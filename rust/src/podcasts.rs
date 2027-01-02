//! Podcasts: episodes from feeds, downloads, and checks for new episodes.
use crate::cfg::cfg;
use crate::db::{db, now};
use crate::http::{attachment, code, content, json, ok, text, Fail, Req, Res};
use crate::json::{is_string_list, obj, same, to_f64, Obj, J};
use crate::tasks::{self, Task};
use crate::util::{self, basename, extname, format_of, join, sanitize_filename, AUDIO_TYPES};
use crate::{audio, collections, covers, cron, debug, error, ffmpeg, files, find, html, info, libraries, library, net, notifications, p, parse, rss, scan, settings, socket, warn, watch};
use anyhow::{Context, Result};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::LazyLock;
use std::time::Duration;

/// Removes an episode with its progress and its places in playlists. The file stays.
pub fn remove_episode_row(episode_id: &str) -> Result<()> {
    collections::forget_media(&[episode_id.to_string()])?;
    let Some(episode) = db().get("podcastEpisodes", episode_id)? else { return Ok(()) };
    db().exec("DELETE FROM mediaProgresses WHERE mediaItemId = ?", p![episode_id])?;
    db().delete("podcastEpisodes", episode_id)?;
    count_episodes(episode.s("podcastId"))
}

fn count_episodes(podcast_id: &str) -> Result<()> {
    db().exec("UPDATE podcasts SET numEpisodes = (SELECT COUNT(*) FROM podcastEpisodes WHERE podcastId = ?1) WHERE id = ?1", p![podcast_id])?;
    Ok(())
}

/// A list of subscriptions for other apps
pub fn opml(podcasts: &[Obj]) -> String {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<opml version=\"1.0\">\n    <head>\n        <title>Audiobookshelf Podcast Subscriptions</title>\n    </head>\n    <body>\n");
    for podcast in podcasts.iter().filter(|p| p.b("feedURL")) {
        let title = podcast.s("title");
        let mut attributes = vec![("type", "rss"), ("text", title), ("title", title), ("xmlUrl", podcast.s("feedURL"))];
        for (name, key) in [("description", "description"), ("htmlUrl", "itunesPageURL"), ("language", "language")] {
            attributes.extend(podcast.opt(key).map(|v| (name, v)));
        }
        let list: Vec<String> = attributes.iter().map(|(k, v)| format!("{k}=\"{}\"", crate::xml::escape(v))).collect();
        out.push_str(&format!("        <outline {}/>\n", list.join(" ")));
    }
    out.push_str("    </body>\n</opml>");
    out
}

// Downloads, one after the other

#[derive(Clone)]
struct Download {
    id: String,
    item_id: String,
    library_id: String,
    podcast: Value,
    folder: String,
    episode: Value,
    url: String,
    automatic: bool,
    with_id: bool,
    created_at: i64,
    started_at: Option<i64>,
    finished_at: Option<i64>,
    failed: bool,
}

#[derive(Default)]
struct Queue {
    current: Option<Download>,
    waiting: VecDeque<Download>,
}

static QUEUE: LazyLock<Mutex<Queue>> = LazyLock::new(Default::default);

impl Download {
    fn new(item: &Obj, episode: &Value, automatic: bool) -> Option<Download> {
        let media = &item["media"];
        let mut podcast = Obj::new();
        for key in ["title", "author", "genres", "language", "itunesId", "podcastType", "explicit"] {
            podcast.insert(key.into(), media.g(key).clone());
        }
        Some(Download {
            id: uuid::Uuid::new_v4().to_string(), item_id: item.str("id"), library_id: item.str("libraryId"), podcast: podcast.into(), folder: item.str("path"),
            url: episode.g("enclosure").opt("url")?.to_string(), episode: episode.clone(), automatic, with_id: false, created_at: now(), started_at: None, finished_at: None, failed: false,
        })
    }

    fn json(&self) -> Value {
        let e = &self.episode;
        json!({
            "id": self.id, "episodeDisplayTitle": e.g("title"), "url": self.url, "libraryItemId": self.item_id, "libraryId": self.library_id, "isFinished": self.finished_at.is_some(), "failed": self.failed,
            "appendRandomId": self.with_id, "startedAt": self.started_at, "createdAt": self.created_at, "finishedAt": self.finished_at, "podcastTitle": self.podcast.g("title"),
            "podcastExplicit": self.podcast.b("explicit"), "season": e.g("season"), "episode": e.g("episode"), "episodeType": if e.g("episodeType").is_null() { json!("full") } else { e["episodeType"].clone() },
            "publishedAt": e.g("publishedAt"), "guid": e.g("guid")
        })
    }

    fn emit(&self, event: &str) {
        let item = library::light_items_by_id(std::slice::from_ref(&self.item_id)).ok().and_then(|i| i.into_iter().next());
        if let Some(item) = item {
            socket::emit_if(event, self.json(), |user| user.can_see_item(&item));
        }
    }

    fn target(&self) -> String {
        let kind = format_of(self.url.split(['?', '#']).next().unwrap_or(""));
        let kind = if AUDIO_TYPES.contains(&kind.as_str()) { kind.as_str() } else { "mp3" };
        let id = if self.with_id { format!(" ({})", self.id) } else { String::new() };
        join(&self.folder, &sanitize_filename(&format!("{}{id}.{kind}", self.episode.s("title").trim())))
    }

    /// Tags for the file, from the feed
    fn tags(&self) -> Vec<String> {
        let (p, e) = (&self.podcast, &self.episode);
        let year = e.g("publishedAt").as_i64().and_then(chrono::DateTime::from_timestamp_millis).map(|d| d.format("%Y").to_string()).unwrap_or_default();
        let genres = p.strings("genres").join(";");
        let mut out = vec![];
        for (tag, value) in [
            ("album", p.s("title")), ("album-sort", p.s("title")), ("artist", p.s("author")), ("artist-sort", p.s("author")), ("comment", e.s("description")), ("subtitle", e.s("subtitle")), ("disc", e.s("season")),
            ("genre", &genres), ("language", p.s("language")), ("MVNM", p.s("title")), ("MVIN", e.s("episode")), ("track", e.s("episode")), ("series-part", e.s("episode")), ("title", e.s("title")),
            ("title-sort", e.s("title")), ("year", &year), ("date", e.s("pubDate")), ("releasedate", e.s("pubDate")), ("itunes-id", p.s("itunesId")), ("podcast-type", p.s("podcastType")), ("episode-type", e.s("episodeType")),
        ] {
            if !value.is_empty() {
                out.extend(["-metadata".to_string(), format!("{tag}={}", value.chars().take(10000).collect::<String>())]);
            }
        }
        out
    }
}

/// The running download of an item and those that wait
pub fn downloads_of(item_id: &str) -> (Vec<Value>, Option<Value>) {
    let queue = QUEUE.lock();
    (queue.waiting.iter().filter(|d| d.item_id == item_id).map(Download::json).collect(), queue.current.as_ref().filter(|d| d.item_id == item_id).map(Download::json))
}

pub fn queue_details(library_id: &str) -> Value {
    let queue = QUEUE.lock();
    let mut out = json!({ "queue": queue.waiting.iter().filter(|d| d.library_id == library_id).map(Download::json).collect::<Vec<_>>() });
    if let Some(current) = queue.current.as_ref().filter(|d| d.library_id == library_id) {
        out["currentDownload"] = current.json();
    }
    out
}

fn add_downloads(item: &Obj, episodes: &[Value], automatic: bool) {
    for episode in episodes {
        let Some(download) = Download::new(item, episode, automatic) else { continue };
        let mut queue = QUEUE.lock();
        let same_one = |d: &Download| d.url == download.url && d.item_id == download.item_id;
        if queue.current.as_ref().is_some_and(same_one) || queue.waiting.iter().any(same_one) {
            warn!("[PodcastManager] Episode already in queue: \"{}\"", download.episode.s("title"));
            continue;
        }
        if queue.current.is_some() {
            queue.waiting.push_back(download.clone());
            drop(queue);
            download.emit("episode_download_queued");
            continue;
        }
        queue.current = Some(download);
        drop(queue);
        crate::work::spawn(work());
    }
}

/// Downloads until nothing waits any more
async fn work() {
    loop {
        let next = QUEUE.lock().current.clone();
        let Some(download) = next else { break };
        let (folder, target) = (download.folder.clone(), download.target());
        // On its own, so that the others get their turn whatever happens
        if crate::work::spawn(load(download)).await.is_err() {
            watch::watch_dir_again(&folder);
            watch::set_downloading(&target, false);
        }
        let mut queue = QUEUE.lock();
        queue.current = queue.waiting.pop_front();
    }
}

async fn load(mut download: Download) {
    download.started_at = Some(now());
    if files::exists(&download.target()) {
        download.with_id = true;
    }
    QUEUE.lock().current = Some(download.clone());
    let title = download.episode.str("title");
    let description = tasks::text(format!("Downloading episode \"{title}\"."), "MessageTaskDownloadingEpisodeDescription", &[&title]);
    let data = json!({ "libraryId": download.library_id, "libraryItemId": download.item_id });
    let task = Task::start("download-podcast-episode", tasks::text("Downloading episode", "MessageDownloadingEpisode", &[]), description, false, data, Some(&download.item_id));
    download.emit("episode_download_started");
    let target = download.target();
    watch::ignore_dir(&download.folder);
    watch::set_downloading(&target, true);
    let result = fetch(&download, &target).await;
    download.finished_at = Some(now());
    download.failed = result.is_err();
    match result {
        Ok(()) => {
            info!("[PodcastManager] Successfully downloaded podcast episode \"{title}\"");
            task.finish_as_is();
        }
        Err(err) => {
            error!("[PodcastManager] Podcast Episode download of \"{title}\" failed: {err:#}");
            files::remove(&target);
            task.fail(tasks::general_failure());
        }
    }
    download.emit("episode_download_finished");
    watch::watch_dir_again(&download.folder);
    watch::set_downloading(&target, false);
}

/// Loads the file, writes tags into it and adds the episode
async fn fetch(download: &Download, target: &str) -> Result<()> {
    std::fs::create_dir_all(&download.folder).with_context(|| format!("The folder \"{}\" can not be made", download.folder))?;
    let patience = Duration::from_millis(cfg().podcast_download_timeout);
    let part = format!("{target}.part");
    // Some servers want one name and some the other
    let mut result = Err(anyhow::Error::msg("No answer"));
    for agent in ["audiobookshelf (+https://audiobookshelf.org; like iTMS)", net::USER_AGENT] {
        let request = net::get_guarded(&download.url)?.header("accept", "*/*").header("user-agent", agent);
        let response = tokio::time::timeout(patience, request.send()).await.map_err(|_| anyhow::Error::msg("The server does not answer")).and_then(|r| r.map_err(net::short));
        result = match response.and_then(|r| r.error_for_status().map_err(net::short)) {
            Ok(response) => net::save(response, &part, patience, |_| {}).await.map(|_| ()),
            Err(err) => Err(err),
        };
        match &result {
            Ok(()) => break,
            Err(err) => warn!("[PodcastManager] Failed to download \"{}\" with User-Agent \"{agent}\": {err:#}", download.url),
        }
    }
    result?;
    let mut arguments = ffmpeg::args(&["-i", &part, "-c:a", "copy", "-map", "0:a", "-metadata", "podcast=1"]);
    arguments.extend(download.tags());
    arguments.push(target.to_string());
    let tagged = ffmpeg::run(arguments, |_| {}, None).await.is_ok();
    if tagged && add_episode(download, target).await? {
        files::remove(&part);
        return Ok(());
    }
    info!("[PodcastManager] Using the episode without tagging");
    std::fs::rename(&part, target)?;
    if add_episode(download, target).await? { Ok(()) } else { anyhow::bail!("The file has no sound that can be read") }
}

/// Returns false if the file can not be played
async fn add_episode(download: &Download, target: &str) -> Result<bool> {
    let file = files::library_file(target, basename(target))?;
    let Some(mut audio_file) = audio::examine(false, &file, &Obj::new()).await else { return Ok(false) };
    audio_file["index"] = 1.into();
    let _turn = crate::work::STEP.lock().await;
    let item = library::load_item(&download.item_id)?.context("The podcast is gone")?;
    let podcast_id = item.s("mediaId");
    let e = &download.episode;
    let chapters = [audio_file.arr("chapters"), e.arr("chapters")].into_iter().find(|c| !c.is_empty()).unwrap_or(&[]).to_vec();
    let size = to_f64(e.g("enclosure").g("length")).filter(|s| *s > 0.0).map(|s| s as i64);
    let row = json!({
        "season": e.g("season"), "episode": e.g("episode"), "episodeType": e.g("episodeType"), "title": e.g("title"), "subtitle": e.g("subtitle"), "description": e.g("description"), "pubDate": e.g("pubDate"),
        "enclosureURL": e.g("enclosure").g("url"), "enclosureSize": size, "enclosureType": e.g("enclosure").g("type"), "publishedAt": e.g("publishedAt"), "podcastId": podcast_id, "audioFile": audio_file,
        "chapters": chapters, "extraData": match e.opt("guid") { Some(guid) => json!({ "guid": guid }), None => json!({}) }
    });
    let episode = db().insert("podcastEpisodes", obj(row))?;
    let mut list = item.arr("libraryFiles").to_vec();
    list.retain(|f| scan::path_of(f) != target);
    list.push(file);
    if download.automatic {
        if let Some(old) = too_many(&item, episode.s("id"))? {
            info!("[PodcastManager] Deleting oldest episode \"{}\"", old.s("title"));
            if files::remove(scan::path_of(old.g("audioFile"))) {
                remove_episode_row(old.s("id"))?;
                list.retain(|f| f["ino"] != old["audioFile"]["ino"]);
            }
        }
    }
    save_files(&download.item_id, list)?;
    count_episodes(podcast_id)?;
    let item = library::load_item(&download.item_id)?.context("The podcast is gone")?;
    socket::emit_item("item_updated", &item);
    let episode = Value::Object(episode);
    let mut out = library::episode_expanded_json(&episode, item.s("id"));
    out["libraryItem"] = library::expanded_json(&item);
    socket::emit_if("episode_added", out, |user| user.can_see_item(&item));
    if download.automatic {
        notifications::episode_downloaded(&item, &episode);
    }
    Ok(true)
}

fn save_files(item_id: &str, list: Vec<Value>) -> Result<()> {
    let size: i64 = list.iter().map(|f| f.g("metadata").i("size")).sum();
    db().update("libraryItems", item_id, obj(json!({ "libraryFiles": list, "size": size })))?;
    Ok(())
}

/// The oldest episode, if there are more now than should be kept
fn too_many(item: &Obj, new_id: &str) -> Result<Option<Obj>> {
    let keep = item["media"].i("maxEpisodesToKeep");
    let episodes = db().all("SELECT * FROM podcastEpisodes WHERE podcastId = ? AND publishedAt IS NOT NULL ORDER BY publishedAt", p![item.s("mediaId")])?;
    if keep <= 0 || episodes.len() as i64 <= keep {
        return Ok(None);
    }
    Ok(episodes.into_iter().find(|e| e.s("id") != new_id))
}

// New episodes

static FAILED_CHECKS: LazyLock<Mutex<HashMap<String, i64>>> = LazyLock::new(Default::default);

/// Episodes of the feed that came after `after` and are not there yet. None if the feed could not be read.
async fn new_episodes(item: &Obj, after: i64, limit: i64) -> Option<Vec<Value>> {
    let media = &item["media"];
    let Some(url) = media.opt("feedURL") else {
        error!("[PodcastManager] checkPodcastForNewEpisodes no feed url for {}", media.s("title"));
        return None;
    };
    let feed = rss::get(url, false).await?;
    let known = |episode: &Value| {
        let (guid, url) = (episode.opt("guid"), episode["enclosure"].s("url"));
        media.arr("podcastEpisodes").iter().any(|e| (guid.is_some() && e.g("extraData").opt("guid") == guid) || e.opt("enclosureURL") == Some(url))
    };
    let mut out: Vec<Value> = feed.arr("episodes").iter().filter(|e| e.i("publishedAt") > after && !known(e)).cloned().collect();
    if limit > 0 {
        out.truncate(limit as usize);
    }
    Some(out)
}

fn checked(item: &Obj, more: Value) -> Result<()> {
    let mut set = obj(more);
    set.insert("lastEpisodeCheck".into(), now().into());
    db().update("podcasts", item.s("mediaId"), set)?;
    db().update("libraryItems", item.s("id"), Obj::new())?;
    socket::emit_item_id("item_updated", item.s("id"));
    Ok(())
}

async fn check(item: &Obj) -> Result<()> {
    let (id, media) = (item.s("id"), &item["media"]);
    let (title, url) = (media.s("title"), media.s("feedURL"));
    let latest = media.arr("podcastEpisodes").iter().map(|e| e.i("publishedAt")).max().unwrap_or(0);
    let after = if latest > 0 { latest } else { media.i("lastEpisodeCheck") };
    let Some(episodes) = new_episodes(item, after, media.i("maxNewEpisodesToDownload")).await else {
        let count = {
            let mut failed = FAILED_CHECKS.lock();
            let count = failed.entry(id.to_string()).or_insert(0);
            *count += 1;
            *count
        };
        let limit = cfg().max_failed_episode_checks;
        let too_often = limit != 0 && count >= limit;
        if too_often {
            error!("[PodcastManager] runEpisodeCheck {count} failed attempts at checking episodes for \"{title}\" - disabling auto download");
            FAILED_CHECKS.lock().remove(id);
        } else {
            warn!("[PodcastManager] runEpisodeCheck {count} failed attempts at checking episodes for \"{title}\"");
        }
        notifications::feed_failed(url, count, title, too_often);
        checked(item, if too_often { json!({ "autoDownloadEpisodes": false }) } else { Value::Null })?;
        if too_often {
            cron::restart();
        }
        return Ok(());
    };
    FAILED_CHECKS.lock().remove(id);
    if episodes.is_empty() {
        debug!("[PodcastManager] No new episodes for \"{title}\"");
    } else {
        info!("[PodcastManager] Found {} new episodes for podcast \"{title}\" - starting download", episodes.len());
        add_downloads(item, &episodes, true);
    }
    checked(item, Value::Null)
}

/// Checks all podcasts that have this schedule
pub async fn check_all(schedule: &str) {
    static RUNNING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
    if !RUNNING.lock().insert(schedule.to_string()) {
        return warn!("[CronManager] Podcast cron \"{schedule}\" is already executing");
    }
    let ids = db().texts("SELECT li.id FROM podcasts p JOIN libraryItems li ON li.mediaId = p.id WHERE p.autoDownloadEpisodes = 1 AND p.autoDownloadSchedule = ?", p![schedule]).unwrap_or_default();
    for id in ids {
        let result = match library::load_item(&id) {
            Ok(Some(item)) => check(&item).await,
            Ok(None) => Ok(()),
            Err(err) => Err(err),
        };
        if let Err(err) = result {
            error!("[PodcastManager] {err:#}");
        }
    }
    RUNNING.lock().remove(schedule);
}

// New podcasts

/// Adds a podcast with its folder. `media`: "metadata", "tags", "autoDownloadEpisodes", "autoDownloadSchedule". Returns the id of the item.
async fn add_podcast(folder: &Value, path: &str, media: &Value) -> Result<String> {
    let m = media.g("metadata");
    let as_text = |key: &str| match m.g(key) {
        Value::String(s) => Value::from(s.as_str()),
        Value::Number(n) => n.to_string().into(),
        _ => Value::Null,
    };
    let list = |v: &Value| if is_string_list(v) { v.clone() } else { json!([]) };
    let title = as_text("title");
    let sort = util::title_ignore_prefix(title.as_str().unwrap_or(""));
    let stat = files::stat(path)?;
    let root = util::posix_str(folder.s("path"));
    let podcast = json!({
        "title": title, "titleIgnorePrefix": sort, "author": as_text("author"), "releaseDate": as_text("releaseDate"), "feedURL": as_text("feedUrl"), "imageURL": as_text("imageUrl"),
        "description": m.opt("description").map(html::sanitize), "itunesPageURL": as_text("itunesPageUrl"), "itunesId": as_text("itunesId"), "itunesArtistId": as_text("itunesArtistId"),
        "language": as_text("language"), "podcastType": as_text("type"), "explicit": m.b("explicit"), "autoDownloadEpisodes": media.b("autoDownloadEpisodes"),
        "autoDownloadSchedule": media.opt("autoDownloadSchedule").map(str::to_string).unwrap_or_else(|| settings::server().str("podcastEpisodeSchedule")), "lastEpisodeCheck": now(), "maxEpisodesToKeep": 0,
        "maxNewEpisodesToDownload": 3, "tags": list(media.g("tags")), "genres": list(m.g("genres")), "numEpisodes": 0
    });
    let id = db().transaction(|| {
        let podcast = db().insert("podcasts", obj(podcast))?;
        let item = json!({
            "ino": stat.ino, "path": path, "relPath": path.strip_prefix(root.trim_end_matches('/')).unwrap_or(path).trim_start_matches('/'), "mediaId": podcast["id"], "mediaType": "podcast", "isFile": false,
            "isMissing": false, "isInvalid": false, "mtime": stat.mtime, "ctime": stat.ctime, "birthtime": stat.birthtime, "size": 0, "libraryFiles": [], "extraData": {}, "libraryId": folder.g("libraryId"),
            "libraryFolderId": folder.g("id"), "title": podcast["title"], "titleIgnorePrefix": podcast["titleIgnorePrefix"]
        });
        Ok((db().insert("libraryItems", obj(item))?.str("id"), podcast.str("id")))
    })?;
    if let Some(url) = m.opt("imageUrl").filter(|u| u.starts_with("http")) {
        match covers::download(url, &id.0, Some(path), true).await {
            Ok(cover) => {
                save_files(&id.0, vec![files::library_file(&cover, basename(&cover))?])?;
                db().update("podcasts", &id.1, obj(json!({ "coverPath": cover })))?;
            }
            Err(err) => error!("[PodcastManager] Download cover error from \"{url}\": {err}"),
        }
    }
    socket::emit_item_id("item_added", &id.0);
    if media.b("autoDownloadEpisodes") {
        cron::restart();
    }
    Ok(id.0)
}

fn is_taken(path: &str) -> Result<bool> {
    Ok(db().count("SELECT COUNT(*) FROM libraryItems WHERE path = ?", p![path])? > 0)
}

pub async fn create(req: Req) -> Res {
    req.need_admin()?;
    let body = &req.body;
    let media = body.g("media");
    if !media.g("metadata").is_object() {
        return text(400, "Invalid request body. \"media\" and \"media.metadata\" are required");
    }
    if media.opt("autoDownloadSchedule").is_some_and(|s| !cron::is_valid(s)) {
        return text(400, "Invalid auto download schedule cron expression");
    }
    let Some(library) = libraries::get(body.s("libraryId"))? else { return text(404, "Library not found") };
    let Some(folder) = library.arr("folders").iter().find(|f| f.s("id") == body.s("folderId")) else { return text(404, "Folder not found") };
    if body.s("path").trim().is_empty() {
        return text(400, "Invalid request body. \"path\" must be a non-empty string");
    }
    let path = util::posix_str(body.s("path"));
    if path.split('/').any(|p| p == "..") || !util::is_same_or_sub_path(&util::posix_str(folder.s("path")), &path) {
        return text(400, "Podcast path must be inside the selected library folder");
    }
    if is_taken(&path)? {
        return text(400, "Podcast already exists");
    }
    if let Err(err) = std::fs::create_dir_all(&path) {
        error!("[PodcastController] Failed to ensure podcast dir \"{path}\": {err}");
        return text(400, "Invalid podcast path");
    }
    let id = add_podcast(folder, &path, media).await?;
    json(library::expanded_json(&library::load_item(&id)?.context("the item was added")?))
}

fn is_url(value: &Value) -> bool {
    value.as_str().is_some_and(|u| url::Url::parse(u).is_ok())
}

pub async fn feed(req: Req) -> Res {
    req.need_admin()?;
    if !is_url(req.body.g("rssFeed")) {
        return text(400, "Invalid request body. \"rssFeed\" must be a valid URL");
    }
    match rss::get(req.body.s("rssFeed"), false).await {
        Some(feed) => json(json!({ "podcast": feed })),
        None => text(404, "Podcast RSS feed request failed or invalid response data"),
    }
}

pub async fn parse_opml(req: Req) -> Res {
    req.need_admin()?;
    match req.body.opt("opmlText") {
        Some(text) => json(json!({ "feeds": parse::opml(text) })),
        None => code(400),
    }
}

pub async fn create_from_opml(req: Req) -> Res {
    req.need_admin()?;
    let feeds = req.body.arr("feeds");
    if feeds.is_empty() || !feeds.iter().all(is_url) {
        return text(400, "Invalid request body. \"feeds\" must be an array of RSS feed URLs");
    }
    let (Some(library_id), Some(folder_id)) = (req.body.opt("libraryId"), req.body.opt("folderId")) else { return text(400, "Invalid request body. \"libraryId\" and \"folderId\" are required") };
    let Some(folder) = db().get("libraryFolders", folder_id)?.filter(|f| f.s("libraryId") == library_id) else { return text(404, "Folder not found") };
    crate::work::spawn(import(req.body.strings("feeds"), folder.into(), req.body.b("autoDownloadEpisodes")));
    ok()
}

async fn import(feeds: Vec<String>, folder: Value, automatic: bool) {
    let total = feeds.len().to_string();
    let description = tasks::text(format!("Creating podcasts from {total} RSS feeds"), "MessageTaskOpmlImportDescription", &[&total]);
    let task = Task::start("opml-import", tasks::text("OPML import", "MessageTaskOpmlImport", &[]), description, true, json!({}), None);
    let failed = |description: Value, error: Value| tasks::failed("opml-import-feed", tasks::text("OPML import feed", "MessageTaskOpmlImportFeed", &[]), description, error);
    let mut count = 0;
    for url in &feeds {
        let Some(feed) = rss::get(url, false).await else {
            failed(tasks::text(format!("Importing RSS feed \"{url}\""), "MessageTaskOpmlImportFeedDescription", &[url]), tasks::text("Failed to get podcast feed", "MessageTaskOpmlImportFeedFailed", &[]));
            continue;
        };
        let m = &feed["metadata"];
        let title = m.s("title");
        let description = tasks::text(format!("Creating podcast \"{title}\""), "MessageTaskOpmlImportFeedPodcastDescription", &[title]);
        let path = join(&util::posix_str(folder.s("path")), &sanitize_filename(title));
        if is_taken(&path).unwrap_or(true) {
            failed(description, tasks::text("Podcast already exists at path", "MessageTaskOpmlImportFeedPodcastExists", &[]));
            continue;
        }
        let media = json!({
            "autoDownloadEpisodes": automatic,
            "metadata": {
                "title": title, "author": m.g("author"), "description": m.g("description"), "releaseDate": "", "genres": m.g("categories"), "feedUrl": m.g("feedUrl"), "imageUrl": m.g("image"), "itunesPageUrl": "",
                "itunesId": "", "itunesArtistId": "", "language": ""
            }
        });
        let added = match std::fs::create_dir_all(&path) {
            Ok(()) => add_podcast(&folder, &path, &media).await,
            Err(err) => Err(err.into()),
        };
        match added {
            Ok(_) => count += 1,
            Err(err) => {
                error!("[PodcastManager] createPodcastsFromFeedUrls: Failed to create podcast library item for \"{title}\": {err:#}");
                failed(description, tasks::text("Failed to create podcast library item", "MessageTaskOpmlImportFeedPodcastFailed", &[]));
            }
        }
    }
    info!("[PodcastManager] createPodcastsFromFeedUrls: Finished OPML import. Created {count} podcasts out of {total} RSS feed URLs");
    let count = count.to_string();
    task.finish(Some(tasks::text(format!("Added {count} podcasts"), "MessageTaskOpmlImportFinished", &[&count])));
}

// One podcast

fn podcast_of(req: &Req) -> Result<Obj, Fail> {
    let item = library::load_item(req.p("id"))?.ok_or(Fail::Code(404))?;
    if !library::is_podcast(&item) {
        return Err(Fail::Code(500));
    }
    let user = req.user();
    let may = match req.method.as_str() {
        "DELETE" => user.can_delete(),
        "PATCH" | "POST" => user.can_update(),
        _ => true,
    };
    if user.can_see_item(&item) && may { Ok(item) } else { Err(Fail::Code(403)) }
}

fn episode_of<'a>(item: &'a Obj, id: &str) -> Option<&'a Value> {
    item["media"].arr("podcastEpisodes").iter().find(|e| e.s("id") == id)
}

pub async fn check_new(req: Req) -> Res {
    let item = podcast_of(&req)?;
    req.need_admin()?;
    if !item["media"].b("feedURL") {
        return text(400, "Podcast has no rss feed url");
    }
    let found = new_episodes(&item, item["media"].i("lastEpisodeCheck"), req.number("limit").unwrap_or(3)).await.unwrap_or_default();
    add_downloads(&item, &found, false);
    checked(&item, Value::Null)?;
    json(json!({ "episodes": found }))
}

pub async fn clear_queue(req: Req) -> Res {
    let item = podcast_of(&req)?;
    req.need_admin()?;
    let id = item.s("id");
    QUEUE.lock().waiting.retain(|d| d.item_id != id);
    socket::emit_if("episode_download_queue_cleared", id.into(), |user| user.can_see_item(&item));
    ok()
}

pub async fn downloads(req: Req) -> Res {
    json(json!({ "downloads": downloads_of(podcast_of(&req)?.s("id")).0 }))
}

pub async fn find_episode(req: Req) -> Res {
    let item = podcast_of(&req)?;
    let Some(url) = item["media"].opt("feedURL") else { return text(400, "Podcast does not have an RSS feed URL") };
    if req.q("title").is_empty() {
        return code(500);
    }
    let feed = rss::get(url, false).await.unwrap_or_default();
    json(json!({ "episodes": rss::similar(feed.arr("episodes"), req.q("title"), 0.4).into_iter().map(|e| json!({ "episode": e })).collect::<Vec<_>>() }))
}

pub async fn download_episodes(req: Req) -> Res {
    let item = podcast_of(&req)?;
    req.need_admin()?;
    let Some(episodes) = req.body.as_array().filter(|e| !e.is_empty()) else { return code(400) };
    add_downloads(&item, episodes, false);
    ok()
}

pub async fn match_episodes(req: Req) -> Res {
    let item = podcast_of(&req)?;
    req.need_admin()?;
    let count = find::match_episodes(&item, item["media"].s("feedURL"), req.flag("override")).await?;
    if count > 0 {
        socket::emit_item_id("item_updated", item.s("id"));
    }
    json(json!({ "numEpisodesUpdated": count }))
}

pub async fn episode(req: Req) -> Res {
    let item = podcast_of(&req)?;
    match episode_of(&item, req.p("episodeId")) {
        Some(episode) => json(library::episode_json(episode, item.s("id"))),
        None => code(404),
    }
}

/// What may be changed in an episode
fn edit(body: &Value) -> Obj {
    let mut out = Obj::new();
    for (key, value) in body.as_object().into_iter().flatten() {
        match key.as_str() {
            "title" | "pubDate" | "episode" | "season" | "episodeType" if value.is_string() => drop(out.insert(key.clone(), value.clone())),
            "subtitle" | "description" if value.is_string() => drop(out.insert(key.clone(), html::sanitize(value.as_str().unwrap_or("")).into())),
            "enclosure" if value.is_null() => ["enclosureURL", "enclosureSize", "enclosureType"].iter().for_each(|k| drop(out.insert(k.to_string(), Value::Null))),
            "enclosure" if value.opt("url").is_some() => {
                out.insert("enclosureURL".into(), value["url"].clone());
                out.insert("enclosureType".into(), value.opt("type").into());
                out.insert("enclosureSize".into(), to_f64(value.g("length")).filter(|l| *l >= 0.0).map(|l| l as i64).into());
            }
            "chapters" if value.as_array().is_some_and(|l| l.iter().all(|c| c.opt("title").is_some() && c.g("start").is_number() && c.g("end").is_number())) => drop(out.insert(key.clone(), value.clone())),
            "publishedAt" if value.is_number() => drop(out.insert(key.clone(), (value.as_f64().unwrap_or(0.0) as i64).into())),
            _ => {}
        }
    }
    out
}

/// Returns if something changed
fn apply_edit(episode: &Value, body: &Value) -> Result<bool> {
    let mut set = edit(body);
    set.retain(|key, value| !same(episode.g(key), value));
    if !set.is_empty() {
        db().update("podcastEpisodes", episode.s("id"), set.clone())?;
    }
    Ok(!set.is_empty())
}

pub async fn update_episode(req: Req) -> Res {
    let item = podcast_of(&req)?;
    let Some(episode) = episode_of(&item, req.p("episodeId")) else { return text(404, "Episode not found") };
    if !apply_edit(episode, &req.body)? {
        return json(library::expanded_json(&item));
    }
    info!("[PodcastController] Updated episode \"{}\"", episode.s("title"));
    let item = library::load_item(item.s("id"))?.unwrap_or_default();
    socket::emit_item("item_updated", &item);
    json(library::expanded_json(&item))
}

/// Takes episodes out of a podcast, and deletes their files if wanted
fn remove_episodes(item: &Obj, ids: &[String], with_files: bool) -> Result<Obj> {
    let episodes: Vec<&Value> = item["media"].arr("podcastEpisodes").iter().filter(|e| ids.iter().any(|id| e.s("id") == id)).collect();
    for episode in &episodes {
        remove_episode_row(episode.s("id"))?;
    }
    let gone = |f: &Value| episodes.iter().any(|e| e.g("audioFile").g("ino") == &f["ino"]);
    save_files(item.s("id"), item.arr("libraryFiles").iter().filter(|f| !gone(f)).cloned().collect())?;
    if with_files {
        for path in episodes.iter().map(|e| scan::path_of(e.g("audioFile"))).filter(|p| !p.is_empty()) {
            info!("[PodcastController] Hard deleted episode file at \"{path}\"");
            files::remove(path);
        }
    }
    let item = library::load_item(item.s("id"))?.context("The podcast is gone")?;
    socket::emit_item("item_updated", &item);
    Ok(item)
}

pub async fn remove_episode(req: Req) -> Res {
    let item = podcast_of(&req)?;
    let id = req.p("episodeId").to_string();
    if episode_of(&item, &id).is_none() {
        return code(404);
    }
    json(library::full_json(&remove_episodes(&item, &[id], req.flag("hard"))?))
}

// Several episodes, also of several podcasts

/// Pairs of an item and its episodes, in the order of the request
fn wanted<'a>(req: &Req, entries: &'a Value, with_payload: bool) -> Result<Vec<(Obj, &'a Value)>, Fail> {
    let invalid = || Fail::Text(400, "Invalid payload".into());
    let entries = entries.as_array().filter(|e| !e.is_empty()).ok_or_else(invalid)?;
    let mut seen = HashSet::new();
    let mut items: HashMap<&str, Option<Obj>> = HashMap::new();
    for entry in entries {
        let (item, episode) = (entry.s("libraryItemId"), entry.s("episodeId"));
        if item.is_empty() || episode.is_empty() || (with_payload && !entry.g("payload").is_object()) || !seen.insert((item, episode)) {
            return Err(invalid());
        }
        if !items.contains_key(item) {
            items.insert(item, library::load_item(item)?.filter(library::is_podcast));
        }
    }
    if items.values().flatten().any(|i| !req.user().can_see_item(i)) {
        return Err(Fail::Code(403));
    }
    Ok(entries.iter().filter_map(|e| Some((items[e.s("libraryItemId")].clone()?, e))).filter(|(item, e)| episode_of(item, e.s("episodeId")).is_some()).collect())
}

pub async fn batch_get(req: Req) -> Res {
    let found = wanted(&req, req.body.g("episodes"), false)?;
    let out: Vec<Value> = found.iter().filter_map(|(item, e)| Some(library::episode_expanded_json(episode_of(item, e.s("episodeId"))?, item.s("id")))).collect();
    json(json!({ "episodes": out }))
}

pub async fn batch_update(req: Req) -> Res {
    if !req.user().can_update() {
        return code(403);
    }
    let found = wanted(&req, &req.body, true)?;
    if found.is_empty() {
        return text(404, "Episodes not found");
    }
    let (mut count, mut changed) = (0, HashSet::new());
    db().transaction(|| {
        for (item, entry) in &found {
            if let Some(episode) = episode_of(item, entry.s("episodeId")) {
                if apply_edit(episode, &entry["payload"])? {
                    count += 1;
                    changed.insert(item.str("id"));
                }
            }
        }
        Ok(())
    })?;
    changed.iter().for_each(|id| socket::emit_item_id("item_updated", id));
    json(json!({ "success": true, "updates": count }))
}

pub async fn batch_delete(req: Req) -> Res {
    if !req.user().can_delete() {
        return code(403);
    }
    let found = wanted(&req, req.body.g("episodes"), false)?;
    if found.is_empty() {
        return text(404, "Episodes not found");
    }
    let mut by_item: Vec<(&Obj, Vec<String>)> = vec![];
    for (item, entry) in &found {
        match by_item.iter_mut().find(|(i, _)| i["id"] == item["id"]) {
            Some((_, ids)) => ids.push(entry.str("episodeId")),
            None => by_item.push((item, vec![entry.str("episodeId")])),
        }
    }
    for (item, ids) in by_item {
        remove_episodes(item, &ids, req.flag("hard"))?;
    }
    json(json!({ "success": true, "removed": found.len() }))
}

pub async fn batch_download(req: Req) -> Res {
    if !req.user().can_download() {
        return code(403);
    }
    let found = wanted(&req, req.body.g("episodes"), false)?;
    let several = found.iter().any(|(item, _)| item["id"] != found[0].0["id"]);
    let mut names: HashSet<String> = HashSet::new();
    let mut list = vec![];
    for (item, entry) in &found {
        let path = episode_of(item, entry.s("episodeId")).map_or("", |e| scan::path_of(e.g("audioFile")));
        if path.is_empty() {
            continue;
        }
        let name = if several { format!("{}/{}", basename(item.s("path")), basename(path)) } else { basename(path).to_string() };
        let (base, ext) = (name.strip_suffix(extname(&name)).unwrap_or(&name).to_string(), extname(&name).to_string());
        let mut unique = name.clone();
        let mut number = 2;
        while !names.insert(unique.clone()) {
            unique = format!("{base} ({number}){ext}");
            number += 1;
        }
        list.push((path.to_string(), unique));
    }
    if list.is_empty() {
        return text(404, "No downloadable episode files found");
    }
    Ok(attachment(content("application/zip", files::zip_files(list)), &format!("PodcastEpisodes-{}.zip", now())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits() {
        let set = edit(&json!({ "title": "T", "season": 3, "description": "<script>x</script><p>a</p>", "enclosure": { "url": "u", "length": "12" }, "publishedAt": 5, "chapters": [{ "title": "" }], "id": "no" }));
        assert_eq!(Value::Object(set), json!({ "title": "T", "description": "<p>a</p>", "enclosureURL": "u", "enclosureType": null, "enclosureSize": 12, "publishedAt": 5 }));
    }

    #[test]
    fn subscriptions() {
        let out = opml(&[obj(json!({ "title": "A & B", "feedURL": "https://x/?a&b" })), obj(json!({ "title": "No feed" }))]);
        assert_eq!(parse::opml(&out), vec![json!({ "title": "A & B", "feedUrl": "https://x/?a&b" })]);
    }

    #[test]
    fn file_names() {
        let item = obj(json!({ "id": "i", "libraryId": "l", "path": "/p/Show", "media": { "title": "Show", "genres": ["A"] } }));
        let mut d = Download::new(&item, &json!({ "title": "One: Two?", "enclosure": { "url": "https://x/a.M4A?b=c.mp3" } }), false).unwrap();
        assert_eq!(d.target(), "/p/Show/One - Two.m4a");
        d.url = "https://x/play".into();
        assert_eq!(d.target(), "/p/Show/One - Two.mp3");
        assert!(Download::new(&item, &json!({ "title": "x" }), false).is_none());
    }
}
