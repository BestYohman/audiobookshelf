//! Sound for browsers that can not play a file as it is: ffmpeg cuts it into pieces of six seconds.
use crate::cfg::metadata_path;
use crate::http::{code, send_file, Req, Res};
use crate::json::{num, J};
use crate::util::{extname, seconds_to_timestamp};
use crate::{error, ffmpeg, files, info, playback, socket, warn};
use anyhow::{Context, Result};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

const PIECE: f64 = 6.0;
/// The player can go back this far without starting again
const SEEK_BACK: f64 = 30.0;

struct State {
    start: f64,
    resetting: bool,
    complete: bool,
    closed: bool,
    /// The browser knows that it can begin
    announced: bool,
    furthest: i64,
    force_aac: bool,
    stop: Arc<Notify>,
}

pub struct Stream {
    pub id: String,
    user_id: String,
    item_id: String,
    title: String,
    duration: f64,
    tracks: Vec<Value>,
    state: Mutex<State>,
    /// Held while ffmpeg runs
    running: tokio::sync::Mutex<()>,
}

pub fn folder() -> String {
    metadata_path(&["streams"])
}

/// Streams of the last time
pub fn clean_up() -> Result<()> {
    std::fs::create_dir_all(folder()).context("Failed to create the folder for streams")?;
    for entry in std::fs::read_dir(folder())?.flatten() {
        if crate::util::is_uuid(&entry.file_name().to_string_lossy()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    Ok(())
}

fn playlist(duration: f64) -> String {
    let pieces = (duration / PIECE).floor() as i64;
    let rest = duration - pieces as f64 * PIECE;
    let mut out = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-ALLOW-CACHE:NO\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n".to_string();
    for i in 0..pieces {
        out += &format!("#EXTINF:6,\noutput-{i}.ts\n");
    }
    if rest > 0.0 {
        out += &format!("#EXTINF:{rest},\noutput-{pieces}.ts\n");
    }
    out + "#EXT-X-ENDLIST"
}

impl Stream {
    /// Starts a stream at `start` seconds
    pub fn open(id: &str, user_id: &str, item_id: &str, title: &str, duration: f64, tracks: Vec<Value>, start: f64) -> Result<Arc<Stream>> {
        let state = State { start, resetting: false, complete: false, closed: false, announced: false, furthest: 0, force_aac: false, stop: Arc::new(Notify::new()) };
        let stream = Arc::new(Stream {
            id: id.into(), user_id: user_id.into(), item_id: item_id.into(), title: title.into(), duration, tracks, state: Mutex::new(state), running: Default::default(),
        });
        files::write_text(&stream.path("output.m3u8"), &playlist(duration))?;
        crate::work::spawn(run(stream.clone()));
        Ok(stream)
    }

    fn path(&self, name: &str) -> String {
        format!("{}/{}/{name}", folder(), self.id)
    }

    fn emit(&self, event: &str, data: Value) {
        socket::emit_user(&self.user_id, event, data);
    }

    /// The single track that the player sees
    pub fn track(&self) -> Value {
        json!({
            "index": 1, "startOffset": 0, "duration": num(self.duration), "title": self.title, "contentUrl": format!("/hls/{}/output.m3u8", self.id), "mimeType": "application/vnd.apple.mpegurl",
            "codec": null, "metadata": null
        })
    }

    fn first_piece(&self, start: f64) -> i64 {
        ((start - SEEK_BACK).max(0.0) / PIECE).floor() as i64
    }

    fn piece_count(&self) -> i64 {
        (self.duration / PIECE).ceil() as i64
    }

    fn announce(&self) {
        {
            let mut state = self.state.lock();
            if state.announced {
                return;
            }
            state.announced = true;
        }
        info!("[STREAM] {} notifying client that stream is ready", self.id);
        let start = self.state.lock().start;
        let item = crate::library::load_item(&self.item_id).ok().flatten().map(|i| crate::library::expanded_json(&i));
        self.emit("stream_open", json!({
            "id": self.id, "userId": self.user_id, "libraryItem": item, "segmentLength": PIECE, "playlistPath": self.path("output.m3u8"), "clientPlaylistUri": format!("/hls/{}/output.m3u8", self.id),
            "startTime": num(start), "segmentStartNumber": self.first_piece(start), "isTranscodeComplete": self.state.lock().complete
        }));
    }

    /// Tells the browser which pieces are done
    fn report(&self) {
        let mut pieces: Vec<i64> = std::fs::read_dir(self.path(""))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_string_lossy().strip_prefix("output-")?.strip_suffix(".ts")?.parse().ok())
            .collect();
        pieces.sort();
        let Some(last) = pieces.last() else { return };
        {
            let mut state = self.state.lock();
            state.furthest = state.furthest.max(*last);
        }
        if pieces.len() > 6 {
            self.announce();
        }
        let mut chunks: Vec<(i64, i64)> = vec![];
        for piece in &pieces {
            match chunks.last_mut() {
                Some((_, end)) if *end + 1 == *piece => *end = *piece,
                _ => chunks.push((*piece, *piece)),
            }
        }
        let chunks: Vec<Value> = chunks.into_iter().map(|(a, b)| if a == b { a.into() } else { format!("{a}-{b}").into() }).collect();
        let percent = format!("{:.2}%", pieces.len() as f64 * 100.0 / self.piece_count().max(1) as f64);
        self.emit("stream_progress", json!({ "stream": self.id, "percent": percent, "chunks": chunks, "numSegments": self.piece_count() }));
    }

    fn arguments(&self, start: f64, aac: bool) -> Result<Vec<String>> {
        let begin = (start - SEEK_BACK).max(0.0);
        let list = self.path("files.txt");
        let track_start = ffmpeg::write_concat_file(&self.tracks, &list, begin)?;
        let mut args = ffmpeg::args(&["-seek_timestamp", "1", "-f", "concat", "-safe", "0"]);
        if begin > 0.0 {
            info!("[STREAM] Starting Stream at startTime {} (User startTime {})", seconds_to_timestamp(begin, false, false), seconds_to_timestamp(start, false, false));
            args.extend(ffmpeg::args(&["-ss", &format!("{}s", ((begin - track_start) * 10.0).round() / 10.0), "-noaccurate_seek"]));
        }
        let first = &self.tracks[0];
        let codec = first.s("codec");
        args.extend(ffmpeg::args(&["-i", &list, "-loglevel", "warning", "-map", "0:a", "-c:a", if aac { "aac" } else { "copy" }]));
        if matches!(codec, "ac3" | "eac3") && first.b("bitRate") && first.b("channels") {
            args.extend(["-b:a".into(), first["bitRate"].to_string(), "-ac".into(), first["channels"].to_string()]);
        }
        args.extend(ffmpeg::args(&[
            "-f", "hls", "-copyts", "-avoid_negative_ts", "make_non_negative", "-max_delay", "5000000", "-max_muxing_queue_size", "2048", "-hls_time", "6", "-hls_segment_type", "mpegts",
            "-start_number", &self.first_piece(start).to_string(), "-hls_playlist_type", "vod", "-hls_list_size", "0", "-hls_allow_cache", "0", "-hls_segment_filename", &self.path("output-%d.ts"),
            &self.path("final-output.m3u8"),
        ]));
        Ok(args)
    }

    fn needs_aac(&self) -> bool {
        let mime = self.tracks[0].s("mimeType");
        // Ogg files can not be put into this kind of pieces either
        ["audio/flac", "audio/ogg", "audio/x-ms-wma", "audio/x-aiff", "audio/webm", "audio/amr-wb", "audio/x-caf"].contains(&mime) || ["alac", "ac3", "eac3", "opus"].contains(&self.tracks[0].s("codec"))
    }

    /// Begins again at another time, because the listener has jumped there
    async fn reset(self: &Arc<Self>, time: f64) {
        let stop = {
            let mut state = self.state.lock();
            if state.resetting || state.closed {
                return;
            }
            state.resetting = true;
            state.stop.clone()
        };
        stop.notify_one();
        // Waits until ffmpeg has ended
        let running = self.running.lock().await;
        {
            let mut state = self.state.lock();
            state.stop = Arc::new(Notify::new());
            state.start = time.max(0.0);
            state.complete = false;
            state.furthest = 0;
        }
        drop(running);
        info!("Stream Reset New Start Time {}", seconds_to_timestamp(time.max(0.0), false, false));
        crate::work::spawn(run(self.clone()));
    }

    /// The browser wants a piece that is not there. Returns the time at which the stream begins again, if it does.
    async fn wanted(self: &Arc<Self>, piece: i64) -> Option<f64> {
        let time = piece as f64 * PIECE;
        let begin_again = {
            let state = self.state.lock();
            if state.resetting {
                return None;
            }
            piece < self.first_piece(state.start) || (!state.complete && state.furthest > 0 && piece - state.furthest > 10)
        };
        if !begin_again {
            return None;
        }
        self.reset(time - PIECE * 5.0).await;
        Some(time)
    }

    pub async fn close(&self, problem: Option<&str>) {
        let stop = {
            let mut state = self.state.lock();
            state.closed = true;
            state.stop.clone()
        };
        stop.notify_one();
        let _running = self.running.lock().await;
        info!("Closing Stream {}", self.id);
        files::remove(&format!("{}/{}", folder(), self.id));
        match problem {
            Some(problem) => self.emit("stream_error", json!({ "id": self.id, "error": problem.trim() })),
            None => self.emit("stream_closed", self.id.clone().into()),
        }
    }
}

async fn run(stream: Arc<Stream>) {
    let (start, force_aac, stop) = {
        let state = stream.state.lock();
        if state.closed {
            return;
        }
        (state.start, state.force_aac, state.stop.clone())
    };
    let aac = force_aac || stream.needs_aac();
    let result = {
        let _running = stream.running.lock().await;
        stream.emit("stream_progress", json!({ "stream": stream.id, "chunks": [], "numSegments": 0, "percent": "0%" }));
        let arguments = match stream.arguments(start, aac) {
            Ok(arguments) => arguments,
            Err(err) => {
                error!("[STREAM] {err:#}");
                drop(_running);
                return stream.close(Some("Failed to write stream concat file")).await;
            }
        };
        let work = ffmpeg::run(arguments, |_| {}, Some(&stop));
        tokio::pin!(work);
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.tick().await;
        let mut first = tokio::time::interval(Duration::from_millis(500));
        first.tick().await;
        loop {
            tokio::select! {
                result = &mut work => break result,
                _ = tick.tick() => stream.report(),
                // Requests for pieces wait for a moment after a new start
                _ = first.tick() => stream.state.lock().resetting = false,
            }
        }
    };
    match result {
        Ok(()) => {
            info!("[FFMPEG] Transcoding ended");
            {
                let mut state = stream.state.lock();
                state.complete = true;
                state.resetting = false;
            }
            stream.report();
            stream.announce();
            stream.emit("stream_ready", Value::Null);
        }
        Err(ffmpeg::Failed::Stopped) => info!("[FFMPEG] Transcode Killed"),
        Err(ffmpeg::Failed::Error(_)) if !aac => {
            info!("[Stream] Re-attempting stream with AAC encode");
            stream.state.lock().force_aac = true;
            Box::pin(run(stream)).await;
        }
        Err(ffmpeg::Failed::Error(message)) => stream.close(Some(&message)).await,
    }
}

/// /hls/:stream/:file
pub async fn get_piece(req: Req) -> Res {
    let id = req.p("stream");
    let Some(stream) = playback::stream_of(id) else {
        error!("[HlsRouter] Stream \"{id}\" does not exist");
        return code(404);
    };
    let name = req.p("file");
    let ext = extname(name);
    if name.contains(['/', '\\']) || name.contains("..") || (ext != ".ts" && ext != ".m3u8") {
        return code(400);
    }
    let path = stream.path(name);
    if files::exists(&path) {
        return send_file(&req, &path, None).await;
    }
    if let Some(piece) = name.strip_prefix("output-").and_then(|n| n.strip_suffix(".ts")).and_then(|n| n.parse::<i64>().ok()) {
        warn!("[HlsRouter] File path does not exist {path}");
        if let Some(time) = stream.wanted(piece).await {
            info!("[HlsRouter] Resetting Stream - notify client @{time}s");
            stream.emit("stream_reset", json!({ "startTime": num(time), "streamId": stream.id }));
        }
    }
    code(404)
}

#[cfg(test)]
mod tests {
    #[test]
    fn playlist_pieces() {
        let list = super::playlist(15.5);
        assert!(list.contains("#EXTINF:6,\noutput-1.ts\n#EXTINF:3.5,\noutput-2.ts\n#EXT-X-ENDLIST"));
        assert!(!super::playlist(12.0).contains("output-2.ts"));
    }
}
