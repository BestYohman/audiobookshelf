//! Backups: a zip file with the database, covers and details, the same as in the original.
use crate::cfg::{cfg, env, metadata_path, VERSION};
use crate::db::{db, now};
use crate::http::{code, json, ok, replace_header, send_file, text, Fail, Req, Res};
use crate::json::J;
use crate::util::{basename, dirname, extname, join, posix, sanitize_filename};
use crate::{cron, debug, error, files, info, notifications, scan, settings, socket, users, warn, work};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::time::Duration;
use zip::write::SimpleFileOptions;
use zip::ZipArchive;

const DATABASE: &str = "absdatabase.sqlite";

static RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn folder() -> String {
    settings::server().str("backupPath")
}

fn pretty(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).single().map(|d| d.format("%a, %b %-d %Y %H:%M").to_string()).unwrap_or_default()
}

fn describe(path: &str, details: &str) -> Value {
    let lines: Vec<&str> = details.split('\n').collect();
    let line = |i: usize| lines.get(i).copied().filter(|l| !l.is_empty());
    let created: i64 = line(2).and_then(|l| l.parse().ok()).unwrap_or(0);
    json!({
        "id": line(0), "key": line(1).filter(|k| *k != "1"), "backupDirPath": dirname(path), "datePretty": pretty(created), "fullPath": path, "path": format!("backups/{}", basename(path)),
        "filename": basename(path), "fileSize": files::size_of(path), "createdAt": created, "serverVersion": line(3)
    })
}

/// Reads what a backup says about itself. The error is for the person who has sent the file.
fn read(path: &str) -> Result<Value, (u16, &'static str)> {
    const NO_ZIP: (u16, &str) = (400, "Failed to read backup file - backup might not be a valid .zip file");
    let mut zip = File::open(path).ok().and_then(|f| ZipArchive::new(BufReader::new(f)).ok()).ok_or(NO_ZIP)?;
    if zip.index_for_name(DATABASE).is_none() {
        return Err((500, "Invalid backup with no absdatabase.sqlite file - might be a backup created on an old Audiobookshelf server."));
    }
    let mut entry = zip.by_name("details").map_err(|_| (400, "Invalid backup file - missing details entry"))?;
    if entry.size() > 1024 * 1024 {
        return Err((400, "Invalid backup file - details entry too large"));
    }
    let mut details = String::new();
    entry.read_to_string(&mut details).map_err(|_| NO_ZIP)?;
    let backup = describe(path, &details);
    if backup["serverVersion"].is_null() {
        return Err((500, "Invalid backup. Might be a backup created before version 2.0.0."));
    }
    Ok(backup)
}

/// The oldest first
pub fn all() -> Vec<Value> {
    let folder = folder();
    let mut names: Vec<String> = std::fs::read_dir(&folder).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".audiobookshelf")).collect();
    names.sort();
    let mut out: Vec<Value> = vec![];
    for name in names {
        let path = join(&folder, &name);
        match read(&path) {
            Ok(backup) if !out.iter().any(|b| b["id"] == backup["id"]) => out.push(backup),
            Ok(_) => warn!("[BackupManager] Another backup has the same id as \"{path}\" - ignoring"),
            Err((_, why)) => error!("[BackupManager] \"{path}\" is passed over: {why}"),
        }
    }
    out
}

/// Makes a backup now. Returns false if it did not work.
pub async fn run() -> bool {
    let _running = RUNNING.lock().await;
    info!("[BackupManager] Running Backup");
    match tokio::task::spawn_blocking(make).await.map_err(anyhow::Error::from).and_then(|r| r) {
        Ok(backup) => {
            info!("[BackupManager] Backup successful {}", backup.s("id"));
            let mut backups = all();
            backups.sort_by_key(|b| b.i("createdAt"));
            let keep = settings::server().i("backupsToKeep").max(0) as usize;
            let remove_oldest = backups.len() > if keep == 0 { 2 } else { keep };
            if remove_oldest {
                let oldest = backups.remove(0);
                debug!("[BackupManager] Removing old backup {}", oldest.s("id"));
                files::remove(oldest.s("fullPath"));
            }
            notifications::fire("onBackupCompleted", || {
                json!({ "completionTime": backup["createdAt"], "backupPath": backup["fullPath"], "backupSize": backup["fileSize"], "backupCount": backups.len(), "removedOldest": remove_oldest.to_string() })
            });
            true
        }
        Err(err) => {
            error!("[BackupManager] Backup Failed: {err:#}");
            notifications::fire("onBackupFailed", || json!({ "errorMsg": format!("{err:#}") }));
            false
        }
    }
}

