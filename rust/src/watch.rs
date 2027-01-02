//! Watches the folders of libraries and starts a scan for what has changed.
use crate::json::{Obj, J};
use crate::scan::{self, Update};
use crate::tasks::{self, Task};
use crate::util::{extname, is_same_or_sub_path, posix_str, AUDIO_TYPES};
use crate::{debug, error, files, info, libraries, p, settings, warn};
use crate::db::db;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

/// Changes are scanned when there was nothing new for this long
const QUIET: Duration = Duration::from_secs(10);
/// A file that is still written after this does not hold up the others
const PATIENCE: Duration = Duration::from_secs(600);

/// What a folder reports
#[derive(Debug, PartialEq)]
pub enum Seen {
    Added(String),
    Changed(String),
    Removed(String),
    /// Too much at once, so some changes are not known
    Overflow,
}

struct Watched {
    library_id: String,
    library_name: String,
    folder_id: String,
    path: String,
    /// None while the folder can not be reached
    running: Option<system::Watcher>,
}

struct Pending {
    update: Update,
    since: Instant,
    /// Size and time of the last look. None if the file does not have to be waited for.
    last: Option<(i64, i64)>,
    ready: bool,
}

#[derive(Default)]
struct State {
    watched: Vec<Watched>,
    pending: Vec<Pending>,
    paths: HashSet<String>,
    task: Option<Task>,
    last_event: Option<Instant>,
    /// Folders in which this program works, and when they can be watched again
    ignored: Vec<(String, Option<Instant>)>,
    downloading: HashSet<String>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);
static EVENTS: Mutex<Option<UnboundedSender<(String, Seen)>>> = Mutex::new(None);

/// A file that is not complete yet
pub fn is_pending(path: &str) -> bool {
    let state = STATE.lock();
    state.paths.contains(path) || state.downloading.contains(path)
}

/// Changes in this folder come from this program
pub fn ignore_dir(path: &str) {
    let path = posix_str(path).trim_end_matches('/').to_string();
    let mut state = STATE.lock();
    state.ignored.retain(|(p, _)| *p != path);
    state.ignored.push((path, None));
}

pub fn watch_dir_again(path: &str) {
    let path = posix_str(path).trim_end_matches('/').to_string();
    let mut state = STATE.lock();
    for (_, until) in state.ignored.iter_mut().filter(|(p, _)| *p == path) {
        // Reports come a little later
        *until = Some(Instant::now() + Duration::from_secs(5));
    }
}

pub fn set_downloading(path: &str, is_downloading: bool) {
    let mut state = STATE.lock();
    if is_downloading {
        state.downloading.insert(path.to_string());
    } else {
        state.downloading.remove(path);
    }
}

fn new_task(library_id: &str, library_name: &str) -> Task {
    let title = tasks::text(format!("Scanning file changes in \"{library_name}\""), "MessageTaskScanningFileChanges", &[library_name]);
    Task::start("watcher-scan", title, Value::Null, true, json!({ "libraryId": library_id, "libraryName": library_name }), None)
}

impl State {
    fn is_ignored(&mut self, path: &str) -> bool {
        self.ignored.retain(|(_, until)| until.is_none_or(|t| t > Instant::now()));
        self.ignored.iter().any(|(dir, _)| is_same_or_sub_path(dir, path))
    }

    fn add(&mut self, folder: (&str, &str, &str, &str), path: String, wait: bool) {
        let (library_id, library_name, folder_id, root) = folder;
        self.last_event = Some(Instant::now());
        if self.paths.contains(&path) || self.is_ignored(&path) {
            return;
        }
        let Some(rel) = path.strip_prefix(root.trim_end_matches('/')).map(|r| r.trim_start_matches('/').to_string()).filter(|r| !r.is_empty()) else { return };
        if let Some(why) = files::ignored(&rel) {
            return debug!("[Watcher] Ignoring {why} - \"{rel}\"");
        }
        debug!("[Watcher] Modified file in library \"{library_name}\" with relPath \"{rel}\"");
        if self.task.is_none() {
            self.task = Some(new_task(library_id, library_name));
        }
        self.paths.insert(path.clone());
        let update = Update { path, rel, folder_id: folder_id.into(), library_id: library_id.into() };
        self.pending.push(Pending { update, since: Instant::now(), last: wait.then_some((-1, -1)), ready: !wait });
    }
}

