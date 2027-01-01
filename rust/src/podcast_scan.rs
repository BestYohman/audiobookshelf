//! Reads one podcast: its episodes, details and cover.
use crate::db::db;
use crate::json::{obj, same, Obj, J};
use crate::scan::{kind_of, path_of, Changes, ScanItem, ScanLog};
use crate::util::{extname, title_ignore_prefix};
use crate::{audio, book_scan, covers, html, items, library, podcasts};
use anyhow::Result;
use serde_json::{json, Value};

/// An episode for a sound file that somebody has put into the folder
fn episode_of(file: &Value, log: &mut ScanLog) -> Obj {
    let mut file = file.clone();
    file["index"] = 1.into();
    let name = file["metadata"].s("filename");
    let title = file["metaTags"].opt("tagTitle").unwrap_or(name.strip_suffix(extname(name)).unwrap_or(name)).to_string();
    let chapters = file.g("chapters").clone();
    let mut episode = obj(json!({ "title": title, "audioFile": file, "chapters": chapters, "extraData": {} }));
    audio::episode_details(&mut episode, log);
    log.info(format!("New Podcast episode \"{}\" found", episode.s("title")));
    episode
}

fn details_of(item: &ScanItem, first_file: Option<&Value>, item_id: Option<&str>, log: &mut ScanLog) -> Obj {
    let mut out = obj(json!({ "title": item.found.g("title") }));
    if let Some(file) = first_file {
        audio::podcast_details(file, &mut out, log);
    }
    book_scan::take_metadata_file(&mut out, item, item_id, log);
    if let Some(description) = out.opt("description").map(html::sanitize) {
        out.insert("description".into(), description.into());
    }
    let sort = title_ignore_prefix(out.s("title"));
    out.insert("titleIgnorePrefix".into(), sort.into());
    out
}

pub async fn add(item: &ScanItem, log: &mut ScanLog) -> Result<Option<String>> {
    let mut row = item.new_row();
    let sounds: Vec<Value> = row.arr("libraryFiles").iter().filter(|f| kind_of(f) == "audio").cloned().collect();
    let files = audio::examine_all(false, &sounds, &item.found).await;
    if files.is_empty() {
        log.warn(format!("Library item at path \"{}\" has no audio files - ignoring", item.rel_path));
        return Ok(None);
    }
    let id = row.str("id");
    let mut podcast = details_of(item, files.first(), None, log);
    let mut cover = book_scan::image_of(item);
    if cover.is_none() {
        if let Some(file) = files.iter().find(|f| f.b("embeddedCoverArt")) {
            cover = covers::from_audio(path_of(file), file.s("embeddedCoverArt"), &id, Some(&item.path)).await;
        }
    }
    podcast.extend(obj(json!({
        "explicit": podcast.b("explicit"), "coverPath": cover, "podcastType": podcast.opt("podcastType").unwrap_or("episodic"), "autoDownloadEpisodes": false, "autoDownloadSchedule": "0 * * * *",
        "lastEpisodeCheck": 0, "maxEpisodesToKeep": 0, "maxNewEpisodesToDownload": 3, "numEpisodes": files.len()
    })));
    for key in ["genres", "tags"] {
        podcast.entry(key).or_insert(json!([]));
    }
    row.insert("title".into(), podcast["title"].clone());
    row.insert("titleIgnorePrefix".into(), podcast["titleIgnorePrefix"].clone());
    db().transaction(|| {
        let podcast = db().insert("podcasts", podcast)?;
        row.insert("mediaId".into(), podcast["id"].clone());
        db().insert("libraryItems", row)?;
        for file in &files {
            let mut episode = episode_of(file, log);
            episode.insert("podcastId".into(), podcast["id"].clone());
            db().insert("podcastEpisodes", episode)?;
        }
        Ok(())
    })?;
    items::save_metadata_file(&id)?;
    Ok(Some(id))
}