fn make() -> Result<Value> {
    let folder = folder();
    std::fs::create_dir_all(&folder).with_context(|| format!("Failed to make the folder \"{folder}\""))?;
    let time = now();
    let id = chrono::Local::now().format("%Y-%m-%dT%H%M").to_string();
    let copy = format!("{}/absdatabase.{id}.sqlite", cfg().config.trim_end_matches('/'));
    let path = join(&folder, &format!("{id}.audiobookshelf"));
    let unfinished = format!("{path}.part");
    let result = (|| {
        db().lock().backup(rusqlite::MAIN_DB, &copy, None).context("Failed to copy the database")?;
        write_zip(&unfinished, &copy, &format!("{id}\nsqlite\n{time}\n{VERSION}"))?;
        std::fs::rename(&unfinished, &path)?;
        Ok(describe(&path, &format!("{id}\nsqlite\n{time}\n{VERSION}")))
    })();
    files::remove(&copy);
    if result.is_err() {
        files::remove(&unfinished);
    }
    result
}

fn write_zip(path: &str, database: &str, details: &str) -> Result<()> {
    let limit = settings::server().f("maxBackupSize") * 1e9;
    let mut size = 0.0;
    let mut zip = zip::ZipWriter::new(BufWriter::new(File::create(path).with_context(|| format!("Failed to write \"{path}\""))?));
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut all = vec![(database.to_string(), DATABASE.to_string())];
    for name in ["items", "authors"] {
        let root = metadata_path(&[name]);
        all.extend(files::list_everything(&root).into_iter().map(|(full, rel)| (full, format!("metadata-{name}/{rel}"))));
    }
    for (full, name) in all {
        // A file can disappear in the meantime
        let Ok(mut file) = File::open(&full) else {
            warn!("[BackupManager] \"{full}\" can not be read");
            continue;
        };
        let length = file.metadata()?.len();
        size += length as f64;
        if limit > 0.0 && size > limit {
            bail!("Backup is larger than the maximum backup size");
        }
        zip.start_file(name, options.large_file(length > 0xf000_0000))?;
        std::io::copy(&mut file, &mut zip)?;
    }
    zip.start_file("details", options)?;
    zip.write_all(details.as_bytes())?;
    zip.finish()?.flush()?;
    Ok(())
}

/// Puts the content of a backup in place. Returns how many pictures and details could not be written.
fn restore(path: &str) -> Result<usize> {
    let mut zip = ZipArchive::new(BufReader::new(File::open(path)?))?;
    // A folder of its own, as an older database gets a new file beside it
    let folder = metadata_path(&["tmp", &format!("restore-{}", uuid::Uuid::new_v4())]);
    let result = (|| {
        std::fs::create_dir_all(&folder).with_context(|| format!("Failed to make the folder \"{folder}\""))?;
        let temp = join(&folder, DATABASE);
        let mut entry = zip.by_name(DATABASE).context("There is no database in the backup")?;
        std::io::copy(&mut entry, &mut File::create(&temp)?).context("The database can not be unpacked")?;
        crate::db::restore(&temp)
    })();
    files::remove(&folder);
    result?;
    // From here on the new database counts, so nothing may stop the rest
    let mut problems = 0;
    for i in 0..zip.len() {
        if let Err(err) = restore_file(&mut zip, i) {
            error!("[BackupManager] {err:#}");
            problems += 1;
        }
    }
    users::clear_cache();
    settings::load()?;
    crate::auth::init()?;
    crate::covers::purge_all()?;
    Ok(problems)
}

/// Writes one of the pictures and details, which are beside the database
fn restore_file(zip: &mut ZipArchive<BufReader<File>>, i: usize) -> Result<()> {
    let mut entry = zip.by_index(i)?;
    let Some(name) = entry.enclosed_name().map(|p| posix(&p)).filter(|_| entry.is_file()) else { return Ok(()) };
    let Some((name, rest)) = name.strip_prefix("metadata-").and_then(|n| n.split_once('/')) else { return Ok(()) };
    if name != "items" && name != "authors" {
        return Ok(());
    }
    let target = metadata_path(&[name, rest]);
    std::fs::create_dir_all(dirname(&target))?;
    File::create(&target).and_then(|mut file| std::io::copy(&mut entry, &mut file)).with_context(|| format!("Failed to write \"{target}\""))?;
    Ok(())
}