/// Files of the library at or below a path that is gone. The system reports only the folder.
fn known_files(path: &str) -> Vec<String> {
    let sql = "SELECT f.value->>'$.metadata.path' FROM libraryItems li, json_each(li.libraryFiles) f \
               WHERE (li.path = ?1 OR substr(li.path, 1, length(?1) + 1) = ?1 || '/' OR substr(?1, 1, length(li.path) + 1) = li.path || '/') AND substr(f.value->>'$.metadata.path', 1, length(?1) + 1) = ?1 || '/'";
    db().texts(sql, p![path]).unwrap_or_default()
}

fn take(folder_id: &str, seen: Seen) {
    let (library_id, library_name, root) = {
        let state = STATE.lock();
        let Some(w) = state.watched.iter().find(|w| w.folder_id == folder_id) else { return };
        (w.library_id.clone(), w.library_name.clone(), w.path.clone())
    };
    let folder = (library_id.as_str(), library_name.as_str(), folder_id, root.as_str());
    match seen {
        Seen::Added(path) => {
            let is_dir = std::fs::metadata(&path).is_ok_and(|m| m.is_dir());
            // A folder that was moved here is one report, without its files
            let paths: Vec<String> = if is_dir { files::list_all(&path).into_iter().map(|f| f.full).collect() } else { vec![path] };
            let mut state = STATE.lock();
            paths.into_iter().for_each(|path| state.add(folder, path, true));
        }
        Seen::Changed(path) => {
            let pending = STATE.lock().paths.contains(&path);
            let is_audio = AUDIO_TYPES.contains(&extname(&path).trim_start_matches('.').to_lowercase().as_str());
            if pending || (is_audio && files::is_file(&path)) {
                STATE.lock().add(folder, path, true);
            }
        }
        Seen::Removed(path) => {
            let below = known_files(&path);
            let paths = if below.is_empty() { vec![path] } else { below };
            let mut state = STATE.lock();
            paths.into_iter().for_each(|path| state.add(folder, path, false));
        }
        Seen::Overflow => {
            warn!("[Watcher] Too many changes at once in \"{root}\". The library \"{library_name}\" is scanned as a whole");
            crate::work::spawn(async move {
                tokio::time::sleep(QUIET * 3).await;
                scan::scan_library(&library_id, false).await;
            });
        }
    }
}

/// Somebody else tells that a file has changed (POST /api/watcher/update)
pub fn report(library_id: &str, path: &str, removed: bool) {
    let folder = STATE.lock().watched.iter().find(|w| w.library_id == library_id && is_same_or_sub_path(&w.path, path)).map(|w| w.folder_id.clone());
    match folder {
        Some(folder) => take(&folder, if removed { Seen::Removed(path.into()) } else { Seen::Added(path.into()) }),
        None => error!("[Watcher] No watched folder for \"{path}\""),
    }
}

/// Looks if files are complete. Returns what can be scanned now.
fn check() -> Option<(Vec<Update>, Task)> {
    let waiting: Vec<(String, (i64, i64))> = STATE.lock().pending.iter().filter(|p| !p.ready).filter_map(|p| Some((p.update.path.clone(), p.last?))).collect();
    for (path, last) in waiting {
        let now = files::stat(&path).map(|s| (s.size, s.mtime)).ok();
        let complete = now.is_none() || (now == Some(last) && system::is_complete(&path));
        let mut state = STATE.lock();
        if let Some(pending) = state.pending.iter_mut().find(|p| p.update.path == path) {
            pending.ready = complete;
            pending.last = now;
        }
    }
    let mut state = STATE.lock();
    if state.pending.is_empty() || state.last_event.is_some_and(|t| t.elapsed() < QUIET && state.pending.iter().all(|p| p.since.elapsed() < PATIENCE)) {
        return None;
    }
    let all_ready = state.pending.iter().all(|p| p.ready);
    if !all_ready && state.pending.iter().filter(|p| !p.ready).any(|p| p.since.elapsed() < PATIENCE) {
        return None;
    }
    let (ready, waiting): (Vec<Pending>, Vec<Pending>) = std::mem::take(&mut state.pending).into_iter().partition(|p| p.ready);
    state.pending = waiting;
    state.paths = state.pending.iter().map(|p| p.update.path.clone()).collect();
    if ready.is_empty() {
        return None;
    }
    // The task may have ended with the other files, while this one was still copied
    let task = state.task.take().unwrap_or_else(|| {
        let id = &ready[0].update.library_id;
        let name = state.watched.iter().find(|w| w.library_id == *id).map_or("", |w| w.library_name.as_str());
        new_task(id, name)
    });
    Some((ready.into_iter().map(|p| p.update).collect(), task))
}

