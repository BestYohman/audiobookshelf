//! Files on the drives: dates and numbers, lists of folders, downloads as zip, uploads.
use crate::db::now;
use crate::http::{Fail, Req};
use crate::json::J;
use crate::util::{self, basename, dirname, extname};
use crate::zip_out::ZipOut;
use crate::{debug, error, warn};
use anyhow::{Context, Result};
use axum::body::Body;
use bytes::Bytes;
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use tokio::io::AsyncWriteExt;

/// What is known about a file without reading it. Times are milliseconds.
#[derive(Clone, Debug, PartialEq)]
pub struct Stat {
    /// Number of the file on its drive. It stays when a file is renamed.
    pub ino: String,
    /// Number of the drive
    pub dev: u64,
    pub size: i64,
    pub mtime: i64,
    pub ctime: i64,
    pub birthtime: i64,
    pub is_dir: bool,
}

#[cfg(unix)]
pub fn stat(path: &str) -> std::io::Result<Stat> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path)?;
    let ms = |s: i64, ns: i64| s * 1000 + ns / 1_000_000;
    let ctime = ms(meta.ctime(), meta.ctime_nsec());
    let birthtime = meta.created().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(ctime, |d| d.as_millis() as i64);
    Ok(Stat { ino: meta.ino().to_string(), dev: meta.dev(), size: meta.len() as i64, mtime: ms(meta.mtime(), meta.mtime_nsec()), ctime, birthtime, is_dir: meta.is_dir() })
}

#[cfg(windows)]
pub fn stat(path: &str) -> std::io::Result<Stat> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::*;
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    // SAFETY: both calls only write into the structures that are given to them, and the handle is open
    let (info, basic) = unsafe {
        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        let mut basic: FILE_BASIC_INFO = std::mem::zeroed();
        let handle = file.as_raw_handle() as _;
        let size = std::mem::size_of::<FILE_BASIC_INFO>() as u32;
        if GetFileInformationByHandle(handle, &mut info) == 0 || GetFileInformationByHandleEx(handle, FileBasicInfo, (&mut basic as *mut FILE_BASIC_INFO).cast(), size) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        (info, basic)
    };
    // 100 nanoseconds since 1601
    let ms = |ticks: i64| (ticks - 116_444_736_000_000_000) / 10_000;
    Ok(Stat {
        ino: ((info.nFileIndexHigh as u64) << 32 | info.nFileIndexLow as u64).to_string(),
        dev: info.dwVolumeSerialNumber as u64,
        size: ((info.nFileSizeHigh as i64) << 32) | info.nFileSizeLow as i64,
        mtime: ms(basic.LastWriteTime),
        ctime: ms(basic.ChangeTime),
        birthtime: ms(basic.CreationTime),
        is_dir: info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0,
    })
}

pub fn exists(path: &str) -> bool {
    !path.is_empty() && Path::new(path).exists()
}

pub fn is_file(path: &str) -> bool {
    Path::new(path).is_file()
}

/// A file or a folder with everything in it. Returns if it is gone.
pub fn remove(path: &str) -> bool {
    let result = if Path::new(path).is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
    match result {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => {
            error!("[fileUtils] Failed remove file \"{path}\": {err}");
            false
        }
    }
}

/// The entry of "libraryFiles" for a file
pub fn library_file(path: &str, rel_path: &str) -> Result<Value> {
    let s = stat(path).with_context(|| format!("Failed to read {path}"))?;
    Ok(json!({
        "ino": s.ino,
        "metadata": {
            "filename": basename(rel_path), "ext": extname(rel_path), "path": util::posix_str(path), "relPath": util::posix_str(rel_path), "size": s.size, "mtimeMs": s.mtime,
            "ctimeMs": s.ctime, "birthtimeMs": s.birthtime
        },
        "isSupplementary": null, "addedAt": now(), "updatedAt": now()
    }))
}

// Lists

/// A file somewhere in a folder. Paths have forward slashes.
#[derive(Clone, Debug)]
pub struct Found {
    /// Relative to the folder that was listed
    pub path: String,
    pub full: String,
    /// Number of folders above it
    pub deep: usize,
}

impl Found {
    /// The folder, relative, or empty
    pub fn dir(&self) -> &str {
        self.path.rfind('/').map_or("", |i| &self.path[..i])
    }
    pub fn of_update(full: &str, rel: &str) -> Found {
        let path = rel.trim_start_matches('/').to_string();
        Found { deep: path.matches('/').count(), path, full: full.to_string() }
    }
}

