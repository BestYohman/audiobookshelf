//! Looks for new, changed and missing books in the folders of libraries.
use crate::cfg::{metadata_path, VERSION};
use crate::db::{db, list, marks, now};
use crate::files::{self, Found, Stat};
use crate::folders::{self, Group};
use crate::json::{obj, same, Obj, J};
use crate::tasks::{self, Task};
use crate::util::{self, basename, elapsed_pretty, file_type, format_of};
use crate::work::{self, WriteTurn, STEP};
use crate::{audio, book_scan, debug, error, info, libraries, library, p, podcast_scan, socket, upgrade, warn, watch};
use anyhow::{Context, Result};
use parking_lot::Mutex;
use rusqlite::types::Value as Sql;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;
use std::time::Duration;

#[derive(Default)]
struct Run {
    cancelled: bool,
    /// Somebody asked for a scan in the meantime. Files may have come that this one has passed already. True is a forced one.
    again: Option<bool>,
}

/// Libraries that are scanned or matched now
static RUNNING: LazyLock<Mutex<HashMap<String, Run>>> = LazyLock::new(Default::default);
static PAUSED: AtomicBool = AtomicBool::new(false);
/// Scans that were asked for while none may begin
static LATER: Mutex<Vec<(String, bool)>> = Mutex::new(vec![]);

pub fn cancel(library_id: &str) {
    if let Some(run) = RUNNING.lock().get_mut(library_id) {
        *run = Run { cancelled: true, again: None };
    }
}

pub fn cancel_all() {
    RUNNING.lock().values_mut().for_each(|run| *run = Run { cancelled: true, again: None });
}

pub fn is_cancelled(library_id: &str) -> bool {
    RUNNING.lock().get(library_id).is_some_and(|run| run.cancelled)
}

/// A library that is scanned or matched until this is dropped
pub struct Running(String);

impl Drop for Running {
    fn drop(&mut self) {
        let run = RUNNING.lock().remove(&self.0).unwrap_or_default();
        if let Some(force) = run.again {
            info!("[LibraryScanner] Library {} is scanned again, as somebody asked for it in the meantime", self.0);
            scan_later(self.0.clone(), force);
        }
    }
}

fn may_begin() -> bool {
    !work::is_stopping() && !PAUSED.load(Ordering::Relaxed)
}

/// Only one scan or match of a library at a time. Returns None if one is running.
pub fn begin(library_id: &str) -> Option<Running> {
    let mut running = RUNNING.lock();
    if running.contains_key(library_id) || !may_begin() {
        return None;
    }
    running.insert(library_id.to_string(), Run::default());
    Some(Running(library_id.to_string()))
}

fn scan_later(library_id: String, force: bool) {
    if work::is_stopping() {
        return;
    }
    if PAUSED.load(Ordering::Relaxed) {
        return LATER.lock().push((library_id, force));
    }
    work::spawn(async move { scan_library(&library_id, force).await });
}

/// No scan begins as long as this exists
pub struct Pause(());

impl Drop for Pause {
    fn drop(&mut self) {
        PAUSED.store(false, Ordering::Relaxed);
        let waiting = std::mem::take(&mut *LATER.lock());
        waiting.into_iter().for_each(|(id, force)| scan_later(id, force));
    }
}

