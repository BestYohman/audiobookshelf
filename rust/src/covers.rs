//! Covers of books and podcasts, pictures of authors, and smaller copies of them for the web page.
use crate::cfg::metadata_path;
use crate::db::db;
use crate::files::{self, Upload};
use crate::http::{code, replace_header, send_file, Req, Res};
use crate::json::{Obj, J};
use crate::util::{dirname, extname, format_of, is_uuid, posix_str, IMAGE_TYPES};
use crate::{debug, error, ffmpeg, info, net, p, settings};
use anyhow::{Context, Result};
use std::io::Read;

pub fn init() -> Result<()> {
    for name in ["covers", "images", "items"] {
        let path = metadata_path(&["cache", name]);
        std::fs::create_dir_all(&path).with_context(|| format!("Failed to create {path}"))?;
    }
    Ok(())
}

pub fn purge_all() -> Result<()> {
    info!("[CacheManager] Purging all cache");
    for entry in std::fs::read_dir(metadata_path(&["cache"])).into_iter().flatten().flatten().filter(|e| e.file_name() != "items") {
        files::remove(&crate::util::posix(&entry.path()));
    }
    crate::tools::purge_items();
    init()
}

pub fn purge_items() -> Result<()> {
    info!("[CacheManager] Purging items cache");
    crate::tools::purge_items();
    init()
}