/// Why a file is not looked at, if so
pub fn ignored(rel_path: &str) -> Option<String> {
    if basename(rel_path).starts_with('.') {
        return Some("dotfile".into());
    }
    if rel_path.split('/').any(|p| p.starts_with('.')) {
        return Some("dotpath".into());
    }
    if rel_path.contains("@eaDir") {
        return Some("@eaDir directory".into());
    }
    let ext = extname(rel_path).to_lowercase();
    [".part", ".tmp", ".crdownload", ".download", ".bak", ".old", ".temp", ".tempfile", ".tempfile~"].contains(&ext.as_str()).then(|| format!("{ext} file"))
}

/// All files below a folder, the highest first. A folder with a file ".ignore" is left out.
pub fn list_all(folder: &str) -> Vec<Found> {
    let mut out = vec![];
    walk(folder.trim_end_matches('/'), "", 0, &mut out);
    out.sort_by_key(|f| f.deep);
    out
}

fn walk(root: &str, rel: &str, deep: usize, out: &mut Vec<Found>) {
    // Links can make circles
    if deep > 100 {
        return;
    }
    let dir = if rel.is_empty() { format!("{root}/") } else { format!("{root}/{rel}") };
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) => return error!("[fileUtils] Failed to list \"{dir}\": {err}"),
    };
    let mut entries: Vec<(String, bool)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let kind = e.file_type().ok()?;
            let is_dir = if kind.is_symlink() { std::fs::metadata(e.path()).ok()?.is_dir() } else { kind.is_dir() };
            Some((name, is_dir))
        })
        .collect();
    if !rel.is_empty() && entries.iter().any(|(name, _)| name == ".ignore") {
        debug!("[fileUtils] .ignore found - ignoring directory \"{rel}\"");
        return;
    }
    entries.sort();
    for (name, is_dir) in entries {
        let path = if rel.is_empty() { name } else { format!("{rel}/{name}") };
        if is_dir {
            if !basename(&path).starts_with('.') {
                walk(root, &path, deep + 1, out);
            }
        } else if let Some(why) = ignored(&path) {
            debug!("[fileUtils] Ignoring {why} - \"{path}\"");
        } else {
            out.push(Found { full: format!("{root}/{path}"), path, deep });
        }
    }
}

// Downloads of many files

struct ToBrowser {
    sender: tokio::sync::mpsc::Sender<std::io::Result<Bytes>>,
    buffer: Vec<u8>,
}

impl Write for ToBrowser {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buffer.extend_from_slice(data);
        if self.buffer.len() >= 128 * 1024 {
            self.flush()?;
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let data = Bytes::from(std::mem::take(&mut self.buffer));
        self.sender.blocking_send(Ok(data)).map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "The download was stopped"))
    }
}

fn write_zip(files: Vec<(String, String)>, out: ToBrowser) -> Result<()> {
    let mut zip = ZipOut::new(out);
    for (path, name) in files {
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(err) => {
                warn!("[DownloadManager] Archiver warning: {path}: {err}");
                continue;
            }
        };
        let about = stat(&path)?;
        zip.add(&name, about.mtime, about.size as u64, file)?;
    }
    zip.finish()?.flush()?;
    Ok(())
}

/// Files with the names that they get in the zip file
pub fn zip_files(files: Vec<(String, String)>) -> Body {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
    let errors = sender.clone();
    tokio::task::spawn_blocking(move || {
        if let Err(err) = write_zip(files, ToBrowser { sender, buffer: vec![] }) {
            warn!("[DownloadManager] Download failed: {err:#}");
            // The browser must not see this as a complete file
            let _ = errors.blocking_send(Err(std::io::Error::other("Download failed")));
        }
    });
    Body::from_stream(futures_util::stream::poll_fn(move |cx| receiver.poll_recv(cx)))
}

/// Several folders and files, each under its own name
pub fn zip_stream(paths: Vec<(String, bool)>) -> Body {
    let mut files = vec![];
    for (path, is_file) in paths {
        if is_file {
            files.push((path.clone(), basename(&path).to_string()));
        } else {
            files.extend(list_everything(&path).into_iter().map(|(full, rel)| (full, format!("{}/{rel}", basename(&path)))));
        }
    }
    zip_files(files)
}

/// The content of one folder
pub fn zip_folder(path: &str) -> Body {
    zip_files(list_everything(path))
}

/// Every file below a folder with its full and its relative path, also hidden ones
pub fn list_everything(path: &str) -> Vec<(String, String)> {
    fn add(root: &str, rel: &str, out: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(format!("{root}/{rel}")).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            if entry.path().is_dir() {
                add(root, &rel, out);
            } else {
                out.push((format!("{root}/{rel}"), rel));
            }
        }
    }
    let mut out = vec![];
    add(path.trim_end_matches('/'), "", &mut out);
    out.sort();
    out
}

// Uploads

pub struct Upload {
    pub field: String,
    pub name: String,
    /// A file in the folder for temporary files. It is removed when this is dropped.
    pub temp: String,
}

impl Drop for Upload {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.temp);
    }
}