/// Ends all scans. Returns None if one of them does not end in time.
pub async fn pause(patience: Duration) -> Option<Pause> {
    PAUSED.store(true, Ordering::Relaxed);
    let pause = Pause(());
    cancel_all();
    let start = std::time::Instant::now();
    while !RUNNING.lock().is_empty() {
        if start.elapsed() > patience {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Some(pause)
}

// Report of a scan

#[derive(Default)]
pub struct ScanLog {
    name: String,
    file: Option<std::io::BufWriter<std::fs::File>>,
    /// Authors and series that may have no books any more
    pub authors_removed: Vec<String>,
    pub series_removed: Vec<String>,
    /// Authors with another number of books than before
    pub authors_changed: HashSet<String>,
}

impl ScanLog {
    pub fn new(name: &str) -> ScanLog {
        ScanLog { name: name.into(), ..Default::default() }
    }

    fn of_library(name: &str) -> ScanLog {
        let path = metadata_path(&["logs", "scans", &format!("{}_{}.txt", chrono::Local::now().format("%Y-%m-%d"), uuid::Uuid::new_v4())]);
        let file = std::fs::create_dir_all(util::dirname(&path)).and_then(|_| std::fs::File::create(&path)).ok();
        ScanLog { file: file.map(std::io::BufWriter::new), ..ScanLog::new(name) }
    }

    fn add(&mut self, level: i64, name: &str, message: String) {
        debug!("[Scan] \"{}\": {message}", self.name);
        if let Some(file) = &mut self.file {
            let _ = writeln!(file, "{}", json!({ "timestamp": crate::db::iso(&now().into()), "message": message, "levelName": name, "level": level }));
        }
    }
    pub fn debug(&mut self, message: String) {
        self.add(1, "DEBUG", message);
    }
    pub fn info(&mut self, message: String) {
        self.add(2, "INFO", message);
    }
    pub fn warn(&mut self, message: String) {
        self.add(3, "WARN", message);
    }
    pub fn error(&mut self, message: String) {
        self.add(4, "ERROR", message);
    }
}

// What is on the drive

pub struct ScanFile {
    /// Relative to the item
    pub rel: String,
    pub path: String,
    pub stat: Stat,
}

/// An item as it is on the drive now
pub struct ScanItem {
    pub folder_id: String,
    pub library_id: String,
    pub podcast: bool,
    pub path: String,
    pub rel_path: String,
    pub is_file: bool,
    pub stat: Stat,
    /// Details from the names of the folders
    pub found: Obj,
    pub files: Vec<ScanFile>,
    /// Files that are written at the moment. They are looked at when they are complete.
    pending: Vec<String>,
}

pub fn kind_of(file: &Value) -> &'static str {
    file_type(&format_of(&format!("x{}", file.g("metadata").s("ext"))))
}

pub fn path_of(file: &Value) -> &str {
    file.g("metadata").s("path")
}

impl ScanItem {
    fn read(library: &Obj, folder: &Value, rel_path: &str, is_file: bool, files: Vec<(String, String)>) -> Option<ScanItem> {
        let path = util::join(folder.s("path"), rel_path);
        let stat = files::stat(&path).inspect_err(|err| warn!("[LibraryScanner] \"{path}\" can not be read: {err}")).ok()?;
        let podcast = libraries::is_podcast(library);
        let files = files.into_iter().filter_map(|(rel, path)| Some(ScanFile { stat: files::stat(&path).ok()?, rel, path })).collect();
        Some(ScanItem {
            folder_id: folder.str("id"), library_id: library.str("id"), podcast, found: folders::details(podcast, rel_path, is_file), path, rel_path: rel_path.into(), is_file, stat, files, pending: vec![],
        })
    }

    /// Entries for "libraryFiles"
    pub fn library_files(&self) -> Vec<Value> {
        let time = now();
        self.files
            .iter()
            .map(|f| {
                json!({
                    "ino": f.stat.ino,
                    "metadata": {
                        "filename": basename(&f.rel), "ext": util::extname(&f.rel), "path": f.path, "relPath": f.rel, "size": f.stat.size, "mtimeMs": f.stat.mtime, "ctimeMs": f.stat.ctime, "birthtimeMs": f.stat.birthtime
                    },
                    "isSupplementary": null, "addedAt": time, "updatedAt": time
                })
            })
            .collect()
    }

    fn size(&self) -> i64 {
        self.files.iter().map(|f| f.stat.size).sum()
    }

    /// A new row of `libraryItems`
    pub fn new_row(&self) -> Obj {
        obj(json!({
            "id": uuid::Uuid::new_v4().to_string(), "ino": self.stat.ino, "path": self.path, "relPath": self.rel_path, "mediaType": if self.podcast { "podcast" } else { "book" }, "isFile": self.is_file,
            "mtime": self.stat.mtime, "ctime": self.stat.ctime, "birthtime": self.stat.birthtime, "lastScan": now(), "lastScanVersion": VERSION, "libraryFiles": self.library_files(),
            "libraryId": self.library_id, "libraryFolderId": self.folder_id, "size": self.size(), "isMissing": false, "isInvalid": false, "extraData": {}
        }))
    }
}

/// All items in a folder of a library
fn scan_folder(library: &Obj, folder: &Value) -> Vec<ScanItem> {
    let root = util::posix_str(folder.s("path"));
    if !files::exists(&root) {
        error!("[scandir] Invalid folder path does not exist \"{root}\"");
        return vec![];
    }
    let found = files::list_all(&root);
    let groups = folders::group(libraries::is_podcast(library), &found, library["settings"].b("audiobooksOnly"), false);
    drop(found);
    if groups.is_empty() {
        error!("Root path has no media folders: {root}");
    }
    groups
        .into_iter()
        .filter_map(|group| {
            let base = if group.single { root.clone() } else { util::join(&root, &group.path) };
            let files = group.files.into_iter().map(|rel| (rel.clone(), util::join(&base, &rel))).collect();
            ScanItem::read(library, folder, &group.path, group.single, files)
        })
        .collect()
}

/// One item again. Files that are still copied are left out, apart from those that are known to be complete.
fn scan_path(library: &Obj, folder: &Value, path: &str, is_file: bool, complete: &[String]) -> Option<ScanItem> {
    let root = util::posix_str(folder.s("path"));
    let rel = path.strip_prefix(root.trim_end_matches('/')).unwrap_or(path).trim_start_matches('/').to_string();
    let files: Vec<(String, String)> = if is_file {
        vec![(rel.clone(), path.to_string())]
    } else {
        files::list_all(path).into_iter().map(|f| (f.path, f.full)).collect()
    };
    // Files with text are short, and without them the details would change
    let (pending, files): (Vec<_>, Vec<_>) =
        files.into_iter().partition(|(rel, full)| matches!(file_type(&format_of(rel)), "audio" | "ebook" | "image") && !complete.contains(full) && watch::is_pending(full));
    let mut item = ScanItem::read(library, folder, &rel, is_file, files)?;
    item.pending = pending.into_iter().map(|(_, full)| full).collect();
    for full in &item.pending {
        info!("[LibraryItemScanner] \"{full}\" is still written. It is scanned when it is complete");
    }
    Some(item)
}

// What has changed

#[derive(Default)]
pub struct Changes {
    pub any: bool,
    pub path: bool,
    pub removed: Vec<Value>,
    pub added: Vec<Value>,
    /// Before and after
    pub modified: Vec<(Value, Value)>,
}

impl Changes {
    fn files(&self) -> bool {
        !self.removed.is_empty() || !self.added.is_empty() || !self.modified.is_empty()
    }
    pub fn removed_of(&self, kind: &str) -> Vec<&Value> {
        self.removed.iter().filter(|f| kind_of(f) == kind).collect()
    }
    pub fn added_of(&self, kind: &str) -> Vec<Value> {
        self.added.iter().filter(|f| kind_of(f) == kind).cloned().collect()
    }
    pub fn modified_of(&self, kind: &str) -> Vec<&(Value, Value)> {
        self.modified.iter().filter(|(old, _)| kind_of(old) == kind).collect()
    }
}

/// Entries for sound that an item plays, next to the files that it has
pub struct Sound {
    pub removed: Vec<Value>,
    /// Their new versions
    pub modified: Vec<Value>,
    pub added: Vec<Value>,
}

impl Sound {
    /// What has changed, and what an earlier scan could not finish, because it was stopped or a file could not be read
    pub fn of(changes: &Changes, played: &[Value], files: &[Value]) -> Sound {
        let mut out = Sound {
            removed: changes.removed_of("audio").into_iter().cloned().collect(),
            modified: changes.modified_of("audio").into_iter().map(|(_, new)| new.clone()).collect(),
            added: changes.added_of("audio"),
        };
        let is_in = |list: &[Value], file: &Value| list.iter().any(|f| path_of(f) == path_of(file));
        let mut left: Vec<&Value> = files.iter().filter(|f| kind_of(f) == "audio").collect();
        for old in played {
            let at = left.iter().position(|f| path_of(f) == path_of(old)).or_else(|| left.iter().position(|f| f["ino"] == old["ino"]));
            let Some(at) = at else {
                if !is_in(&out.removed, old) && !files::exists(path_of(old)) {
                    out.removed.push(old.clone());
                }
                continue;
            };
            let new = left.remove(at);
            let (a, b) = (old.g("metadata"), new.g("metadata"));
            let is_same = path_of(old) == path_of(new) && old["ino"] == new["ino"] && ["size", "mtimeMs"].iter().all(|key| same(a.g(key), b.g(key)));
            if !is_same && !is_in(&out.modified, new) {
                out.modified.push(new.clone());
            }
        }
        let forgotten: Vec<Value> = left.into_iter().filter(|f| !is_in(&out.added, f) && !is_in(&out.modified, f)).cloned().collect();
        out.added.extend(forgotten);
        out
    }

    pub fn has_changed(&self) -> bool {
        !self.removed.is_empty() || !self.modified.is_empty() || !self.added.is_empty()
    }
}

/// If an earlier scan did not finish this item, and it can be done now
async fn has_forgotten(row: &Obj, item: &ScanItem) -> Result<bool> {
    let select = |file: &str| format!("SELECT {file}->>'$.ino' AS ino, {file}->>'$.metadata.path' AS path, {file}->>'$.metadata.size' AS size, {file}->>'$.metadata.mtimeMs' AS time");
    let sql = if item.podcast { format!("{} FROM podcastEpisodes e WHERE e.podcastId = ?", select("e.audioFile")) } else { format!("{} FROM books b, json_each(b.audioFiles) a WHERE b.id = ?", select("a.value")) };
    let played: Vec<Value> = db().all(&sql, p![row.s("mediaId")])?.into_iter().map(|f| json!({ "ino": f["ino"], "metadata": { "path": f["path"], "size": f["size"], "mtimeMs": f["time"] } })).collect();
    let sound = Sound::of(&Changes::default(), &played, row.arr("libraryFiles"));
    if !sound.has_changed() {
        return Ok(false);
    }
    // A file that can still not be read does not change anything
    let unknown = [sound.modified, sound.added].concat();
    Ok(!sound.removed.is_empty() || !audio::examine_all(!item.podcast, &unknown, &item.found).await.is_empty())
}

/// Compares a row with the drive, and saves what is different. The row has the new values afterwards.
fn compare(row: &mut Obj, item: &ScanItem, log: &mut ScanLog) -> Result<Changes> {
    let mut out = Changes::default();
    let mut changes = Obj::new();
    let name = row.str("relPath");
    let wanted = json!({
        "libraryFolderId": item.folder_id, "ino": item.stat.ino, "path": item.path, "relPath": item.rel_path, "isFile": item.is_file, "mtime": item.stat.mtime, "birthtime": item.stat.birthtime,
        "ctime": item.stat.ctime, "isMissing": false
    });
    for (key, value) in wanted.as_object().into_iter().flatten() {
        if !same(row.g(key), value) && !(key == "isMissing" && !row.b(key)) {
            log.debug(format!("Library item \"{name}\" key \"{key}\" changed from {} to {value}", row.g(key)));
            changes.insert(key.clone(), value.clone());
            out.path |= key == "path" || key == "relPath";
        }
    }
    let mut left = item.library_files();
    let mut kept: Vec<Value> = vec![];
    for old in row.arr("libraryFiles") {
        let at = left.iter().position(|f| path_of(f) == path_of(old)).or_else(|| left.iter().position(|f| f["ino"] == old["ino"]));
        if at.is_none() && item.pending.iter().any(|path| path == path_of(old)) {
            // It stays as it is until the new version can be read
            kept.push(old.clone());
            continue;
        }
        let Some(at) = at else {
            log.info(format!("Library file \"{}\" was removed from library item \"{name}\"", path_of(old)));
            out.removed.push(old.clone());
            continue;
        };
        let new = left.remove(at);
        let mut file = old.clone();
        let mut changed = file["ino"] != new["ino"];
        file["ino"] = new["ino"].clone();
        for (key, value) in new["metadata"].as_object().into_iter().flatten() {
            if !same(file["metadata"].g(key), value) {
                log.debug(format!("Library file \"{}\" key \"{key}\" changed from {} to {value}", path_of(old), file["metadata"].g(key)));
                file["metadata"][key] = value.clone();
                changed = true;
            }
        }
        if changed {
            file["updatedAt"] = now().into();
            out.modified.push((old.clone(), file.clone()));
        }
        kept.push(file);
    }
    for mut file in left {
        log.info(format!("New library file found with path \"{}\" for library item \"{name}\"", path_of(&file)));
        if kind_of(&file) == "ebook" {
            file["isSupplementary"] = true.into();
        }
        kept.push(file.clone());
        out.added.push(file);
    }
    out.any = !changes.is_empty() || out.files();
    if out.any {
        changes.insert("size".into(), kept.iter().map(|f| f["metadata"].i("size")).sum::<i64>().into());
        if out.files() {
            changes.insert("libraryFiles".into(), kept.into());
        }
        changes.insert("lastScan".into(), now().into());
        changes.insert("lastScanVersion".into(), VERSION.into());
        db().update("libraryItems", row.s("id"), changes.clone())?;
        row.extend(changes);
    }
    Ok(out)
}

async fn rescan(row: &Obj, item: &ScanItem, changes: &Changes, settings: &Value, log: &mut ScanLog) -> Result<bool> {
    if item.podcast {
        podcast_scan::rescan(row, item, changes, log).await
    } else {
        book_scan::rescan(row, item, changes, settings, log).await
    }
}

/// Adds an item. Returns its id, or None if there is nothing to play or to read in it.
async fn add_item(item: &ScanItem, settings: &Value, log: &mut ScanLog) -> Result<Option<String>> {
    // The watcher may have been faster
    if db().count("SELECT COUNT(*) FROM libraryItems WHERE path = ? AND libraryId = ?", p![&item.path, &item.library_id])? > 0 {
        return Ok(None);
    }
    let id = if item.podcast { podcast_scan::add(item, log).await? } else { book_scan::add(item, settings, log).await? };
    if let Some(id) = &id {
        log.info(format!("Created new library item \"{}\" with id \"{id}\"", item.rel_path));
    }
    Ok(id)
}

// Authors and series after a scan

pub fn announce_new_people(library_id: &str, log: &mut ScanLog) -> Result<()> {
    let mut authors = vec![];
    for id in log.authors_changed.drain() {
        if db().exists("authors", &id)? {
            let count = db().count("SELECT COUNT(*) FROM bookAuthors WHERE authorId = ?", p![&id])?;
            authors.push(json!({ "id": id, "numBooks": count }));
        }
    }
    if !authors.is_empty() {
        socket::emit_library("authors_num_books_updated", json!({ "libraryId": library_id, "authors": authors }), library_id);
    }
    crate::items::remove_empty_authors(&std::mem::take(&mut log.authors_removed))?;
    crate::items::remove_empty_series(&std::mem::take(&mut log.series_removed))
}

/// Sends changed items to open pages, ten at a time
#[derive(Default)]
struct Outbox(Vec<String>);

impl Outbox {
    fn add(&mut self, event: &str, id: &str) -> Result<()> {
        self.0.push(id.to_string());
        if self.0.len() >= 10 { self.send(event) } else { Ok(()) }
    }
    fn send(&mut self, event: &str) -> Result<()> {
        let ids = std::mem::take(&mut self.0);
        if !ids.is_empty() && socket::anybody() {
            socket::emit_items(event, &library::load_items_by_id(&ids)?);
        }
        Ok(())
    }
}

// Numbers of files can come twice on different drives, and after a file was deleted. Then the date of creation is different.

fn same_birth(a: i64, b: i64) -> bool {
    a == 0 || b == 0 || (a - b).abs() < 1000
}

struct Moved {
    /// Number of an item or of a file in it => items that are not in the database yet
    by_item: HashMap<String, Vec<usize>>,
    by_file: HashMap<String, Vec<usize>>,
}

impl Moved {
    fn new(items: &[ScanItem]) -> Moved {
        let mut out = Moved { by_item: HashMap::new(), by_file: HashMap::new() };
        for (i, item) in items.iter().enumerate() {
            out.by_item.entry(item.stat.ino.clone()).or_default().push(i);
            for file in &item.files {
                out.by_file.entry(file.stat.ino.clone()).or_default().push(i);
            }
        }
        out
    }

    /// The item of this row under another path
    fn find(&self, row: &Obj, items: &[ScanItem], taken: &[bool], drives: &HashMap<String, u64>) -> Option<usize> {
        let folder = row.s("libraryFolderId");
        let same_drive = |i: usize| items[i].folder_id == folder || (drives.contains_key(folder) && drives.get(&items[i].folder_id) == drives.get(folder));
        let free = |i: &usize| !taken[*i] && same_drive(*i);
        let (ino, birth) = (row.s("ino"), row.i("birthtime"));
        let candidates = |map: &HashMap<String, Vec<usize>>, ino: &str| map.get(ino).cloned().unwrap_or_default();
        // The same folder or file
        if let Some(i) = candidates(&self.by_item, ino).into_iter().filter(free).find(|i| same_birth(items[*i].stat.birthtime, birth)) {
            return Some(i);
        }
        // A folder before, now one of its files alone
        let files = row.arr("libraryFiles");
        for file in files {
            let born = file.g("metadata").i("birthtimeMs");
            let found = candidates(&self.by_item, file.s("ino")).into_iter().filter(free).find(|i| items[*i].is_file && same_birth(items[*i].stat.birthtime, born));
            if found.is_some() {
                return found;
            }
        }
        // A file before, now in a folder
        if row.b("isFile") {
            return candidates(&self.by_file, ino).into_iter().filter(free).find(|i| items[*i].files.iter().any(|f| f.stat.ino == ino && same_birth(f.stat.birthtime, birth)));
        }
        None
    }
}

fn drives_of(library: &Obj) -> HashMap<String, u64> {
    library.arr("folders").iter().filter_map(|f| Some((f.str("id"), files::stat(f.s("path")).ok()?.dev))).collect()
}

// A whole library

#[derive(Default)]
struct Results {
    added: i64,
    updated: i64,
    missing: i64,
}

impl Results {
    fn text(&self) -> String {
        let parts: Vec<String> = [(self.added, "added"), (self.updated, "updated"), (self.missing, "missing")].iter().filter(|(n, _)| *n > 0).map(|(n, what)| format!("{n} {what}")).collect();
        if parts.is_empty() { "No changes needed".into() } else { parts.join(", ") }
    }
}

pub async fn scan_library(library_id: &str, force: bool) {
    let library = match libraries::get(library_id) {
        Ok(Some(library)) => library,
        Ok(None) => return,
        Err(err) => return error!("[LibraryScanner] {err:#}"),
    };
    let name = library.s("name");
    if library.arr("folders").is_empty() {
        return warn!("[LibraryScanner] Library has no folders to scan \"{name}\"");
    }
    let Some(running) = begin(library_id) else {
        info!("[LibraryScanner] Library \"{name}\" is busy, so it is scanned after that");
        if let Some(run) = RUNNING.lock().get_mut(library_id) {
            run.again = Some(force || run.again.unwrap_or(false));
            return;
        }
        return scan_later(library_id.to_string(), force);
    };
    let precedence = library["settings"].g("metadataPrecedence").clone();
    let is_book = !libraries::is_podcast(&library);
    let last = library.g("extraData").g("lastScanMetadataPrecedence");
    let force = force || (is_book && *last != precedence);
    if is_book && *last != precedence {
        info!("[LibraryScanner] Library metadata precedence changed since last scan");
    }
    let data = json!({ "libraryId": library_id, "libraryName": name, "libraryMediaType": library["mediaType"] });
    let mut task = Task::start("library-scan", tasks::text(format!("Scanning \"{name}\" library"), "MessageTaskScanningLibrary", &[name]), Value::Null, true, data, None);
    info!("[LibraryScanner] Starting{} library scan for {name}", if force { " (forced)" } else { "" });

    let mut log = ScanLog::of_library(name);
    let mut results = Results::default();
    let outcome = run_scan(&library, force, &mut results, &mut log).await;
    let elapsed = now() - task.started_at();
    let text = format!("{} ({})", results.text(), elapsed_pretty(elapsed as f64 / 1000.0));
    task.set("scanResults", json!({ "added": results.added, "updated": results.updated, "missing": results.missing, "elapsed": elapsed, "text": text }));
    log.info(format!("Scan of \"{name}\" ended: {text}"));
    crate::memory::give_back();
    match outcome {
        Ok(true) => {
            info!("[LibraryScanner] Library scan of \"{name}\" completed | {text}");
            let mut changes = obj(json!({ "lastScan": now(), "lastScanVersion": VERSION }));
            if is_book {
                let mut extra = obj(library.g("extraData").clone());
                extra.insert("lastScanMetadataPrecedence".into(), precedence);
                changes.insert("extraData".into(), extra.into());
            }
            if let Err(err) = db().update("libraries", library_id, changes) {
                error!("[LibraryScanner] {err:#}");
            }
            task.finish(None);
        }
        Ok(false) => {
            info!("[LibraryScanner] Library scan of \"{name}\" canceled | {text}");
            task.finish(Some(tasks::text("Task canceled by user", "MessageTaskCanceledByUser", &[])));
        }
        Err(err) => {
            error!("[LibraryScanner] Library scan of \"{name}\" failed | {text}: {err:#}");
            task.fail(tasks::general_failure());
        }
    }
    drop(running);
}

/// Returns false if the scan was stopped
async fn run_scan(library: &Obj, force: bool, results: &mut Results, log: &mut ScanLog) -> Result<bool> {
    let id = library.s("id");
    let settings = &library["settings"];
    let items: Vec<ScanItem> = tokio::task::block_in_place(|| {
        library.arr("folders").iter().flat_map(|folder| {
            let found = scan_folder(library, folder);
            log.info(format!("{} item data found in folder \"{}\"", found.len(), folder.s("path")));
            found
        }).collect()
    });
    let mut taken = vec![false; items.len()];
    let by_path: HashMap<&str, usize> = items.iter().enumerate().map(|(i, item)| (item.path.as_str(), i)).collect();
    let moved = Moved::new(&items);
    let drives = drives_of(library);
    let mut outbox = Outbox::default();

    for row_id in db().texts("SELECT id FROM libraryItems WHERE libraryId = ?", p![id])? {
        if is_cancelled(id) {
            return Ok(false);
        }
        let _turn = STEP.lock().await;
        let Some(mut row) = db().get("libraryItems", &row_id)? else { continue };
        let at = by_path.get(row.s("path")).copied().filter(|i| !taken[*i]).or_else(|| {
            let found = moved.find(&row, &items, &taken, &drives)?;
            log.info(format!("Library item with path \"{}\" was not found, but its number \"{}\" was found at path \"{}\"", row.s("path"), row.s("ino"), items[found].path));
            Some(found)
        });
        let Some(at) = at else {
            if library::is_podcast(&row) && files::exists(row.s("path")) {
                log.info(format!("Library item \"{}\" folder exists but has no episodes", row.s("relPath")));
                continue;
            }
            log.warn(format!("Library Item \"{}\" (inode: {}) is missing", row.s("path"), row.s("ino")));
            results.missing += 1;
            if !row.b("isMissing") {
                db().update("libraryItems", &row_id, obj(json!({ "isMissing": true, "lastScan": now(), "lastScanVersion": VERSION })))?;
                outbox.add("items_updated", &row_id)?;
            }
            continue;
        };
        taken[at] = true;
        let changes = compare(&mut row, &items[at], log)?;
        let mut updated = changes.any;
        if force || changes.files() || changes.path || has_forgotten(&row, &items[at]).await? {
            let different = rescan(&row, &items[at], &changes, settings, log).await.with_context(|| format!("while scanning \"{}\"", row.s("path")))?;
            updated = !force || different;
        }
        if updated {
            results.updated += 1;
            outbox.add("items_updated", &row_id)?;
        }
    }
    outbox.send("items_updated")?;

    for (item, _) in items.iter().zip(&taken).filter(|(_, taken)| !**taken) {
        if is_cancelled(id) {
            return Ok(false);
        }
        let _turn = STEP.lock().await;
        if let Some(new) = add_item(item, settings, log).await.with_context(|| format!("while scanning \"{}\"", item.path))? {
            results.added += 1;
            outbox.add("items_added", &new)?;
        }
    }
    outbox.send("items_added")?;
    drop((by_path, moved));
    drop(items);
    results.updated += upgrade::relink_missing(library, log).await?;
    announce_new_people(id, log)?;
    Ok(true)
}

// One item

/// Where an item is now, if it was moved
pub struct NewPlace {
    pub path: String,
    pub folder_id: String,
    pub is_file: bool,
}

/// Returns "UPDATED", "UPTODATE" or "NOTHING"
pub async fn scan_item(id: &str, place: Option<NewPlace>) -> Result<&'static str> {
    let _turn = STEP.lock().await;
    scan_item_now(id, place, &[]).await
}

