//! Work on sound files: one m4b file from many files, and tags. Also finds ffmpeg, or downloads it.
use crate::cfg::{cfg, env, exe_dir, metadata_path};
use crate::ffmpeg::{self, args, Failed};
use crate::http::{code, ok, text, Fail, Req, Res};
use crate::json::{num, Obj, J};
use crate::library::{author_names, load_item, used_files};
use crate::tasks::{self, Task};
use crate::util::{basename, dirname, extname, join, posix};
use crate::{error, files, info, library, net, socket, warn};
use anyhow::{anyhow, ensure, Context, Result};
use parking_lot::Mutex;
use serde_json::{json, Value};
use crate::work::WriteTurn;
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::Notify;

/// The tags that files get, for the page that shows them before
pub fn tags_for_files(item: &Obj, count: usize) -> Value {
    let book = &item["media"];
    let (title, subtitle, authors) = (book.s("title"), book.s("subtitle"), author_names(book));
    let album = if subtitle.is_empty() { title.to_string() } else { format!("{title}: {subtitle}") };
    let series: Vec<String> = book.arr("series").iter().map(library::series_with_sequence).collect();
    let all = [
        ("title", title.to_string()), ("artist", authors.clone()), ("album_artist", authors), ("album", album), ("TIT3", subtitle.to_string()), ("genre", book.strings("genres").join("; ")),
        ("date", book.str("publishedYear")), ("comment", book.str("description")), ("description", book.str("description")), ("composer", book.strings("narrators").join(", ")),
        ("copyright", book.str("publisher")), ("publisher", book.str("publisher")), ("TRACKTOTAL", count.to_string()), ("grouping", series.join("; ")),
    ];
    all.into_iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| (k.to_string(), Value::from(v))).collect::<Obj>().into()
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, ';' | '=' | '\n' | '\\' | '#') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The form that ffmpeg reads
fn tag_file(tags: &Value, chapters: &[Value]) -> String {
    let mut out = String::from(";FFMETADATA1\n");
    for (key, value) in tags.as_object().into_iter().flatten() {
        out.push_str(&format!("{key}={}\n", escape(value.as_str().unwrap_or(""))));
    }
    for c in chapters {
        out.push_str(&format!("\n[CHAPTER]\nTIMEBASE=1/1000\nSTART={}\nEND={}\n", (c.f("start") * 1000.0).floor(), (c.f("end") * 1000.0).floor()));
        if let Some(title) = c.opt("title") {
            out.push_str(&format!("title={}\n", escape(title)));
        }
    }
    out
}

// A new version of a file is written over the old one, so that the file keeps its number. What is to do is noted before
// the old file is touched. If the computer stops in the middle, it is finished at the next start.

const NOTE: &str = ".todo";

fn copy_into(from: &str, to: &str) -> std::io::Result<()> {
    let mut source = std::fs::File::open(from)?;
    let mut target = std::fs::OpenOptions::new().write(true).truncate(true).open(to)?;
    std::io::copy(&mut source, &mut target)?;
    target.sync_all()
}

fn state_of(path: &str) -> Value {
    files::stat(path).map_or(Value::Null, |s| json!([s.size, s.mtime]))
}

fn note_of(new: &str) -> String {
    format!("{new}{NOTE}")
}

/// Writes `new` over `old`. After that `old` gets the name `name`, and the files in `remove` go away. The note stays, so that
/// the book can be scanned before it is removed. Without a note after a problem, nothing has changed.
fn hand_over(new: &str, old: &str, name: Option<&str>, remove: &[String]) -> Result<()> {
    for path in remove.iter().map(String::as_str).chain([old]) {
        files::can_change(path).with_context(|| format!("\"{path}\" can not be changed. Maybe another program uses it"))?;
    }
    let more = files::size_of(new) - files::size_of(old);
    if let Some(free) = files::free_space(dirname(old)).filter(|_| more > 0) {
        ensure!(more as u64 + 32 * 1024 * 1024 <= free, "There is not enough space on the drive of \"{old}\". The new file needs {} MB more", more / 1_000_000 + 33);
    }
    let note = note_of(new);
    std::fs::OpenOptions::new().write(true).open(new)?.sync_all()?;
    let before = state_of(old);
    let remove: Vec<Value> = remove.iter().map(|path| json!({ "path": path, "before": state_of(path) })).collect();
    let todo = json!({ "old": old, "before": before, "name": name, "remove": remove });
    std::fs::File::create(&note).and_then(|mut f| f.write_all(todo.to_string().as_bytes()).and_then(|_| f.sync_all())).with_context(|| format!("Failed to write \"{note}\""))?;
    finish(new, &todo).inspect_err(|_| {
        if state_of(old) == before {
            files::remove(&note);
        }
    })
}

