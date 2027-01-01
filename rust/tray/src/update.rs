//! Updates. They only come from the releases of this fork.
use crate::settings::{newest_release, Release};
use crate::win::{log, wide};
use std::io::Write;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Networking::WinHttp::*;
use windows_sys::Win32::Security::Cryptography::*;

pub const PAGE: &str = "https://github.com/BestYohman/audiobookshelf";
const RELEASES: &str = "https://api.github.com/repos/BestYohman/audiobookshelf/releases?per_page=20";
/// The tests of this repository use a server of their own
const TEST_VARIABLE: &str = "AUDIOBOOKSHELF_TEST_RELEASES";

struct Handle(*mut core::ffi::c_void);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle belongs to this value
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

fn problem(what: &str) -> String {
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(12002) => format!("{what}: the time is up"),
        Some(12007) => format!("{what}: the address was not found. Is this computer online?"),
        Some(12029 | 12030) => format!("{what}: no connection"),
        _ => format!("{what}: {err}"),
    }
}

/// Loads an address and gives the content to `take` piece by piece
fn load(url: &str, mut take: impl FnMut(&[u8]) -> Result<(), String>) -> Result<(), String> {
    let rest = url.strip_prefix("https://").map(|r| (true, r)).or_else(|| url.strip_prefix("http://").map(|r| (false, r)));
    let (secure, rest) = rest.ok_or("This is not an address of the internet")?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = host.split_once(':').map_or((host, if secure { 443 } else { 80 }), |(h, p)| (h, p.parse().unwrap_or(443)));
    let open = |handle: *mut core::ffi::c_void, what: &str| if handle.is_null() { Err(problem(what)) } else { Ok(Handle(handle)) };
    let (agent, host, path, get) = (wide(&format!("AudiobookshelfTray/{}", env!("CARGO_PKG_VERSION"))), wide(host), wide(&format!("/{path}")), wide("GET"));
    // SAFETY: all texts end with 0, and the handles live until the end of the function
    unsafe {
        let session = open(WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null(), null(), 0), "No connection")?;
        WinHttpSetTimeouts(session.0, 15_000, 15_000, 30_000, 30_000);
        let connection = open(WinHttpConnect(session.0, host.as_ptr(), port, 0), "No connection")?;
        let request = open(WinHttpOpenRequest(connection.0, get.as_ptr(), path.as_ptr(), null(), null(), null(), if secure { WINHTTP_FLAG_SECURE } else { 0 }), "No connection")?;
        if WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0) == 0 || WinHttpReceiveResponse(request.0, null_mut()) == 0 {
            return Err(problem("No answer"));
        }
        let (mut status, mut size) = (0u32, 4u32);
        WinHttpQueryHeaders(request.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, null(), (&raw mut status).cast(), &mut size, null_mut());
        match status {
            200 => {}
            403 | 429 => return Err("GitHub answers only a limited number of times in an hour. Please try again later".into()),
            _ => return Err(format!("The answer was {status}")),
        }
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let mut count = 0u32;
            if WinHttpReadData(request.0, buffer.as_mut_ptr().cast(), buffer.len() as u32, &mut count) == 0 {
                return Err(problem("The connection was lost"));
            }
            if count == 0 {
                return Ok(());
            }
            take(&buffer[..count as usize])?;
        }
    }
}

/// The newest release, if there is one
pub fn find() -> Result<Option<Release>, String> {
    let test = std::env::var(TEST_VARIABLE).ok();
    let mut answer = vec![];
    load(test.as_deref().unwrap_or(RELEASES), |part| {
        answer.extend_from_slice(part);
        if answer.len() > 10_000_000 { Err("The answer is too long".into()) } else { Ok(()) }
    })?;
    let mut text = String::from_utf8_lossy(&answer).into_owned();
    if test.is_some() {
        text = text.replace("\"http://", "\"https://http://");
    }
    let value = serde_json::from_str(&text).map_err(|_| "The answer was not understood".to_string())?;
    let mut release = newest_release(&value);
    if let Some(release) = release.as_mut().filter(|_| test.is_some()) {
        release.url = release.url.replace("https://http://", "http://");
    }
    Ok(release)
}

struct Sha256(BCRYPT_HASH_HANDLE);

impl Sha256 {
    fn new() -> Result<Sha256, String> {
        let mut handle = null_mut();
        // SAFETY: fills the handle
        match unsafe { BCryptCreateHash(BCRYPT_SHA256_ALG_HANDLE, &mut handle, null_mut(), 0, null(), 0, 0) } {
            0 => Ok(Sha256(handle)),
            code => Err(format!("The checksum can not be worked out ({code:x})")),
        }
    }

    fn add(&mut self, data: &[u8]) {
        // SAFETY: the length is the one of the data
        unsafe { BCryptHashData(self.0, data.as_ptr(), data.len() as u32, 0) };
    }

    fn finish(self) -> String {
        let mut out = [0u8; 32];
        // SAFETY: a SHA-256 has 32 bytes
        unsafe { BCryptFinishHash(self.0, out.as_mut_ptr(), 32, 0) };
        out.iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl Drop for Sha256 {
    fn drop(&mut self) {
        // SAFETY: the handle belongs to this value
        unsafe { BCryptDestroyHash(self.0) };
    }
}

/// Loads the installer, and checks that it arrived complete
pub fn download(release: &Release) -> Result<PathBuf, String> {
    let folder = std::env::temp_dir().join("Audiobookshelf");
    std::fs::create_dir_all(&folder).map_err(|e| format!("{} can not be made: {e}", folder.display()))?;
    // Installers of earlier updates
    for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with("AudiobookshelfInstaller") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let target = folder.join(&release.file);
    let part = target.with_extension("part");
    let mut file = std::fs::File::create(&part).map_err(|e| format!("{} can not be written: {e}", part.display()))?;
    let (mut size, mut sha) = (0u64, Sha256::new()?);
    let result = load(&release.url, |data| {
        size += data.len() as u64;
        sha.add(data);
        file.write_all(data).map_err(|e| format!("{} can not be written: {e}", part.display()))
    });
    drop(file);
    let sum = sha.finish();
    log(&format!("Loaded {} with {size} bytes, SHA-256 {sum}", release.url));
    let result = result.and_then(|()| {
        if (release.size > 0 && release.size != size) || release.sha256.as_ref().is_some_and(|wanted| *wanted != sum) {
            return Err("The file did not arrive complete".into());
        }
        std::fs::rename(&part, &target).map_err(|e| format!("{} can not be written: {e}", target.display()))
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result.map(|()| target)
}