/// Right after this program has written a file of an item, still in the same turn. It had the path `old` before.
pub async fn scan_written(_turn: &WriteTurn, id: &str, old: &str, path: &str) -> Result<()> {
    let Some(row) = db().get("libraryItems", id)? else { return Ok(()) };
    // A book without a folder of its own
    let is_moved = row.b("isFile") && old != path && row.s("path") == old;
    let place = is_moved.then(|| NewPlace { path: path.to_string(), folder_id: row.str("libraryFolderId"), is_file: true });
    scan_item_now(id, place, &[path.to_string()]).await.map(drop)
}

async fn scan_item_now(id: &str, place: Option<NewPlace>, complete: &[String]) -> Result<&'static str> {
    let Some(mut row) = db().get("libraryItems", id)? else { return Ok("NOTHING") };
    let Some(library) = libraries::get(row.s("libraryId"))? else { return Ok("NOTHING") };
    let (path, folder_id, is_file) = match place {
        Some(place) => (place.path, place.folder_id, place.is_file),
        None => (row.str("path"), row.str("libraryFolderId"), row.b("isFile")),
    };
    let Some(folder) = library.arr("folders").iter().find(|f| f.s("id") == folder_id) else {
        error!("[LibraryItemScanner] Folder not found for library item \"{id}\"");
        return Ok("NOTHING");
    };
    let Some(item) = scan_path(&library, folder, &util::posix_str(&path), is_file, complete) else { return Ok("NOTHING") };
    let mut log = ScanLog::new(&item.rel_path);
    let changes = compare(&mut row, &item, &mut log)?;
    let different = rescan(&row, &item, &changes, &library["settings"], &mut log).await?;
    if !changes.any && !different {
        return Ok("UPTODATE");
    }
    socket::emit_item_id("item_updated", id);
    announce_new_people(library.s("id"), &mut log)?;
    Ok("UPDATED")
}