/// The new version is removed as the last step. Without it only files that could not be removed may be left.
fn finish(new: &str, todo: &Value) -> Result<()> {
    let (old, name) = (todo.s("old"), todo.opt("name").filter(|n| *n != todo.s("old")));
    // Without the old file this was nearly done
    let is_in_place = !files::exists(new) || name.is_some_and(|name| !files::exists(old) && files::exists(name));
    if !is_in_place {
        copy_into(new, old).with_context(|| format!("\"{old}\" can not be written"))?;
        if let Some(name) = name {
            std::fs::rename(old, name).with_context(|| format!("\"{old}\" can not get the name \"{name}\""))?;
        }
    }
    for file in todo.arr("remove") {
        let path = file.s("path");
        // Somebody may have put another file there since then
        if files::exists(path) && state_of(path) == file["before"] {
            files::remove(path);
        }
    }
    if files::exists(new) {
        files::remove(new);
    }
    Ok(())
}

/// If a file is still as it was when this program stopped, and was not replaced by somebody since then
fn is_unfinished(new: &str, todo: &Value) -> bool {
    let old = todo.s("old");
    if !files::exists(new) {
        return true;
    }
    if !files::exists(old) {
        return todo.opt("name").is_some_and(files::exists);
    }
    let start = |path: &str| {
        let mut data = vec![];
        let _ = std::fs::File::open(path).and_then(|f| f.take(4096).read_to_end(&mut data));
        data
    };
    let (now, wanted) = (start(old), start(new));
    // After a power cut a part can be empty
    state_of(old) == todo["before"] || (files::size_of(old) <= files::size_of(new) && (wanted.starts_with(&now) || now.iter().all(|b| *b == 0)))
}

/// "tagged-<id>.mp3" and "encoding-<id>.m4b". A track of a book can begin with the same words.
fn is_new_version(name: &str) -> bool {
    ["tagged-", "encoding-"].iter().any(|start| name.strip_prefix(start).and_then(|rest| rest.get(..36)).is_some_and(crate::util::is_uuid))
}

/// Ends what was stopped the last time, before anything else looks at the books
pub async fn finish_work(turn: WriteTurn) {
    for folder in std::fs::read_dir(metadata_path(&["cache", "items"])).into_iter().flatten().flatten().map(|e| e.path()) {
        let id = folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let (path, name) = (posix(&entry.path()), entry.file_name().to_string_lossy().into_owned());
            let Some(new) = path.strip_suffix(NOTE) else {
                if is_new_version(&name) && !files::exists(&note_of(&path)) {
                    files::remove(&path);
                }
                continue;
            };
            let todo: Value = std::fs::read(&path).ok().and_then(|text| serde_json::from_slice(&text).ok()).unwrap_or_default();
            let old = todo.s("old");
            if old.is_empty() {
                // Nothing had begun yet
                files::remove(&path);
            } else if !files::exists(dirname(old)) {
                warn!("[Tools] The new version of \"{old}\" is not in place yet, as its folder can not be reached. It is tried again at the next start");
            } else if !is_unfinished(new, &todo) {
                warn!("[Tools] \"{old}\" has changed since its new version was made, so it stays as it is");
                files::remove(new);
                files::remove(&path);
            } else if let Err(err) = finish(new, &todo) {
                error!("[Tools] The new version of \"{old}\" is not in place yet: {err:#}. It is tried again at the next start");
            } else {
                info!("[Tools] The new version of \"{old}\" is in place. This was not finished the last time");
                match crate::scan::scan_written(&turn, &id, old, todo.opt("name").unwrap_or(old)).await {
                    Ok(()) => drop(files::remove(&path)),
                    Err(err) => error!("[Tools] \"{old}\" can not be scanned: {err:#}"),
                }
            }
        }
    }
}

/// Removes the files of items that are only kept for a while, but not those that are still needed
pub fn purge_items() {
    for folder in std::fs::read_dir(metadata_path(&["cache", "items"])).into_iter().flatten().flatten().map(|e| posix(&e.path())) {
        let is_needed = std::fs::read_dir(&folder).into_iter().flatten().flatten().any(|e| e.file_name().to_string_lossy().ends_with(NOTE));
        if is_needed {
            warn!("[CacheManager] \"{folder}\" stays, as a new version of a file in it is not in place yet");
        } else {
            files::remove(&folder);
        }
    }
}