/// Watches the folders that should be watched, and no others
pub fn restart() {
    let _turn = ONE_AT_A_TIME.lock();
    let Some(sender) = EVENTS.lock().clone() else { return };
    let off = settings::server().b("scannerDisableWatcher");
    let all: Vec<Obj> = if off { vec![] } else { libraries::all().unwrap_or_default() };
    let mut wanted = vec![];
    for library in all.iter().filter(|l| !l["settings"].b("disableWatcher")) {
        for folder in library.arr("folders") {
            wanted.push((library.str("id"), library.str("name"), folder.str("id"), posix_str(folder.s("path"))));
        }
    }
    let known: HashSet<String> = {
        let mut state = STATE.lock();
        state.watched.retain(|w| wanted.iter().any(|(library, _, folder, path)| *library == w.library_id && *folder == w.folder_id && *path == w.path));
        for w in state.watched.iter_mut() {
            w.library_name = wanted.iter().find(|(_, _, folder, _)| *folder == w.folder_id).map(|(_, name, _, _)| name.clone()).unwrap_or_default();
        }
        state.watched.iter().map(|w| w.folder_id.clone()).collect()
    };
    for (library_id, library_name, folder_id, path) in wanted.into_iter().filter(|(_, _, folder, _)| !known.contains(folder)) {
        STATE.lock().watched.push(Watched { library_id, library_name: library_name.clone(), folder_id: folder_id.clone(), path: path.clone(), running: None });
        // Without the lock, as a network drive that is gone can take long to say so
        let running = start_one(&folder_id, &path, &sender);
        if running.is_some() {
            info!("[Watcher] Watching \"{path}\" of \"{library_name}\"");
        } else {
            warn!("[Watcher] The folder \"{path}\" of \"{library_name}\" can not be reached. It is watched as soon as it is there");
        }
        if let Some(w) = STATE.lock().watched.iter_mut().find(|w| w.folder_id == folder_id) {
            w.running = running;
        }
    }
}

/// Held while watching begins or ends
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn start_one(folder_id: &str, path: &str, sender: &UnboundedSender<(String, Seen)>) -> Option<system::Watcher> {
    let (id, sender) = (folder_id.to_string(), sender.clone());
    system::Watcher::new(path, move |seen| drop(sender.send((id.clone(), seen)))).inspect_err(|err| debug!("[Watcher] {path}: {err}")).ok()
}

/// A drive can come and go. When it is back, the library is scanned.
fn look_after_folders() {
    let _turn = ONE_AT_A_TIME.lock();
    let Some(sender) = EVENTS.lock().clone() else { return };
    let mut back = vec![];
    // A network drive that is gone can take long to say so
    let paths: Vec<String> = STATE.lock().watched.iter().map(|w| w.path.clone()).collect();
    let reachable: HashSet<String> = paths.into_iter().filter(|p| files::exists(p)).collect();
    {
        let mut lost = vec![];
        let mut state = STATE.lock();
        for w in state.watched.iter_mut() {
            let there = reachable.contains(&w.path);
            if w.running.as_ref().is_some_and(|r| !there || r.has_stopped()) {
                warn!("[Watcher] The folder \"{}\" can not be reached any more", w.path);
                lost.push(w.running.take());
            } else if w.running.is_none() && there {
                w.running = start_one(&w.folder_id, &w.path, &sender);
                if w.running.is_some() {
                    info!("[Watcher] The folder \"{}\" is there again", w.path);
                    back.push(w.library_id.clone());
                }
            }
        }
        // They wait for their end, which needs no lock either
        drop(state);
        drop(lost);
    }
    back.sort();
    back.dedup();
    for id in back {
        crate::work::spawn(async move { scan::scan_library(&id, false).await });
    }
}