// Changes that the watcher has seen

#[derive(Clone, Debug)]
pub struct Update {
    pub path: String,
    pub rel: String,
    pub folder_id: String,
    pub library_id: String,
}

pub async fn files_changed(updates: Vec<Update>, mut task: Task) {
    // In turn, if there are more
    static QUEUE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _queue = QUEUE.lock().await;
    let mut results = Results::default();
    if let Err(err) = scan_updates(updates, &mut results).await {
        error!("[LibraryScanner] Failed to scan file changes: {err:#}");
        return task.fail(tasks::general_failure());
    }
    let elapsed = now() - task.started_at();
    task.set("scanResults", json!({ "added": results.added, "updated": results.updated, "removed": results.missing, "text": results.text(), "elapsed": elapsed }));
    task.finish(None);
}

async fn scan_updates(updates: Vec<Update>, results: &mut Results) -> Result<()> {
    let mut by_folder: HashMap<(String, String), Vec<Found>> = HashMap::new();
    for update in updates {
        by_folder.entry((update.library_id, update.folder_id)).or_default().push(Found::of_update(&update.path, &update.rel));
    }
    let mut scanned: HashMap<String, Obj> = HashMap::new();
    for ((library_id, folder_id), found) in by_folder {
        let Some(library) = libraries::get(&library_id)? else { continue };
        let Some(folder) = library.arr("folders").iter().find(|f| f.s("id") == folder_id) else { continue };
        let groups = folders::group(libraries::is_podcast(&library), &found, library["settings"].b("audiobooksOnly"), true);
        if groups.is_empty() {
            info!("[LibraryScanner] No important changes to scan for in folder \"{}\"", folder.s("path"));
            continue;
        }
        for group in groups {
            let _turn = STEP.lock().await;
            scan_group(&library, folder, group, results).await?;
        }
        scanned.insert(library_id, library);
    }
    for library in scanned.values() {
        let mut log = ScanLog::new(library.s("name"));
        let linked = upgrade::relink_missing(library, &mut log).await?;
        if linked > 0 {
            announce_new_people(library.s("id"), &mut log)?;
            results.updated += linked;
            results.added = (results.added - linked).max(0);
        }
    }
    Ok(())
}