fn is_writable_dir(path: &str) -> bool {
    let probe = format!("{}/.abs-{}.tmp", path.trim_end_matches('/'), uuid::Uuid::new_v4());
    let works = std::fs::File::create(&probe).is_ok();
    let _ = std::fs::remove_file(probe);
    works
}

/// Makes a new version of a file with tags, chapters and a cover, in the folder `temp`. Returns its path.
async fn write_tags(file: &str, temp: &str, cover: Option<&str>, tag_path: &str, track: i64, kind: &str, duration: f64, progress: impl Fn(f64), stop: Option<&Notify>) -> Result<String, Failed> {
    let ext = extname(file);
    let new = format!("{temp}/tagged-{}{ext}", uuid::Uuid::new_v4());
    let mut a = args(&["-i", file, "-i", tag_path]);
    let cover = cover.filter(|c| files::exists(c));
    a.extend(cover.iter().flat_map(|c| args(&["-i", c])));
    a.extend(args(&["-map", "0:a", "-map_metadata", "1", "-map_metadata", "0", "-map_chapters", "1", "-c", "copy"]));
    if track > 0 {
        a.extend(args(&["-metadata", &format!("track={track}")]));
    }
    match kind {
        "audio/mp4" => a.extend(args(&["-f", "mp4"])),
        "audio/mpeg" => a.extend(args(&["-id3v2_version", "3"])),
        _ => {}
    }
    match cover {
        Some(cover) => {
            a.extend(args(&["-map", "2:v", "-disposition:v:0", "attached_pic", "-metadata:s:v", "title=Cover", "-metadata:s:v", "comment=Cover"]));
            if extname(cover).eq_ignore_ascii_case(".webp") {
                a.extend(args(&["-c:v", "mjpeg"]));
            }
        }
        None => a.extend(args(&["-map", "0:v?"])),
    }
    a.push(new.clone());
    let result = ffmpeg::run(a, |time| progress((time / duration.max(0.1) * 100.0).min(100.0)), stop).await;
    if let Err(err) = result {
        files::remove(&new);
        return Err(err);
    }
    Ok(new)
}

/// Where the original of a file is kept. Files in different folders can have the same name.
fn backup_path(cache: &str, file: &Value) -> String {
    let rel = file["metadata"].s("relPath");
    let is_inside = !rel.is_empty() && Path::new(rel).components().all(|c| matches!(c, std::path::Component::Normal(_)));
    join(cache, if is_inside { rel } else { basename(crate::scan::path_of(file)) })
}

fn back_up(path: &str, backup: &str) -> Result<()> {
    std::fs::create_dir_all(dirname(backup))?;
    std::fs::copy(path, backup).with_context(|| format!("Failed to copy \"{path}\" to \"{backup}\""))?;
    Ok(())
}

fn cache_folder(item_id: &str) -> String {
    metadata_path(&["cache", "items", item_id])
}

fn folder_of(item: &Obj) -> String {
    if item.b("isFile") { dirname(item.s("path")).to_string() } else { item.str("path") }
}

fn track_event(event: &str, item_id: &str, file: &Value, progress: Option<f64>) {
    let mut data = json!({ "libraryItemId": item_id, "ino": file["ino"] });
    if let Some(progress) = progress {
        data["progress"] = num(progress);
    }
    socket::emit_admins(event, data);
}

fn task_progress(item_id: &str, progress: f64) {
    socket::emit_admins("task_progress", json!({ "libraryItemId": item_id, "progress": num(progress) }));
}

// One m4b file

static MERGES: LazyLock<Mutex<HashMap<String, Arc<Notify>>>> = LazyLock::new(Default::default);