pub fn start() {
    let (sender, mut receiver) = unbounded_channel();
    *EVENTS.lock() = Some(sender);
    if settings::server().b("scannerDisableWatcher") {
        info!("[Server] Watcher is disabled");
    }
    restart();
    crate::work::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(3));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut minute = Instant::now();
        loop {
            tokio::select! {
                Some((folder, seen)) = receiver.recv() => tokio::task::block_in_place(|| take(&folder, seen)),
                _ = tick.tick() => {
                    if let Some((updates, task)) = tokio::task::block_in_place(check) {
                        crate::work::spawn(scan::files_changed(updates, task));
                    }
                    if minute.elapsed() > Duration::from_secs(60) {
                        minute = Instant::now();
                        tokio::task::block_in_place(look_after_folders);
                    }
                }
            }
        }
    });
}

pub fn close() {
    *EVENTS.lock() = None;
    STATE.lock().watched.clear();
}

/// Only used for paths of a library
#[cfg(any(windows, test))]
fn full(root: &str, rel: &str) -> String {
    posix_str(&crate::util::join(root, rel))
}

#[cfg(not(windows))]
mod system {
    use super::Seen;
    use crate::util::posix;
    use notify::event::{EventKind, ModifyKind, RenameMode};
    use notify::{RecursiveMode, Watcher as _};

    pub struct Watcher {
        _inner: notify::RecommendedWatcher,
    }

    impl Watcher {
        pub fn new(path: &str, send: impl Fn(Seen) + Send + 'static) -> anyhow::Result<Watcher> {
            let handler = move |event: notify::Result<notify::Event>| {
                let Ok(event) = event else { return send(Seen::Overflow) };
                if event.need_rescan() {
                    return send(Seen::Overflow);
                }
                let paths = || event.paths.iter().map(|p| posix(p));
                match event.kind {
                    EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(RenameMode::To)) => paths().for_each(|p| send(Seen::Added(p))),
                    EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(RenameMode::From)) => paths().for_each(|p| send(Seen::Removed(p))),
                    EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Any) => paths().for_each(|p| send(Seen::Changed(p))),
                    _ => {}
                }
            };
            let mut inner = notify::recommended_watcher(handler)?;
            inner.watch(std::path::Path::new(path), RecursiveMode::Recursive)?;
            Ok(Watcher { _inner: inner })
        }
        pub fn has_stopped(&self) -> bool {
            false
        }
    }

    pub fn is_complete(_path: &str) -> bool {
        true
    }
}

