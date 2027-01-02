//! The process of the server
use crate::app;
use crate::settings::parse_environment;
use crate::win::{data_folder, log, set_setting, setting};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::os::windows::io::{AsHandle, AsRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, CREATE_NO_WINDOW, INFINITE};

pub const DEFAULT_PORT: &str = "13378";
const KEPT_LINES: usize = 2000;
/// The server needs a moment to save what people are listening to. Only if it writes a large book file it takes longer,
/// up to 110 seconds.
const TIME_TO_STOP: u32 = 120_000;

/// The last messages, and how many there were in all
pub static LINES: Mutex<(VecDeque<String>, u64)> = Mutex::new((VecDeque::new(), 0));

pub struct Server {
    process: Child,
    /// The server stops when this is closed, so it also stops when this program crashes
    input: Option<ChildStdin>,
    started: Instant,
}

pub fn port() -> String {
    setting("ServerPort").filter(|p| !p.trim().is_empty()).unwrap_or_else(|| DEFAULT_PORT.into())
}

pub fn address() -> String {
    format!("http://localhost:{}", port().trim())
}

fn add_line(line: String) {
    // "[2027-01-01 12:00:00.000] INFO: [Server] Init v2.40.0 on windows x86_64"
    if let Some(version) = line.split_once("[Server] Init ").and_then(|(_, rest)| rest.split_whitespace().next()).filter(|v| v.starts_with('v')) {
        set_setting("ServerVersion", version);
    }
    log(&format!("Server: {line}"));
    {
        let mut lines = LINES.lock().unwrap_or_else(|e| e.into_inner());
        if lines.0.len() >= KEPT_LINES {
            lines.0.pop_front();
        }
        lines.0.push_back(line);
        lines.1 += 1;
    }
    app::lines_arrived();
}

fn follow(stream: impl Read + Send + 'static) {
    std::thread::spawn(move || {
        let mut reader = BufReader::with_capacity(4096, stream);
        let mut line = vec![];
        while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
            let text = String::from_utf8_lossy(&line).trim_end().to_string();
            if !text.is_empty() {
                add_line(text);
            }
            line.clear();
        }
    });
}

impl Server {
    pub fn start() -> Result<Server, String> {
        let program = std::env::current_exe().map_err(|e| e.to_string())?.with_file_name("audiobookshelf.exe");
        if !program.exists() {
            return Err(format!("The server was not found at {}. Please install Audiobookshelf again.", program.display()));
        }
        let data = data_folder();
        std::fs::create_dir_all(&data).map_err(|e| format!("The data folder {} can not be used: {e}", data.display()))?;
        set_setting("DataDir", &data.to_string_lossy());
        let variables = parse_environment(&setting("Environment").unwrap_or_default()).map_err(|e| format!("{e}\n\nThe server was not started. You can correct this in the settings."))?;
        if !variables.is_empty() {
            log(&format!("Environment variables from the settings: {}", variables.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ")));
        }
        let mut process = Command::new(&program)
            .args(["-p", port().trim(), "--config"])
            .arg(data.join("config"))
            .arg("--metadata")
            .arg(data.join("metadata"))
            .args(["--source", "windows"])
            .envs(variables)
            .env("STOP_WHEN_INPUT_CLOSES", "1")
            .current_dir(program.parent().unwrap_or(&data))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("The server could not be started: {e}"))?;
        log(&format!("Started the server as process {}", process.id()));
        let input = process.stdin.take();
        if let Some(stream) = process.stdout.take() {
            follow(stream);
        }
        if let Some(stream) = process.stderr.take() {
            follow(stream);
        }
        let id = process.id();
        let handle: OwnedHandle = process.as_handle().try_clone_to_owned().map_err(|e| e.to_string())?;
        std::thread::spawn(move || {
            let mut code = 0;
            // SAFETY: this thread owns the handle
            unsafe {
                WaitForSingleObject(handle.as_raw_handle().cast(), INFINITE);
                GetExitCodeProcess(handle.as_raw_handle().cast(), &mut code);
            }
            app::server_ended(id, code);
        });
        Ok(Server { process, input, started: Instant::now() })
    }

    pub fn id(&self) -> u32 {
        self.process.id()
    }

    pub fn has_run_for(&self) -> Duration {
        self.started.elapsed()
    }

    /// Lets the server finish its work, and waits for it
    pub fn stop(mut self) {
        drop(self.input.take());
        // SAFETY: the handle is open as long as `process` exists
        if unsafe { WaitForSingleObject(self.process.as_raw_handle().cast(), TIME_TO_STOP) } != 0 {
            log("The server did not stop by itself and is ended now");
            let _ = self.process.kill();
        }
        match self.process.wait() {
            Ok(status) => log(&format!("The server stopped ({status})")),
            Err(err) => log(&format!("The server could not be stopped: {err}")),
        }
    }
}