pub async fn rescan(row: &Obj, item: &ScanItem, changes: &Changes, log: &mut ScanLog) -> Result<bool> {
    let id = row.s("id");
    let Some(loaded) = library::load_item(id)? else { return Ok(false) };
    let podcast = &loaded["media"];
    let podcast_id = podcast.s("id");
    let mut episodes = podcast.arr("podcastEpisodes").to_vec();
    let (removed, modified, added) = (changes.removed_of("audio"), changes.modified_of("audio"), changes.added_of("audio"));
    let mut episodes_changed = false;
    if !removed.is_empty() || !modified.is_empty() || !added.is_empty() {
        let is_gone = |e: &Value| removed.iter().any(|r| path_of(r) == path_of(e.g("audioFile")) || r["ino"] == e.g("audioFile")["ino"]);
        for episode in episodes.iter().filter(|e| is_gone(e)) {
            podcasts::remove_episode_row(episode.s("id"))?;
            log.info(format!("Podcast episode \"{}\" audio file was removed", episode.s("title")));
            episodes_changed = true;
        }
        episodes.retain(|e| !is_gone(e));
        let new_versions: Vec<Value> = modified.iter().map(|(_, new)| new.clone()).collect();
        let mut new_files = vec![];
        for new in audio::examine_all(false, &new_versions, &item.found).await {
            let found = episodes.iter_mut().find(|e| path_of(e.g("audioFile")) == path_of(&new) || e.g("audioFile")["ino"] == new["ino"]);
            let Some(episode) = found else {
                new_files.push(new);
                continue;
            };
            let before = episode.as_object().cloned().unwrap_or_default();
            let mut after = before.clone();
            audio::update_examined(&mut after["audioFile"], &new);
            audio::episode_details(&mut after, log);
            let different: Obj = after.iter().filter(|(k, v)| !same(before.g(k), v)).map(|(k, v)| (k.clone(), v.clone())).collect();
            if !different.is_empty() {
                db().update("podcastEpisodes", before.s("id"), different)?;
                *episode = after.into();
                episodes_changed = true;
            }
        }
        new_files.extend(audio::examine_all(false, &added, &item.found).await);
        for file in new_files {
            // A download that has just ended was added by the download
            if episodes.iter().any(|e| path_of(e.g("audioFile")) == path_of(&file)) {
                continue;
            }
            let mut episode = episode_of(&file, log);
            episode.insert("podcastId".into(), podcast_id.into());
            episodes.push(db().insert("podcastEpisodes", episode)?.into());
            episodes_changed = true;
        }
    }

    let mut set = details_of(item, episodes.first().map(|e| e.g("audioFile")), Some(id), log);
    set.retain(|_, value| !value.as_array().is_some_and(Vec::is_empty));
    set.insert("numEpisodes".into(), episodes.len().into());
    let mut cover = podcast.opt("coverPath").map(str::to_string);
    if let Some(path) = &cover {
        if changes.removed_of("image").iter().any(|f| path_of(f) == path) {
            cover = None;
        } else if let Some((_, new)) = changes.modified_of("image").iter().find(|(old, _)| path_of(old) == path) {
            cover = Some(path_of(new).to_string());
            covers::purge_cover(id);
        }
    }
    if cover.is_none() {
        cover = book_scan::image_of(item);
    }
    if cover.is_none() {
        if let Some(file) = episodes.iter().map(|e| e.g("audioFile")).find(|f| f.b("embeddedCoverArt")) {
            cover = covers::from_audio(path_of(file), file.s("embeddedCoverArt"), id, Some(&item.path)).await;
        }
    }
    set.insert("coverPath".into(), cover.into());
    set.retain(|key, value| !same(podcast.g(key), value));
    let details_changed = !set.is_empty();
    if details_changed {
        db().update("podcasts", podcast_id, set)?;
    }
    if details_changed || episodes_changed {
        db().update("libraryItems", id, Obj::new())?;
        items::save_metadata_file(id)?;
    }
    Ok(details_changed || episodes_changed)
}