async fn merge(item: Obj, user_id: String, options: HashMap<String, String>) {
    let id = item.str("id");
    let title = item["media"].str("title");
    let (folder, cache) = (folder_of(&item), cache_folder(&id));
    let path = item.s("path");
    let name = if item.b("isFile") { basename(path).strip_suffix(extname(path)).unwrap_or(basename(path)) } else { basename(path) };
    let target = join(&folder, &format!("{name}.m4b"));
    let used: Vec<Value> = used_files(&item["media"]).into_iter().cloned().collect();
    let data = json!({
        "libraryItemId": id, "libraryItemDir": folder, "userId": user_id, "originalTrackPaths": used.iter().map(crate::scan::path_of).collect::<Vec<_>>(), "inos": used.iter().map(|f| f["ino"].clone()).collect::<Vec<_>>(),
        "targetFilename": basename(&target), "targetFilepath": target, "duration": item["media"]["duration"], "encodeOptions": options
    });
    let description = tasks::text(format!("Encoding audiobook \"{title}\" into a single m4b file."), "MessageTaskEncodingM4bDescription", &[&title]);
    let task = Task::start("encode-m4b", tasks::text("Encoding M4b", "MessageTaskEncodingM4b", &[]), description, false, data, None);
    let stop = Arc::new(Notify::new());
    MERGES.lock().insert(id.clone(), stop.clone());
    info!("Start m4b encode for {id} - TaskId: {}", task.id());
    let result = make_m4b(&item, &used, &cache, &folder, &target, &options, &stop).await;
    MERGES.lock().remove(&id);
    for name in ["ffmetadata.txt", "files.txt"] {
        files::remove(&join(&cache, name));
    }
    match result {
        Ok(()) => {
            info!("[AbMergeManager] \"{title}\" is now \"{target}\"");
            task.finish_as_is();
        }
        Err(problem) => {
            error!("[AbMergeManager] Encoding \"{title}\" ended: {}", problem.s("text"));
            task.fail(problem);
        }
    }
}

fn clean_option(options: &HashMap<String, String>, name: &str, default: &str) -> String {
    options.get(name).filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).cloned().unwrap_or_else(|| default.to_string())
}

async fn make_m4b(item: &Obj, used: &[Value], cache: &str, folder: &str, target: &str, options: &HashMap<String, String>, stop: &Notify) -> Result<(), Value> {
    let stopped = || tasks::text("Task canceled by user", "MessageTaskCanceledByUser", &[]);
    let id = item.s("id");
    let book = &item["media"];
    if !is_writable_dir(folder) {
        return Err(tasks::text("Target directory is not writable", "MessageTaskTargetDirectoryNotWritable", &[]));
    }
    // Better now than after half an hour
    all_can_change(used)?;
    // The name can not be the one of a track, as the originals are kept in the same folder
    let (tag_path, list, temp) = (join(cache, "ffmetadata.txt"), join(cache, "files.txt"), join(cache, &format!("encoding-{}.m4b", uuid::Uuid::new_v4())));
    files::write_text(&tag_path, &tag_file(&tags_for_files(item, 1), book.arr("chapters"))).map_err(|err| {
        error!("[AbMergeManager] {err:#}");
        tasks::text("Failed to write metadata file", "MessageTaskFailedToWriteMetadataFile", &[])
    })?;
    let failed = || tasks::text("Failed to merge audio files", "MessageTaskFailedToMergeAudioFiles", &[]);
    let first = crate::scan::path_of(&used[0]);
    let mut a = if used.len() > 1 {
        ffmpeg::write_concat_file(used, &list, 0.0).map_err(|_| failed())?;
        args(&["-safe", "0", "-f", "concat", "-i", &list])
    } else if extname(first).eq_ignore_ascii_case(".m4b") {
        args(&["-f", "mp4", "-i", first])
    } else {
        args(&["-i", first])
    };
    let (codec, channels, rate) = (clean_option(options, "codec", "aac"), clean_option(options, "channels", "2"), clean_option(options, "bitrate", "128k"));
    a.extend(args(&["-f", "mp4", "-map", "0:a", "-acodec", &codec, "-ac", &channels, "-b:a", &rate, &temp]));
    // The first 95 percent are the sound, the rest are the tags
    let total = book.f("duration").max(0.1);
    let mut at = 0;
    let mut start = 0.0;
    track_event("track_started", id, &used[0], None);
    let result = ffmpeg::run(
        a,
        |time| {
            while at + 1 < used.len() && time >= start + used[at].f("duration") {
                start += used[at].f("duration");
                track_event("track_finished", id, &used[at], None);
                at += 1;
                track_event("track_started", id, &used[at], None);
            }
            track_event("track_progress", id, &used[at], Some(((time - start) / used[at].f("duration").max(0.1) * 100.0).clamp(0.0, 100.0)));
            task_progress(id, (time / total * 95.0).min(95.0));
        },
        Some(stop),
    )
    .await;
    match result {
        Ok(()) => used[at..].iter().for_each(|file| track_event("track_finished", id, file, None)),
        Err(why) => {
            files::remove(&temp);
            return Err(if why == Failed::Stopped { stopped() } else { failed() });
        }
    }
    let tagged = write_tags(&temp, cache, book.opt("coverPath"), &tag_path, 1, "audio/mp4", total, |p| task_progress(id, 95.0 + p * 0.05), Some(stop)).await;
    files::remove(&temp);
    let new = match tagged {
        Ok(new) => new,
        Err(Failed::Stopped) => return Err(stopped()),
        Err(Failed::Error(err)) => {
            error!("[AbMergeManager] {err}");
            return Err(tasks::text("Failed to embed metadata in file encoding.m4b", "MessageTaskFailedToEmbedMetadataInFile", &[basename(target)]));
        }
    };
    // Nothing of the original goes before the new file is complete
    put_in_place(id, used, cache, &new, target).await.map_err(|err| {
        error!("[AbMergeManager] Failed to move the m4b file to \"{target}\": {err:#}");
        tasks::text("Failed to move m4b file", "MessageTaskFailedToMoveM4bFile", &[])
    })
}