/// Bytes that are free on the drive of this folder
#[cfg(unix)]
pub fn free_space(folder: &str) -> Option<u64> {
    let path = std::ffi::CString::new(folder).ok()?;
    let mut out = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: the path ends with a zero, and `out` is read only if the call has filled it
    let found = unsafe { (libc::statvfs(path.as_ptr(), out.as_mut_ptr()) == 0).then(|| out.assume_init()) }?;
    // These are not as large on every system
    #[allow(clippy::unnecessary_cast)]
    Some(found.f_bavail as u64 * found.f_frsize as u64)
}

#[cfg(windows)]
pub fn free_space(folder: &str) -> Option<u64> {
    let path: Vec<u16> = folder.encode_utf16().chain([0]).collect();
    let mut free = 0;
    // SAFETY: the path ends with a zero, and the other two numbers are not wanted
    let works = unsafe { windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(path.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
    (works != 0).then_some(free)
}

/// If a file can be written and removed. On Windows other programs can prevent this as long as they use it.
pub fn can_change(path: &str) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    #[cfg(windows)]
    {
        use windows_sys::Win32::{Foundation::GENERIC_WRITE, Storage::FileSystem::DELETE};
        std::os::windows::fs::OpenOptionsExt::access_mode(&mut options, GENERIC_WRITE | DELETE);
    }
    options.open(path).map(drop)
}

/// Two paths of one file, such as with other letters on Windows
pub fn is_same(a: &str, b: &str) -> bool {
    matches!((stat(a), stat(b)), (Ok(a), Ok(b)) if a.ino == b.ino && a.dev == b.dev)
}

fn temp_dir() -> String {
    crate::cfg::metadata_path(&["tmp"])
}

/// Files of a stopped upload of the last time
pub fn clean_temp_dir() {
    for entry in std::fs::read_dir(temp_dir()).into_iter().flatten().flatten() {
        if ["tmp-", "restore-"].iter().any(|start| entry.file_name().to_string_lossy().starts_with(start)) {
            remove(&crate::util::posix(&entry.path()));
        }
    }
}

/// Reads a form with files. The files go to the drive at once and never into memory.
pub async fn read_form(req: &mut Req) -> Result<(Value, Vec<Upload>), Fail> {
    let bad = |_| Fail::Code(400);
    let boundary = multer::parse_boundary(req.header("content-type")).map_err(bad)?;
    let body = req.stream.get_mut().take().ok_or(Fail::Code(400))?;
    let mut form = multer::Multipart::new(body.into_data_stream(), boundary);
    let mut fields = crate::json::Obj::new();
    let mut files = vec![];
    tokio::fs::create_dir_all(temp_dir()).await?;
    while let Some(mut part) = form.next_field().await.map_err(bad)? {
        let field = part.name().unwrap_or("").to_string();
        let Some(name) = part.file_name().map(str::to_string) else {
            fields.insert(field, part.text().await.map_err(bad)?.into());
            continue;
        };
        let upload = Upload { field, name, temp: format!("{}/tmp-{}", temp_dir(), uuid::Uuid::new_v4()) };
        let mut file = tokio::fs::File::create(&upload.temp).await?;
        while let Some(chunk) = part.chunk().await.map_err(bad)? {
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        files.push(upload);
    }
    Ok((fields.into(), files))
}

/// Moves a file, also to another drive
pub fn move_file(from: &str, to: &str) -> std::io::Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, to)?;
    std::fs::remove_file(from)
}

/// Folders of a folder, for choosing one on the web page
pub fn folders_in(path: &str, level: i64) -> Vec<Value> {
    let mut out: Vec<String> = match std::fs::read_dir(path) {
        Ok(entries) => entries.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
        Err(err) => {
            error!("Failed to readdir {path}: {err}");
            vec![]
        }
    };
    out.sort_by(|a, b| util::natural_cmp(a, b));
    out.into_iter().map(|name| json!({ "path": util::join(&util::posix_str(path), &name), "dirname": name, "level": level })).collect()
}

/// "C:/", "D:/" and so on
#[cfg(windows)]
pub fn drives() -> Vec<String> {
    ('A'..='Z').map(|c| format!("{c}:/")).filter(|d| Path::new(d).exists()).collect()
}

#[cfg(not(windows))]
pub fn drives() -> Vec<String> {
    vec![]
}

pub fn write_text(path: &str, text: &str) -> Result<()> {
    std::fs::create_dir_all(dirname(path))?;
    std::fs::write(path, text).with_context(|| format!("Failed to write {path}"))
}

pub fn size_of(path: &str) -> i64 {
    std::fs::metadata(path).map(|m| m.len() as i64).unwrap_or(0)
}

/// True if a file of this library item is in the list
pub fn has_path(files: &[Value], path: &str) -> bool {
    files.iter().any(|f| util::posix_str(f.g("metadata").s("path")) == path)
}