// API

fn wanted(req: &Req) -> Result<Value, Fail> {
    req.need_admin()?;
    all().into_iter().find(|b| b.s("id") == req.p("id")).ok_or(Fail::Code(404))
}

fn answer() -> Res {
    json(json!({ "backups": all() }))
}

pub async fn list(req: Req) -> Res {
    req.need_admin()?;
    json(json!({ "backups": all(), "backupLocation": folder(), "backupPathEnvSet": env("BACKUP_PATH").is_some() }))
}

pub async fn create(req: Req) -> Res {
    req.need_admin()?;
    if run().await { answer() } else { code(500) }
}

pub async fn delete(req: Req) -> Res {
    files::remove(wanted(&req)?.s("fullPath"));
    answer()
}

pub async fn download(req: Req) -> Res {
    let backup = wanted(&req)?;
    let response = send_file(&req, backup.s("fullPath"), Some("application/octet-stream")).await?;
    Ok(replace_header(response, "content-disposition", &format!("attachment; filename={}", backup.s("filename"))))
}

pub async fn apply(req: Req) -> Res {
    let backup = wanted(&req)?;
    let path = backup.str("fullPath");
    info!("[BackupManager] Applying backup at \"{path}\"");
    let _running = RUNNING.lock().await;
    // A scan knows the books from before, and would add those of the backup a second time
    let Some(_no_scans) = scan::pause(Duration::from_secs(60)).await else {
        return text(500, "A library is scanned at the moment. Please try again when this is done");
    };
    let turn = work::write_turn().await;
    let result = tokio::task::spawn_blocking(move || restore(&path)).await.map_err(anyhow::Error::from).and_then(|r| r);
    drop(turn);
    let problems = match result {
        Ok(problems) => problems,
        Err(err) => {
            error!("[BackupManager] Failed to apply the backup: {err:#}");
            return text(500, format!("Failed to apply the backup: {err:#}"));
        }
    };
    cron::restart();
    crate::watch::restart();
    socket::emit("backup_applied", Value::Null);
    if problems > 0 {
        return text(500, format!("The backup was applied, but {problems} covers or other files could not be written. The logs have their names"));
    }
    ok()
}

pub async fn upload(mut req: Req) -> Res {
    req.need_admin()?;
    let (_, uploads) = files::read_form(&mut req).await?;
    let Some(upload) = uploads.iter().find(|u| u.field == "file") else { return code(500) };
    if extname(&upload.name) != ".audiobookshelf" {
        return text(500, "Invalid backup file");
    }
    if let Err((status, message)) = read(&upload.temp) {
        error!("[BackupManager] {message} \"{}\"", upload.name);
        return text(status, message);
    }
    let path = join(&folder(), &sanitize_filename(&upload.name));
    if let Err(err) = files::move_file(&upload.temp, &path) {
        error!("[BackupManager] Failed to move backup file \"{path}\": {err}");
        return text(500, "Failed to move backup file into backups directory");
    }
    answer()
}

pub async fn set_path(req: Req) -> Res {
    req.need_admin()?;
    let Some(wanted) = req.body.opt("path").map(str::trim).filter(|p| !p.is_empty()) else { return text(400, "Invalid request body. Must include path.") };
    let path = posix(&std::path::absolute(wanted)?);
    if path == folder() {
        return text(200, "Backup path unchanged");
    }
    info!("[BackupController] Updating backup path to \"{path}\" from \"{}\"", folder());
    if env("BACKUP_PATH").is_some() {
        warn!("[BackupController] Backup path is set in environment variable BACKUP_PATH. Backup path will be reverted on server restart.");
    }
    if !files::exists(&path) && std::fs::create_dir(&path).is_err() {
        return text(400, format!("Invalid backup path \"{wanted}\""));
    }
    settings::change_server(|s| {
        s.insert("backupPath".into(), path.into());
    })?;
    ok()
}