async fn put_in_place(item_id: &str, used: &[Value], cache: &str, new: &str, target: &str) -> Result<()> {
    let is_target = |path: &str| path == target || files::is_same(path, target);
    let first = crate::scan::path_of(&used[0]);
    let others: Vec<String> = used[1..].iter().map(|f| f["metadata"].str("path")).filter(|p| !is_target(p)).collect();
    let saved = (|| {
        for file in used {
            back_up(crate::scan::path_of(file), &backup_path(cache, file))?;
        }
        if files::exists(target) {
            files::can_change(target).with_context(|| format!("\"{target}\" can not be changed. Maybe another program uses it"))?;
            // Another file with this name, which the book does not play
            if !used.iter().any(|f| is_target(crate::scan::path_of(f))) {
                back_up(target, &join(cache, &format!("before/{}", basename(target))))?;
            }
        }
        Ok(())
    })();
    let turn = crate::work::write_turn().await;
    let note = note_of(new);
    // The first file becomes the new one, so that the book keeps its number
    if let Err(err) = saved.and_then(|_| hand_over(new, first, Some(target), &others)) {
        if files::exists(&note) {
            if let Err(problem) = copy_into(&backup_path(cache, &used[0]), first) {
                return Err(err.context(format!("The new file is finished at the next start, as the original can not be put back either ({problem}). The originals are in \"{cache}\"")));
            }
            files::remove(&note);
        }
        files::remove(new);
        return Err(err.context("The files of the book are as before"));
    }
    // The old files are gone, so the book can not be played before this
    crate::scan::scan_written(&turn, item_id, first, target).await.context("The new file is in place, but the book can not be scanned")?;
    let left: Vec<&String> = others.iter().filter(|p| files::exists(p)).collect();
    if let Some(path) = left.first() {
        error!("[AbMergeManager] {} old file(s), such as \"{path}\", can not be deleted. Maybe another program uses them. This is tried again at the next start", left.len());
    } else {
        files::remove(&note);
    }
    Ok(())
}

fn book_of(req: &Req) -> Result<Obj, Fail> {
    req.need_admin()?;
    let item = load_item(req.p("id"))?.ok_or(Fail::Code(404))?;
    if req.user().can_see_item(&item) { Ok(item) } else { Err(Fail::Code(403)) }
}

fn has_tracks(item: &Obj) -> bool {
    !library::is_podcast(item) && !used_files(&item["media"]).is_empty()
}

pub async fn encode_m4b(req: Req) -> Res {
    let item = book_of(&req)?;
    if item.b("isMissing") || item.b("isInvalid") {
        return text(404, "Audiobook not found");
    }
    if library::is_podcast(&item) {
        return text(400, "Invalid library item: not a book");
    }
    if !has_tracks(&item) {
        return text(400, "Invalid audiobook: no audio tracks");
    }
    if MERGES.lock().contains_key(item.s("id")) {
        return text(400, "Audiobook is already processing");
    }
    let user = req.user().id().to_string();
    crate::work::spawn(async move {
        let id = item.str("id");
        let _ = crate::work::spawn(merge(item, user, req.query)).await;
        MERGES.lock().remove(&id);
    });
    ok()
}

pub async fn cancel_m4b(req: Req) -> Res {
    req.need_admin()?;
    match MERGES.lock().get(req.p("id")) {
        Some(stop) => {
            stop.notify_one();
            ok()
        }
        None => code(404),
    }
}

// Tags

#[derive(Clone)]
struct TagJob {
    item_id: String,
    user_id: String,
    chapters: bool,
    backup: bool,
}