/// Windows is asked directly. Libraries for this do not tell when Windows has lost changes, which happens when many books are copied at once.
#[cfg(windows)]
mod system {
    use super::{full, Seen};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_NOTIFY_ENUM_DIR, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadDirectoryChangesW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects, INFINITE};
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

    /// The largest size that also works for folders on other computers
    const BUFFER: usize = 64 * 1024;

    pub struct Watcher {
        stop: isize,
        stopped: Arc<AtomicBool>,
    }

    impl Watcher {
        pub fn new(path: &str, send: impl Fn(Seen) + Send + 'static) -> anyhow::Result<Watcher> {
            let wide: Vec<u16> = std::ffi::OsStr::new(path).encode_wide().chain([0]).collect();
            // SAFETY: `wide` ends with a zero, and the other arguments are plain values.
            let dir = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    FILE_LIST_DIRECTORY,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                    std::ptr::null_mut(),
                )
            };
            anyhow::ensure!(dir != INVALID_HANDLE_VALUE, "{}", std::io::Error::last_os_error());
            // SAFETY: no pointers are kept by these calls.
            let stop = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) } as isize;
            let stopped = Arc::new(AtomicBool::new(false));
            let (flag, root, dir) = (stopped.clone(), path.to_string(), dir as isize);
            std::thread::Builder::new().name("watcher".into()).stack_size(256 * 1024).spawn(move || {
                // SAFETY: this thread owns both handles from here on.
                unsafe {
                    listen(dir as HANDLE, stop as HANDLE, &root, &send);
                    CloseHandle(dir as HANDLE);
                }
                flag.store(true, Ordering::Release);
            })?;
            Ok(Watcher { stop, stopped })
        }
        pub fn has_stopped(&self) -> bool {
            self.stopped.load(Ordering::Acquire)
        }
    }

    impl Drop for Watcher {
        fn drop(&mut self) {
            // SAFETY: the event exists until here. The thread only waits for it, and is woken before it is closed.
            unsafe {
                SetEvent(self.stop as HANDLE);
                while !self.stopped.load(Ordering::Acquire) {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                CloseHandle(self.stop as HANDLE);
            }
        }
    }

    /// SAFETY: `dir` has to be a folder that was opened for overlapped reading, `stop` an event.
    unsafe fn listen(dir: HANDLE, stop: HANDLE, root: &str, send: &dyn Fn(Seen)) {
        // The list has to begin at a multiple of four
        let mut buffer = vec![0u32; BUFFER / 4];
        let done = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
        let what = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE;
        loop {
            let mut overlapped: OVERLAPPED = std::mem::zeroed();
            overlapped.hEvent = done;
            let mut length = 0u32;
            if ReadDirectoryChangesW(dir, buffer.as_mut_ptr().cast(), BUFFER as u32, 1, what, std::ptr::null_mut(), &mut overlapped, None) == 0 {
                if GetLastError() == ERROR_NOTIFY_ENUM_DIR {
                    send(Seen::Overflow);
                    continue;
                }
                break;
            }
            let handles = [done, stop];
            if WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) != WAIT_OBJECT_0 {
                // The buffer is used by Windows until the request has ended
                CancelIoEx(dir, &overlapped);
                GetOverlappedResult(dir, &overlapped, &mut length, 1);
                break;
            }
            if GetOverlappedResult(dir, &overlapped, &mut length, 0) == 0 {
                if GetLastError() == ERROR_NOTIFY_ENUM_DIR {
                    send(Seen::Overflow);
                    continue;
                }
                break;
            }
            if length == 0 {
                send(Seen::Overflow);
                continue;
            }
            let bytes = std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), length as usize);
            for (action, name) in super::entries(bytes) {
                let path = full(root, &name);
                match action {
                    FILE_ACTION_ADDED | FILE_ACTION_RENAMED_NEW_NAME => send(Seen::Added(path)),
                    FILE_ACTION_REMOVED | FILE_ACTION_RENAMED_OLD_NAME => send(Seen::Removed(path)),
                    FILE_ACTION_MODIFIED => send(Seen::Changed(path)),
                    _ => {}
                }
            }
        }
        CloseHandle(done);
    }

    /// A file that another program still writes can not be opened for oneself
    pub fn is_complete(path: &str) -> bool {
        const SHARING_VIOLATION: i32 = 32;
        match std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE).open(path) {
            Ok(_) => true,
            Err(err) => err.raw_os_error() != Some(SHARING_VIOLATION),
        }
    }
}

/// The list that Windows makes: offset of the next entry, kind, length of the name in bytes, name
#[cfg(any(windows, test))]
fn entries(bytes: &[u8]) -> Vec<(u32, String)> {
    let number = |at: usize| bytes.get(at..at + 4).map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]));
    let mut out = vec![];
    let mut at = 0;
    while let (Some(next), Some(action), Some(length)) = (number(at), number(at + 4), number(at + 8)) {
        let Some(name) = bytes.get(at + 12..at + 12 + length as usize) else { break };
        let units: Vec<u16> = name.chunks_exact(2).map(|b| u16::from_ne_bytes([b[0], b[1]])).collect();
        out.push((action, String::from_utf16_lossy(&units)));
        if next == 0 {
            break;
        }
        at += next as usize;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_of_windows() {
        let mut bytes = vec![];
        for (next, action, name) in [(24u32, 1u32, "a\\b.m"), (0, 3, "ü")] {
            let name: Vec<u8> = name.encode_utf16().flat_map(u16::to_ne_bytes).collect();
            let start = bytes.len();
            [next, action, name.len() as u32].iter().for_each(|n| bytes.extend(n.to_ne_bytes()));
            bytes.extend(&name);
            if next > 0 {
                bytes.resize(start + next as usize, 0);
            }
        }
        assert_eq!(entries(&bytes), [(1, "a\\b.m".to_string()), (3, "ü".to_string())]);
        assert!(entries(&bytes[..10]).is_empty());
        assert_eq!(full("/lib", "x/y"), "/lib/x/y");
    }
}