/// Removes the smaller copies of a picture. `kind` is "covers" or "images".
fn purge(kind: &str, id: &str) {
    for entry in std::fs::read_dir(metadata_path(&["cache", kind])).into_iter().flatten().flatten() {
        if !id.is_empty() && entry.file_name().to_string_lossy().starts_with(id) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

pub fn purge_cover(item_id: &str) {
    purge("covers", item_id);
}

pub fn purge_image(author_id: &str) {
    purge("images", author_id);
}

/// Where the cover of an item belongs
pub fn folder_of(item_id: &str, item_path: Option<&str>) -> String {
    match item_path {
        Some(path) if settings::server().b("storeCoverWithItem") => path.to_string(),
        _ => metadata_path(&["items", item_id]),
    }
}

/// The folder of an item, unless it is a single file
pub fn item_folder(item: &Obj) -> Option<&str> {
    (!item.b("isFile")).then(|| item.s("path"))
}

fn remove_old_covers(dir: &str, new_ext: &str) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        let ext = extname(&name).to_string();
        if name.trim_end_matches(&ext) == "cover" && ext != new_ext && [".jpeg", ".jpg", ".png", ".webp", ".jiff"].contains(&ext.as_str()) {
            debug!("[CoverManager] Removing old cover from metadata \"{}\"", entry.path().display());
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The kind of a picture, by its first bytes
pub fn image_type(path: &str) -> Result<&'static str, String> {
    let mut start = [0u8; 12];
    let read = std::fs::File::open(path).and_then(|mut f| f.read(&mut start)).unwrap_or(0);
    let start = &start[..read];
    if start.starts_with(&[0xff, 0xd8, 0xff]) {
        Ok("jpg")
    } else if start.starts_with(b"\x89PNG") {
        Ok("png")
    } else if start.starts_with(b"RIFF") && start.ends_with(b"WEBP") {
        Ok("webp")
    } else if start.starts_with(b"GIF") || start.starts_with(b"BM") {
        Err(format!("Invalid image type {} (Supported: {})", if start[0] == b'G' { "gif" } else { "bmp" }, IMAGE_TYPES.join(",")))
    } else {
        Err("Invalid image".into())
    }
}

pub fn save_upload(item: &Obj, upload: &Upload) -> Result<String, String> {
    let ext = extname(&upload.name.to_lowercase()).to_string();
    if !IMAGE_TYPES.contains(&ext.trim_start_matches('.')) {
        return Err(format!("Invalid image type {ext} (Supported: {})", IMAGE_TYPES.join(",")));
    }
    let dir = folder_of(item.s("id"), item_folder(item));
    let path = format!("{dir}/cover{ext}");
    std::fs::create_dir_all(&dir).and_then(|_| files::move_file(&upload.temp, &path)).map_err(|err| {
        error!("[CoverManager] Failed to move cover file {path}: {err}");
        "Failed to move cover into destination".to_string()
    })?;
    remove_old_covers(&dir, &ext);
    purge_cover(item.s("id"));
    info!("[CoverManager] Uploaded libraryItem cover \"{path}\" for \"{}\"", item["media"].s("title"));
    Ok(path)
}

/// Downloads a picture as the cover of an item
pub async fn download(url: &str, item_id: &str, item_path: Option<&str>, always_with_item: bool) -> Result<String, String> {
    let dir = match item_path {
        Some(path) if always_with_item => path.to_string(),
        path => folder_of(item_id, path),
    };
    let temp = format!("{dir}/cover");
    let failed = |err: String| {
        error!("[CoverManager] Download image file failed for \"{url}\": {err}");
        "Failed to download image from url".to_string()
    };
    std::fs::create_dir_all(&dir).map_err(|e| failed(e.to_string()))?;
    net::download_image(url, &temp).await.map_err(|e| failed(format!("{e:#}")))?;
    let kind = image_type(&temp).inspect_err(|_| {
        files::remove(&temp);
    })?;
    let path = format!("{dir}/cover.{kind}");
    std::fs::rename(&temp, &path).map_err(|e| failed(e.to_string()))?;
    remove_old_covers(&dir, &format!(".{kind}"));
    purge_cover(item_id);
    info!("[CoverManager] Downloaded libraryItem cover \"{path}\" from url \"{url}\"");
    Ok(path)
}

/// Uses a picture of the item itself as its cover. Returns the path, and if it is another one than before.
pub fn choose(path: &str, item: &Obj) -> Result<(String, bool), String> {
    if path.is_empty() || path.starts_with("http:") || path.starts_with("https:") {
        return Err("Invalid cover path".into());
    }
    let path = posix_str(path);
    if !files::has_path(item.arr("libraryFiles"), &path) {
        error!("[CoverManager] validate cover path is not a library item file \"{path}\"");
        return Err("Invalid cover path".into());
    }
    if item["media"].s("coverPath") == path {
        return Ok((path, false));
    }
    if !files::exists(&path) {
        return Err("Cover path does not exist".into());
    }
    if !files::is_file(&path) {
        return Err("Cover path is not a file".into());
    }
    let kind = image_type(&path)?;
    let dir = folder_of(item.s("id"), item_folder(item));
    let mut cover = path.clone();
    if !path.starts_with(&dir) {
        cover = format!("{dir}/cover.{kind}");
        std::fs::create_dir_all(&dir).and_then(|_| std::fs::copy(&path, &cover)).map_err(|err| {
            error!("[CoverManager] validate cover path failed to copy cover: {err}");
            "Failed to copy cover to dir".to_string()
        })?;
        remove_old_covers(&dir, &format!(".{kind}"));
    }
    purge_cover(item.s("id"));
    Ok((cover, true))
}

/// Takes the picture out of an audio file. An existing cover stays.
pub async fn from_audio(audio_path: &str, codec: &str, item_id: &str, item_path: Option<&str>) -> Option<String> {
    let path = format!("{}/cover.{}", folder_of(item_id, item_path), if codec == "png" { "png" } else { "jpg" });
    if files::exists(&path) {
        crate::warn!("[CoverManager] Extract embedded cover art but cover already exists for \"{path}\" - bail");
        return None;
    }
    if !ffmpeg::extract_cover(audio_path, &path).await {
        return None;
    }
    purge_cover(item_id);
    Some(path)
}

/// A path for the cover of an e-book, if the kind of picture is supported
pub fn path_for_ebook(name_in_book: &str, item_id: &str, item_path: Option<&str>) -> Option<String> {
    let ext = match extname(name_in_book).to_lowercase().as_str() {
        "" | ".jpeg" => ".jpg".to_string(),
        ext => ext.to_string(),
    };
    if !IMAGE_TYPES.contains(&ext.trim_start_matches('.')) {
        return None;
    }
    let path = format!("{}/cover{ext}", folder_of(item_id, item_path));
    std::fs::create_dir_all(dirname(&path)).ok()?;
    Some(path)
}

// Sending pictures

async fn send_resized(req: &Req, kind: &str, original: impl FnOnce() -> Result<Option<String>>) -> Res {
    let id = req.p("id");
    if !is_uuid(id) {
        return code(400);
    }
    let accept = req.header("accept");
    let default = if accept.contains("image/webp") || accept == "*/*" { "webp" } else { "jpeg" };
    let format = if req.q("format").is_empty() { default } else { req.q("format") };
    if !["webp", "jpeg", "png"].contains(&format) {
        return code(400);
    }
    let number = |name: &str| req.number(name).filter(|v| *v > 0).map(|v| v.min(4096));
    let width = number("width").unwrap_or(400);
    let height = number("height").unwrap_or(0);
    let path = metadata_path(&["cache", kind, &format!("{id}_{width}{}.{format}", if height > 0 { format!("x{height}") } else { String::new() })]);
    if !files::exists(&path) {
        let Some(original) = original()?.filter(|p| files::exists(p)) else { return code(404) };
        if !ffmpeg::resize_image(&original, &path, width, height).await {
            return code(500);
        }
    }
    cached_long(req, send_file(req, &path, Some(&format!("image/{format}"))).await?)
}

/// With "ts", the time of the last change, in the address, a picture can be kept for a day
fn cached_long(req: &Req, response: axum::http::Response<axum::body::Body>) -> Res {
    Ok(if req.q("ts").is_empty() { response } else { replace_header(response, "cache-control", "private, max-age=86400") })
}

fn cover_path(item_id: &str) -> Result<Option<String>> {
    let row = db().one("SELECT coalesce(b.coverPath, p.coverPath) AS path FROM libraryItems li LEFT JOIN books b ON b.id = li.mediaId LEFT JOIN podcasts p ON p.id = li.mediaId WHERE li.id = ?", p![item_id])?;
    Ok(row.and_then(|r| r.opt("path").map(str::to_string)))
}

pub async fn get_cover(req: Req) -> Res {
    if req.q("raw").is_empty() {
        let id = req.p("id").to_string();
        return send_resized(&req, "covers", || cover_path(&id)).await;
    }
    if !is_uuid(req.p("id")) {
        return code(400);
    }
    let Some(path) = cover_path(req.p("id"))?.filter(|p| files::exists(p)) else { return code(404) };
    if !IMAGE_TYPES.contains(&format_of(&path).as_str()) {
        return code(400);
    }
    cached_long(&req, send_file(&req, &path, None).await?)
}

fn author_image(author_id: &str) -> Result<Option<String>> {
    Ok(db().get("authors", author_id)?.and_then(|a| a.opt("imagePath").map(str::to_string)))
}

pub async fn get_author_image(req: Req) -> Res {
    if req.q("raw").is_empty() {
        let id = req.p("id").to_string();
        return send_resized(&req, "images", || author_image(&id)).await;
    }
    if !is_uuid(req.p("id")) {
        return code(400);
    }
    match author_image(req.p("id"))?.filter(|p| files::exists(p)) {
        Some(path) => cached_long(&req, send_file(&req, &path, None).await?),
        None => code(404),
    }
}