fn below(path: &str) -> Result<Option<String>> {
    // "_" and "%" are special for LIKE, so the start of the text is compared
    Ok(db().texts("SELECT path FROM libraryItems WHERE substr(path, 1, ?) = ? LIMIT 1", p![path.chars().count() as i64 + 1, format!("{path}/")])?.pop())
}

async fn scan_group(library: &Obj, folder: &Value, mut group: Group, results: &mut Results) -> Result<()> {
    let root = util::posix_str(folder.s("path"));
    // A file directly in the folder of an author, which has books in folders below
    if !group.single {
        let nested: Vec<String> = group.files.iter().filter(|f| f.contains('/')).cloned().collect();
        if let Some(first) = nested.first().and_then(|f| f.split('/').next()) {
            let deeper = format!("{}/{first}", group.path);
            if let Some(child) = below(&util::join(&root, &group.path))? {
                if below(&util::join(&root, &deeper))?.is_none() {
                    warn!("[LibraryScanner] Some files were modified in a parent directory of a library item \"{child}\" - ignoring");
                    group = Group { path: deeper, files: nested.iter().filter_map(|f| f.split_once('/')).map(|(_, rest)| rest.to_string()).collect(), single: false };
                }
            }
        }
    }
    let path = util::join(&root, &group.path);
    let library_id = library.s("id");
    let parents: Vec<String> = (1..=group.path.split('/').count()).map(|n| util::join(&root, &group.path.split('/').take(n).collect::<Vec<_>>().join("/"))).collect();
    let mut params = p![library_id];
    params.extend(list(&parents));
    let known = db().one(&format!("SELECT id, path, title FROM libraryItems WHERE libraryId = ? AND path IN ({}) LIMIT 1", marks(parents.len())), params)?;
    let mut place = None;
    let known = match known {
        Some(known) => Some(known),
        None => {
            let found = find_moved(library, folder, &path, &group)?;
            if found.is_some() {
                place = Some(NewPlace { path: path.clone(), folder_id: folder.str("id"), is_file: group.single });
            }
            found
        }
    };
    if let Some(known) = known {
        let id = known.s("id");
        if place.is_none() && known.s("path") == path && !files::exists(&path) {
            info!("[LibraryScanner] Scanning file update group and library item was deleted \"{}\" - marking as missing", known.s("title"));
            db().update("libraryItems", id, obj(json!({ "isMissing": true })))?;
            socket::emit_item_id("item_updated", id);
            results.missing += 1;
            return Ok(());
        }
        if scan_item_now(id, place, &[]).await.with_context(|| format!("while scanning \"{path}\""))? == "UPDATED" {
            results.updated += 1;
        }
        return Ok(());
    }
    if library["settings"].b("audiobooksOnly") && !group.files.iter().any(|f| folders::is_audio(f)) {
        debug!("[LibraryScanner] Folder update for relative path \"{}\" has no audio files", group.path);
        return Ok(());
    }
    if !files::exists(&path) {
        info!("[LibraryScanner] File update group \"{}\" does not exist - ignoring", group.path);
        return Ok(());
    }
    if let Some(child) = below(&path)? {
        warn!("[LibraryScanner] Files were modified in a parent directory of a library item \"{child}\" - ignoring");
        return Ok(());
    }
    let Some(item) = scan_path(library, folder, &path, group.single, &[]).filter(|i| !i.files.is_empty()) else { return Ok(()) };
    let mut log = ScanLog::new(&item.rel_path);
    if let Some(id) = add_item(&item, &library["settings"], &mut log).await.with_context(|| format!("while scanning \"{path}\""))? {
        socket::emit_item_id("item_added", &id);
        results.added += 1;
    }
    announce_new_people(library_id, &mut log)
}