#[derive(Default)]
struct TagQueue {
    current: Option<TagJob>,
    waiting: VecDeque<TagJob>,
}

static TAGS: LazyLock<Mutex<TagQueue>> = LazyLock::new(Default::default);

impl TagQueue {
    fn has(&self, id: &str) -> bool {
        self.current.iter().chain(&self.waiting).any(|j| j.item_id == id)
    }
}

/// Books that wait for their tags
pub fn queued() -> Vec<Value> {
    TAGS.lock().waiting.iter().map(|j| json!({ "libraryItemId": j.item_id, "userId": j.user_id, "options": { "forceEmbedChapters": j.chapters, "backupFiles": j.backup } })).collect()
}

fn add_tag_job(job: TagJob) {
    let mut queue = TAGS.lock();
    if queue.current.is_some() {
        socket::emit_admins("metadata_embed_queue_update", json!({ "libraryItemId": job.item_id, "queued": true }));
        queue.waiting.push_back(job);
        return;
    }
    queue.current = Some(job);
    drop(queue);
    crate::work::spawn(async {
        loop {
            let job = TAGS.lock().current.clone();
            let Some(job) = job else { break };
            // On its own, so that the others get their turn whatever happens
            let _ = crate::work::spawn(async move { embed(&job).await }).await;
            let mut queue = TAGS.lock();
            queue.current = queue.waiting.pop_front();
            if let Some(next) = &queue.current {
                socket::emit_admins("metadata_embed_queue_update", json!({ "libraryItemId": next.item_id, "queued": false }));
            }
        }
    });
}

async fn embed(job: &TagJob) {
    let item = match load_item(&job.item_id) {
        Ok(Some(item)) => item,
        Ok(None) => return,
        Err(err) => return error!("[AudioMetadataManager] {err:#}"),
    };
    let title = item["media"].str("title");
    let used: Vec<Value> = used_files(&item["media"]).into_iter().cloned().collect();
    let list: Vec<Value> = used.iter().map(|f| json!({ "index": f["index"], "ino": f["ino"], "filename": f["metadata"]["filename"], "path": f["metadata"]["path"], "duration": f["duration"] })).collect();
    let data = json!({
        "libraryItemId": job.item_id, "libraryItemDir": folder_of(&item), "userId": job.user_id, "audioFiles": list, "duration": item["media"]["duration"],
        "options": { "forceEmbedChapters": job.chapters, "backupFiles": job.backup }
    });
    let description = tasks::text(format!("Embedding metadata in audiobook \"{title}\"."), "MessageTaskEmbeddingMetadataDescription", &[&title]);
    let task = Task::start("embed-metadata", tasks::text("Embedding Metadata", "MessageTaskEmbeddingMetadata", &[]), description, false, data, None);
    match embed_all(&item, &used, job).await {
        Ok(()) => task.finish_as_is(),
        Err(problem) => {
            error!("[AudioMetadataManager] \"{title}\": {}", problem.s("text"));
            task.fail(problem);
        }
    }
}

fn all_can_change(used: &[Value]) -> Result<(), Value> {
    for path in used.iter().map(crate::scan::path_of) {
        if let Err(err) = files::can_change(path) {
            let name = basename(path);
            error!("[Tools] \"{path}\" can not be changed: {err}");
            return Err(tasks::text(format!("Audio file \"{name}\" is not writable"), "MessageTaskAudioFileNotWritable", &[name]));
        }
    }
    Ok(())
}

