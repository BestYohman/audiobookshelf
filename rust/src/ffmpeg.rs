//! Runs ffmpeg and ffprobe.
use crate::json::J;
use crate::{cfg, debug, error};
use anyhow::{bail, Context, Result};
use parking_lot::RwLock;
use serde_json::Value;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};

static PROGRAMS: RwLock<(String, String)> = RwLock::new((String::new(), String::new()));

pub fn set_programs(ffmpeg: String, ffprobe: String) {
    *PROGRAMS.write() = (ffmpeg, ffprobe);
}

fn program(probe: bool) -> String {
    let (ffmpeg, ffprobe) = PROGRAMS.read().clone();
    let (known, var, name) = if probe { (ffprobe, "FFPROBE_PATH", "ffprobe") } else { (ffmpeg, "FFMPEG_PATH", "ffmpeg") };
    if known.is_empty() { cfg::env(var).unwrap_or_else(|| name.into()) } else { known }
}

/// Without a black window on Windows
pub fn hidden(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    command
}

/// A command that ends when it is dropped
pub fn command(args: &[String]) -> Command {
    let mut command = Command::new(program(false));
    command.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).kill_on_drop(true);
    hidden(&mut command);
    command
}

pub fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|a| a.to_string()).collect()
}

/// Why ffmpeg did not finish
#[derive(Debug, PartialEq)]
pub enum Failed {
    Stopped,
    Error(String),
}

/// Runs ffmpeg to the end. `progress` gets the seconds that are done. `stop` ends it early.
pub async fn run(arguments: Vec<String>, mut progress: impl FnMut(f64), stop: Option<&tokio::sync::Notify>) -> Result<(), Failed> {
    let mut all = args(&["-hide_banner", "-y"]);
    all.extend(arguments);
    debug!("[FfmpegHelpers] ffmpeg {}", all.join(" "));
    let mut child = command(&all).spawn().map_err(|e| Failed::Error(format!("ffmpeg could not be started: {e}")))?;
    let mut lines = BufReader::new(child.stderr.take().expect("piped")).split(b'\r');
    let mut last: Vec<String> = vec![];
    let stopped = async {
        match stop {
            Some(stop) => stop.notified().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(stopped);
    loop {
        tokio::select! {
            chunk = lines.next_segment() => match chunk {
                Ok(Some(chunk)) => {
                    let text = String::from_utf8_lossy(&chunk);
                    if let Some(time) = time_of(&text) {
                        progress(time);
                    }
                    last.extend(text.lines().map(str::to_string));
                    let extra = last.len().saturating_sub(30);
                    last.drain(..extra);
                }
                _ => break,
            },
            _ = &mut stopped => {
                let _ = child.kill().await;
                return Err(Failed::Stopped);
            }
        }
    }
    let status = child.wait().await.map_err(|e| Failed::Error(e.to_string()))?;
    if status.success() {
        return Ok(());
    }
    let message = last.join("\n");
    error!("[FfmpegHelpers] ffmpeg failed ({status}): {message}");
    Err(Failed::Error(last.last().cloned().unwrap_or_else(|| status.to_string())))
}

/// "time=00:01:02.50" => 62.5
fn time_of(text: &str) -> Option<f64> {
    let rest = &text[text.rfind("time=")? + 5..];
    crate::util::timestamp_to_seconds(rest.split_whitespace().next()?)
}

// Pictures

/// Pictures are made two at a time. A page with fifty books would start fifty programs otherwise.
static PICTURES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

pub async fn extract_cover(from: &str, to: &str) -> bool {
    let _one = PICTURES.acquire().await;
    if std::fs::create_dir_all(crate::util::dirname(to)).is_err() {
        return false;
    }
    run(args(&["-i", from, "-map", "0:v:0", "-frames:v", "1", to]), |_| {}, None).await.is_ok()
}

pub async fn resize_image(from: &str, to: &str, width: i64, height: i64) -> bool {
    let _one = PICTURES.acquire().await;
    // Another request may have made it in the meantime
    if crate::files::exists(to) {
        return true;
    }
    let ext = crate::util::extname(to);
    let temp = format!("{}.{}{ext}", to.trim_end_matches(ext), uuid::Uuid::new_v4().simple());
    let size = |v: i64| if v > 0 { v } else { -1 };
    let done = run(args(&["-i", from, "-vf", &format!("scale={}:{}", size(width), size(height)), &temp]), |_| {}, None).await.is_ok();
    done && std::fs::rename(&temp, to).is_ok() || {
        let _ = std::fs::remove_file(&temp);
        false
    }
}

// Sound

/// The list of files for "-f concat", beginning with the file that is played at `start`. Returns where that file begins.
pub fn write_concat_file(tracks: &[Value], to: &str, start: f64) -> Result<f64> {
    let mut first = 0;
    let mut first_start = 0.0;
    if start > 0.0 {
        let mut end = 0.0;
        for (i, track) in tracks.iter().enumerate() {
            let begin = end;
            end += track.f("duration");
            if start < end {
                first = i;
                first_start = begin;
                break;
            }
        }
    }
    let lines: Vec<String> = tracks[first..]
        .iter()
        .map(|t| format!("file '{}'\nduration {}", crate::util::posix_str(t.g("metadata").s("path")).replace('\'', "'\\''"), t.f("duration")))
        .collect();
    std::fs::write(to, lines.join("\n\n")).with_context(|| format!("Failed to write {to}"))?;
    Ok(first_start)
}

/// Everything that ffprobe says about a file
pub async fn probe_raw(path: &str) -> Result<Value> {
    let mut command = Command::new(program(true));
    command.args(["-v", "quiet", "-print_format", "json", "-show_format", "-show_streams", "-show_chapters", "-show_error", "-i", path]);
    command.stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    let output = hidden(&mut command).output().await.context("ffprobe could not be started")?;
    let value: Value = serde_json::from_slice(&output.stdout).with_context(|| format!("ffprobe can not read \"{path}\""))?;
    if value.has("error") {
        bail!("ffprobe can not read \"{path}\": {}", value["error"].s("string"));
    }
    Ok(value)
}

/// What a program writes, for checking its version
pub async fn output_of(program: &str, arg: &str) -> Option<String> {
    let mut command = Command::new(program);
    command.arg(arg).stdin(Stdio::null()).stderr(Stdio::null()).stdout(Stdio::piped()).kill_on_drop(true);
    let mut child: Child = hidden(&mut command).spawn().ok()?;
    let mut text = String::new();
    child.stdout.take()?.read_to_string(&mut text).await.ok()?;
    child.wait().await.ok()?.success().then_some(text)
}

#[cfg(test)]
mod tests {
    #[test]
    fn progress_line() {
        assert_eq!(super::time_of("size= 1kB time=00:01:02.50 bitrate=1"), Some(62.5));
        assert_eq!(super::time_of("time=N/A"), None);
    }
}
