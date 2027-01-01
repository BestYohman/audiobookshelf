//! Log lines go to the console, to one file a day, and to admins that have the log page open.
use crate::cfg::{env, metadata_path};
use crate::json::J;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicI64, Ordering};

pub const DEBUG: i64 = 1;
pub const INFO: i64 = 2;
pub const WARN: i64 = 3;
pub const ERROR: i64 = 4;
pub const FATAL: i64 = 5;
pub const NOTE: i64 = 6;

static LEVEL: AtomicI64 = AtomicI64::new(INFO);

struct Files {
    ready: bool,
    day: String,
    file: Option<std::fs::File>,
    /// Lines from before the folder was known
    early: Vec<String>,
}
static FILES: Mutex<Files> = Mutex::new(Files { ready: false, day: String::new(), file: None, early: Vec::new() });

pub fn level() -> i64 {
    LEVEL.load(Ordering::Relaxed)
}

pub fn set_level(level: i64) {
    LEVEL.store(level, Ordering::Relaxed);
}

fn name(level: i64) -> &'static str {
    ["TRACE", "DEBUG", "INFO", "WARN", "ERROR", "FATAL", "NOTE"].get(level as usize).copied().unwrap_or("UNKNOWN")
}

fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn daily_path(day: &str) -> String {
    metadata_path(&["logs", "daily", &format!("{day}.txt")])
}

pub fn write(level: i64, source: &str, message: String) {
    if level < FATAL && level < self::level() {
        return;
    }
    let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    let text = format!("[{timestamp}] {}: {message}", name(level));
    // A closed console must not stop the server
    let _ = if level == ERROR || level == FATAL || level == WARN { writeln!(std::io::stderr(), "{text}") } else { writeln!(std::io::stdout(), "{text}") };

    let line = json!({ "timestamp": timestamp, "source": source, "message": message, "levelName": name(level), "level": level });
    to_file(level, &line);
    crate::socket::log_line(level, line);
}

fn to_file(level: i64, line: &Value) {
    let text = format!("{line}\n");
    let mut files = FILES.lock();
    if !files.ready {
        files.early.push(text);
        return;
    }
    if level == FATAL {
        append(&metadata_path(&["logs", "crash_logs.txt"]), &text);
    }
    let day = today();
    if files.day != day || files.file.is_none() {
        files.file = std::fs::OpenOptions::new().create(true).append(true).open(daily_path(&day)).ok();
        files.day = day;
        remove_old(crate::settings::server().i("loggerDailyLogsToKeep"));
    }
    if let Some(file) = files.file.as_mut() {
        let _ = file.write_all(text.as_bytes());
    }
}

fn append(path: &str, text: &str) {
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(text.as_bytes());
    }
}

fn remove_old(keep: i64) {
    let mut names: Vec<String> = std::fs::read_dir(metadata_path(&["logs", "daily"]))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".txt"))
        .collect();
    names.sort();
    let keep = if keep > 0 { keep as usize } else { 7 };
    for name in names.iter().take(names.len().saturating_sub(keep)) {
        let _ = std::fs::remove_file(metadata_path(&["logs", "daily", name]));
    }
}

/// Called when the settings are loaded
pub fn init() -> std::io::Result<()> {
    std::fs::create_dir_all(metadata_path(&["logs", "daily"]))?;
    std::fs::create_dir_all(metadata_path(&["logs", "scans"]))?;
    let early = {
        let mut files = FILES.lock();
        files.ready = true;
        std::mem::take(&mut files.early)
    };
    let mut files = FILES.lock();
    files.day = today();
    files.file = std::fs::OpenOptions::new().create(true).append(true).open(daily_path(&files.day)).ok();
    if let Some(file) = files.file.as_mut() {
        file.write_all(early.concat().as_bytes())?;
    }
    drop(files);
    remove_old(crate::settings::server().i("loggerDailyLogsToKeep"));
    Ok(())
}

/// The newest lines of today, read from the file so they do not have to stay in memory
pub fn recent(max_lines: usize) -> Vec<Value> {
    let Ok(mut file) = std::fs::File::open(daily_path(&today())) else { return vec![] };
    let length = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = length.saturating_sub(4 * 1024 * 1024);
    let mut text = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_err() || file.read_to_end(&mut text).is_err() {
        return vec![];
    }
    let text = String::from_utf8_lossy(&text);
    let lines: Vec<Value> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let skip = lines.len().saturating_sub(max_lines);
    lines.into_iter().skip(skip).collect()
}

pub fn init_level() {
    if env("LOG_LEVEL").as_deref() == Some("debug") {
        set_level(DEBUG);
    }
}

#[macro_export]
macro_rules! debug { ($($arg:tt)*) => { if $crate::log::level() <= $crate::log::DEBUG { $crate::log::write($crate::log::DEBUG, concat!(file!(), ":", line!()), format!($($arg)*)) } } }
#[macro_export]
macro_rules! info { ($($arg:tt)*) => { $crate::log::write($crate::log::INFO, concat!(file!(), ":", line!()), format!($($arg)*)) } }
#[macro_export]
macro_rules! warn { ($($arg:tt)*) => { $crate::log::write($crate::log::WARN, concat!(file!(), ":", line!()), format!($($arg)*)) } }
#[macro_export]
macro_rules! error { ($($arg:tt)*) => { $crate::log::write($crate::log::ERROR, concat!(file!(), ":", line!()), format!($($arg)*)) } }