/// An item of the library that was moved or renamed to this path
fn find_moved(library: &Obj, folder: &Value, path: &str, group: &Group) -> Result<Option<Obj>> {
    let Ok(stat) = files::stat(path) else { return Ok(None) };
    let drives = drives_of(library);
    let folder_id = folder.s("id");
    let same_drive: Vec<String> = library.arr("folders").iter().map(|f| f.str("id")).filter(|id| id == folder_id || (drives.contains_key(id) && drives.get(id) == drives.get(folder_id))).collect();
    let select = |filter: &str, more: Vec<Sql>| {
        let mut params = p![library.s("id")];
        params.extend(list(&same_drive));
        params.extend(more);
        db().all(&format!("SELECT li.id, li.path, li.title, li.ino, li.birthtime FROM libraryItems li WHERE li.libraryId = ? AND li.libraryFolderId IN ({}) AND {filter}", marks(same_drive.len())), params)
    };
    if let Some(found) = select("li.ino = ?", p![&stat.ino])?.into_iter().find(|r| same_birth(r.i("birthtime"), stat.birthtime)) {
        return Ok(Some(found));
    }
    if group.single {
        let filter = "EXISTS (SELECT 1 FROM json_each(li.libraryFiles) f WHERE f.value->>'$.ino' = ? AND (coalesce(f.value->>'$.metadata.birthtimeMs', 0) = 0 OR abs(f.value->>'$.metadata.birthtimeMs' - ?) < 1000))";
        return Ok(select(filter, p![&stat.ino, stat.birthtime])?.into_iter().next());
    }
    for file in &group.files {
        let Ok(stat) = files::stat(&util::join(path, file)) else { continue };
        if let Some(found) = select("li.isFile = 1 AND li.ino = ?", p![&stat.ino])?.into_iter().find(|r| same_birth(r.i("birthtime"), stat.birthtime)) {
            return Ok(Some(found));
        }
    }
    Ok(None)
}