async fn embed_all(item: &Obj, used: &[Value], job: &TagJob) -> Result<(), Value> {
    let id = item.s("id");
    let book = &item["media"];
    if !is_writable_dir(&folder_of(item)) {
        return Err(tasks::text("Target directory is not writable", "MessageTaskTargetDirectoryNotWritable", &[]));
    }
    all_can_change(used)?;
    if used.is_empty() {
        return Err(tasks::text("The book has no audio files any more", "MessageTaskFailedToEmbedMetadataInFile", &[item["media"].s("title")]));
    }
    let cache = cache_folder(id);
    let is_new = !files::exists(&cache);
    let tag_path = join(&cache, "ffmetadata.txt");
    let chapters = if used.len() == 1 || job.chapters { book.arr("chapters") } else { &[] };
    files::write_text(&tag_path, &tag_file(&tags_for_files(item, used.len()), chapters)).map_err(|err| {
        error!("[AudioMetadataManager] {err:#}");
        tasks::text("Failed to write metadata file", "MessageTaskFailedToWriteMetadataFile", &[])
    })?;
    let kind = used[0].s("mimeType");
    let kind = if used.iter().all(|f| f.s("mimeType") == kind) { kind } else { "" };
    let total = book.f("duration").max(0.1);
    let mut done = 0.0;
    for file in used {
        let path = crate::scan::path_of(file);
        let name = basename(path);
        let share = file.f("duration") / total;
        track_event("track_started", id, file, None);
        if job.backup {
            back_up(path, &backup_path(&cache, file)).map_err(|err| {
                error!("[AudioMetadataManager] {err:#}");
                tasks::text(format!("Failed to backup audio file \"{name}\""), "MessageTaskFailedToBackupAudioFile", &[name])
            })?;
        }
        let progress = |p: f64| {
            task_progress(id, done + p * share);
            track_event("track_progress", id, file, Some(p));
        };
        let result = match write_tags(path, &cache, book.opt("coverPath"), &tag_path, file.i("index"), kind, file.f("duration"), progress, None).await {
            Ok(new) => {
                let _turn = crate::work::write_turn().await;
                let result = hand_over(&new, path, None, &[]);
                if result.is_ok() {
                    files::remove(&note_of(&new));
                } else if !files::exists(&note_of(&new)) {
                    files::remove(&new);
                }
                // With a note it is finished at the next start
                result
            }
            Err(why) => Err(anyhow!("{why:?}")),
        };
        if let Err(err) = result {
            error!("[AudioMetadataManager] Failed to tag audio file \"{path}\": {err:#}");
            return Err(tasks::text(format!("Failed to embed metadata in file \"{name}\""), "MessageTaskFailedToEmbedMetadataInFile", &[name]));
        }
        info!("[AudioMetadataManager] Successfully tagged audio file \"{path}\"");
        track_event("track_finished", id, file, None);
        done += share * 100.0;
    }
    if !job.backup && is_new {
        files::remove(&cache);
    } else if !job.backup {
        files::remove(&tag_path);
    }
    Ok(())
}

fn tag_job(req: &Req, item_id: &str) -> TagJob {
    TagJob { item_id: item_id.into(), user_id: req.user().id().into(), chapters: req.flag("forceEmbedChapters"), backup: req.flag("backup") }
}

pub async fn embed_metadata(req: Req) -> Res {
    let item = book_of(&req)?;
    if item.b("isMissing") || !has_tracks(&item) {
        return code(400);
    }
    if TAGS.lock().has(item.s("id")) {
        return text(400, "Library item is already in queue or processing");
    }
    add_tag_job(tag_job(&req, item.s("id")));
    ok()
}

pub async fn batch_embed(req: Req) -> Res {
    req.need_admin()?;
    let ids = req.body.strings("libraryItemIds");
    if ids.is_empty() {
        return text(400, "Invalid request payload");
    }
    for id in &ids {
        let Some(item) = load_item(id)? else { return code(404) };
        if !req.user().can_see_item(&item) {
            return code(403);
        }
        if item.b("isMissing") || !has_tracks(&item) {
            return code(400);
        }
        if TAGS.lock().has(id) {
            return text(400, "Library item is already in queue or processing");
        }
    }
    ids.iter().for_each(|id| add_tag_job(tag_job(&req, id)));
    ok()
}

// ffmpeg and ffprobe

const WANTED_VERSION: &str = "5.1";

async fn version_of(path: &str) -> Option<String> {
    let text = ffmpeg::output_of(path, "-version").await?;
    let rest = text.split_once("version ")?.1;
    Some(rest.split_whitespace().next()?.trim_start_matches('n').to_string())
}

/// 5.1 or newer, such as "5.1", "7.0.2-essentials_build" or "2023-02-13-git"
fn is_new_enough(version: &str) -> bool {
    let mut numbers = version.split(|c: char| !c.is_ascii_digit()).map(|n| n.parse::<u32>().unwrap_or(0));
    (numbers.next().unwrap_or(0), numbers.next().unwrap_or(0)) >= (5, 1)
}

/// Where the program can be, the best place first
fn places(name: &str, variable: &str) -> Vec<String> {
    let file = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    let mut out: Vec<String> = env(variable).into_iter().collect();
    out.extend(std::env::var_os("PATH").iter().flat_map(|p| std::env::split_paths(p).collect::<Vec<_>>()).map(|dir| posix(&dir.join(&file))));
    out.push(posix(&exe_dir().join(&file)));
    out.push(join(&cfg().config, &file));
    out.retain(|p| Path::new(p).is_file());
    out
}

