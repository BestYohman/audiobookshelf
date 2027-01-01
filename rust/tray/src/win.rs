//! Small helpers around the functions of Windows
use std::io::Write;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, HWND};
use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const NAME: &str = "Audiobookshelf";
const KEY: &str = r"Software\Audiobookshelf";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().filter(|c| *c != 0).chain([0]).collect()
}

pub fn from_wide(text: &[u16]) -> String {
    String::from_utf16_lossy(&text[..text.iter().position(|c| *c == 0).unwrap_or(text.len())])
}

/// Puts a text into a field of fixed length of a structure
pub fn fill(target: &mut [u16], text: &str) {
    let mut text: Vec<u16> = text.encode_utf16().take(target.len() - 1).collect();
    if text.last().is_some_and(|c| (0xD800..0xDC00).contains(c)) {
        text.pop();
    }
    target[..text.len()].copy_from_slice(&text);
    target[text.len()] = 0;
}

// Registry

fn read(key: &str, name: &str) -> Option<(u32, Vec<u8>)> {
    let (key, name) = (wide(key), wide(name));
    let (mut kind, mut size) = (0u32, 0u32);
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_DWORD;
    // SAFETY: all texts end with 0, and the second call gets as much room as the first one asked for
    unsafe {
        if RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), flags, &mut kind, null_mut(), &mut size) != ERROR_SUCCESS {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        if RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), flags, &mut kind, data.as_mut_ptr().cast(), &mut size) != ERROR_SUCCESS {
            return None;
        }
        data.truncate(size as usize);
        Some((kind, data))
    }
}

fn write(key: &str, name: &str, kind: u32, data: &[u8]) {
    let (wide_key, wide_name) = (wide(key), wide(name));
    let mut handle: HKEY = null_mut();
    // SAFETY: all texts end with 0, and the handle is closed
    let result = unsafe {
        let mut result = RegCreateKeyExW(HKEY_CURRENT_USER, wide_key.as_ptr(), 0, null(), 0, KEY_SET_VALUE, null(), &mut handle, null_mut());
        if result == ERROR_SUCCESS {
            result = RegSetValueExW(handle, wide_name.as_ptr(), 0, kind, data.as_ptr(), data.len() as u32);
            RegCloseKey(handle);
        }
        result
    };
    if result != ERROR_SUCCESS {
        log(&format!("The setting {name} could not be saved: {}", std::io::Error::from_raw_os_error(result as i32)));
    }
}

fn text_of(key: &str, name: &str) -> Option<String> {
    let (kind, data) = read(key, name)?;
    let units: Vec<u16> = data.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
    (kind == REG_SZ).then(|| from_wide(&units))
}

fn write_text(key: &str, name: &str, value: &str) {
    let data: Vec<u8> = wide(value).iter().flat_map(|c| c.to_le_bytes()).collect();
    write(key, name, REG_SZ, &data);
}

pub fn setting(name: &str) -> Option<String> {
    text_of(KEY, name)
}

pub fn set_setting(name: &str, value: &str) {
    write_text(KEY, name, value);
}

/// Switches are on unless they were turned off
pub fn is_on(name: &str) -> bool {
    match read(KEY, name) {
        Some((REG_DWORD, data)) => data.iter().any(|b| *b != 0),
        _ => true,
    }
}

pub fn set_on(name: &str, on: bool) {
    write(KEY, name, REG_DWORD, &u32::from(on).to_le_bytes());
}

/// Start together with Windows
pub fn set_start_at_login(on: bool) {
    if on {
        if let Ok(path) = std::env::current_exe() {
            let value = format!("\"{}\"", path.display());
            if text_of(RUN_KEY, NAME).as_deref() != Some(&value) {
                write_text(RUN_KEY, NAME, &value);
            }
        }
    } else {
        let (key, name) = (wide(RUN_KEY), wide(NAME));
        // SAFETY: both texts end with 0
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) };
    }
}

// Files

fn local_folder() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

pub fn data_folder() -> PathBuf {
    setting("DataDir").filter(|d| !d.trim().is_empty()).map_or_else(|| local_folder().join(NAME), PathBuf::from)
}

/// Writes a line into the log file of this program
pub fn log(text: &str) {
    const MAX: u64 = 2_000_000;
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock();
    let folder = local_folder().join("AudiobookshelfTray");
    let file = folder.join("logfile.txt");
    let _ = std::fs::create_dir_all(&folder);
    if std::fs::metadata(&file).is_ok_and(|m| m.len() > MAX) {
        let _ = std::fs::rename(&file, folder.join("logfile.old.txt"));
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
        // SAFETY: only fills the structure
        let t = unsafe {
            let mut t = std::mem::zeroed();
            GetLocalTime(&mut t);
            t
        };
        let _ = writeln!(file, "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} {text}\r", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds);
    }
}

// Windows

pub fn message(owner: HWND, text: &str, flags: u32) -> i32 {
    let (text, title) = (wide(text), wide(NAME));
    // SAFETY: both texts end with 0
    unsafe { MessageBoxW(owner, text.as_ptr(), title.as_ptr(), flags | MB_SETFOREGROUND) }
}

pub fn show_error(owner: HWND, text: &str) {
    log(text);
    message(owner, text, MB_OK | MB_ICONERROR);
}

pub fn ask(owner: HWND, text: &str) -> bool {
    message(owner, text, MB_YESNO | MB_ICONQUESTION) == IDYES
}

/// Opens an address or a folder
pub fn open(target: &str) {
    let (target, verb) = (wide(target), wide("open"));
    // SAFETY: both texts end with 0
    let result = unsafe { ShellExecuteW(null_mut(), verb.as_ptr(), target.as_ptr(), null(), null(), SW_SHOWNORMAL) };
    if result as usize <= 32 {
        show_error(null_mut(), &format!("Windows could not open {}", from_wide(&target)));
    }
}

pub fn open_folder(folder: &Path) {
    open(&folder.to_string_lossy());
}

pub fn copy_text(owner: HWND, text: &str) -> bool {
    let data = wide(text);
    // SAFETY: the memory is as large as the text. After SetClipboardData it belongs to Windows.
    unsafe {
        if OpenClipboard(owner) == 0 {
            return false;
        }
        EmptyClipboard();
        let memory = GlobalAlloc(GMEM_MOVEABLE, data.len() * 2);
        let target = GlobalLock(memory).cast::<u16>();
        let mut done = false;
        if !target.is_null() {
            std::ptr::copy_nonoverlapping(data.as_ptr(), target, data.len());
            GlobalUnlock(memory);
            done = !SetClipboardData(CF_UNICODETEXT as u32, memory).is_null();
        }
        CloseClipboard();
        done
    }
}