/// The path, and if it is new enough
async fn find(name: &str, variable: &str) -> Option<(String, bool)> {
    let mut other = None;
    for path in places(name, variable) {
        if env("SKIP_BINARIES_CHECK").as_deref() == Some("1") && env(variable).as_deref() == Some(path.as_str()) {
            return Some((path, true));
        }
        match version_of(&path).await {
            Some(version) if is_new_enough(&version) => return Some((path, true)),
            Some(_) => other = other.or(Some((path, false))),
            None => {}
        }
    }
    other
}

async fn download(name: &str) -> Result<String> {
    let system = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "windows-64",
        ("linux", "x86_64") => "linux-64",
        ("linux", "aarch64") => "linux-arm64",
        ("macos", _) => "osx-64",
        (os, arch) => anyhow::bail!("There is no download for {os} {arch}"),
    };
    let list = net::json_of(net::client().get(format!("https://ffbinaries.com/api/v1/version/{WANTED_VERSION}")), Duration::from_secs(30)).await?;
    let url = list.g("bin").g(system).opt(name).context("The download is not in the list")?.to_string();
    let file = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    let own = posix(&exe_dir());
    let folder = if is_writable_dir(&own) { own } else { cfg().config.clone() };
    let (zip_path, target) = (join(&folder, &format!("{name}.zip.part")), join(&folder, &file));
    info!("[BinaryManager] Downloading {url}");
    let response = net::client().get(&url).send().await.map_err(net::short)?;
    net::save(response, &zip_path, Duration::from_secs(60), |_| {}).await?;
    let unpacked = (|| -> Result<()> {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&zip_path)?)?;
        let mut entry = zip.by_name(&file)?;
        let temp = format!("{target}.new");
        std::io::copy(&mut entry, &mut std::fs::File::create(&temp)?)?;
        #[cfg(unix)]
        std::fs::set_permissions(&temp, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        std::fs::rename(&temp, &target)?;
        Ok(())
    })();
    files::remove(&zip_path);
    unpacked?;
    Ok(target)
}

pub async fn find_programs() {
    let mut found = vec![];
    for (name, variable) in [("ffmpeg", "FFMPEG_PATH"), ("ffprobe", "FFPROBE_PATH")] {
        let known = find(name, variable).await;
        let path = match known {
            Some((path, true)) => Some(path),
            // In a container the right one is there, or somebody has chosen another one
            Some((path, false)) if cfg().source == "docker" => Some(path),
            other => match download(name).await {
                Ok(path) => Some(path),
                Err(err) => {
                    warn!("[BinaryManager] Failed to download {name}: {err:#}");
                    other.map(|(path, _)| path)
                }
            },
        };
        match &path {
            Some(path) => info!("[BinaryManager] Found {name} at {path}"),
            None => error!("[BinaryManager] {name} was not found. Books can not be scanned or converted without it"),
        }
        found.push(path.unwrap_or_default());
    }
    ffmpeg::set_programs(found.remove(0), found.remove(0));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::obj;

    #[test]
    fn versions_of_ffmpeg() {
        for version in ["5.1", "5.1.2-static", "7.0.2-essentials_build-www.gyan.dev", "2023-02-13-git-2296078397", "10.0"] {
            assert!(is_new_enough(version), "{version}");
        }
        for version in ["5.0.1", "4.4", "N-92722-gf22fcd4483", ""] {
            assert!(!is_new_enough(version), "{version}");
        }
    }

    #[test]
    fn tags() {
        let item = obj(json!({ "media": { "title": "T=1", "subtitle": "S", "authors": [{ "name": "A" }, { "name": "B" }], "narrators": ["N"], "genres": ["X", "Y"], "series": [{ "name": "Se", "bookSeries": { "sequence": "2" } }] } }));
        let tags = tags_for_files(&item, 3);
        assert_eq!((tags.s("album"), tags.s("artist"), tags.s("genre"), tags.s("grouping"), tags.s("TRACKTOTAL")), ("T=1: S", "A, B", "X; Y", "Se #2", "3"));
        assert!(!tags.has("comment"));
        let text = tag_file(&json!({ "title": "a;b=c\\d" }), &[json!({ "start": 0, "end": 1.5, "title": "#1" })]);
        assert_eq!(text, ";FFMETADATA1\ntitle=a\\;b\\=c\\\\d\n\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=1500\ntitle=\\#1\n");
    }
}
