//! The icon, its menu, and what happens when something in it is chosen
use crate::server::{address, Server};
use crate::settings::{is_newer, Release};
use crate::win::*;
use crate::{dialogs, update};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// The installer looks for a window with this title to close it
const TITLE: &str = "AudiobookshelfTray";
const CLASS: &str = "AudiobookshelfTrayWindow";

const WM_ICON: u32 = WM_APP + 1;
const WM_LINES: u32 = WM_APP + 2;
const WM_ENDED: u32 = WM_APP + 3;
const WM_FOUND: u32 = WM_APP + 4;
const WM_LOADED: u32 = WM_APP + 5;
const WM_OPEN: u32 = WM_APP + 6;

/// Enter or the space bar on the icon
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;

const TIMER_ICON: usize = 1;
const TIMER_UPDATE: usize = 2;
const MINUTE: u32 = 60_000;

const OPEN: usize = 1;
const AT_LOGIN: usize = 2;
const AUTO_UPDATE: usize = 3;
const SETTINGS: usize = 4;
const STOP: usize = 5;
const START: usize = 6;
const LOGS: usize = 7;
const ABOUT: usize = 8;
const CHECK: usize = 9;
const EXIT: usize = 10;

static WINDOW: AtomicIsize = AtomicIsize::new(0);
/// There is already a message on its way about new lines
static LINES_ON_THE_WAY: AtomicBool = AtomicBool::new(false);

thread_local! {
    static SERVER: RefCell<Option<Server>> = const { RefCell::new(None) };
    static ICON_SHOWN: Cell<bool> = const { Cell::new(false) };
    /// A search for an update, a question about it or a download is going on
    static UPDATING: Cell<bool> = const { Cell::new(false) };
    /// The version that the user did not want
    static DECLINED: RefCell<String> = const { RefCell::new(String::new()) };
    static INSTALLER: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    /// The last notification was about a problem
    static PROBLEM_SHOWN: Cell<bool> = const { Cell::new(false) };
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
    static LAST_KEY: Cell<Option<Instant>> = const { Cell::new(None) };
}

fn window() -> HWND {
    WINDOW.load(Ordering::Acquire) as HWND
}

fn post(message: u32, a: usize, b: isize) -> bool {
    // SAFETY: only passes numbers. The receiver knows what they mean.
    !window().is_null() && unsafe { PostMessageW(window(), message, a, b) } != 0
}

/// Sends a value to the window. It is freed there.
fn post_value<T>(message: u32, a: usize, value: T) {
    let value = Box::into_raw(Box::new(value));
    if !post(message, a, value as isize) {
        // SAFETY: nobody else got it
        drop(unsafe { Box::from_raw(value) });
    }
}

// Called by other threads

pub fn lines_arrived() {
    if !LINES_ON_THE_WAY.swap(true, Ordering::AcqRel) && !post(WM_LINES, 0, 0) {
        LINES_ON_THE_WAY.store(false, Ordering::Release);
    }
}

pub fn server_ended(id: u32, code: u32) {
    post(WM_ENDED, id as usize, code as isize);
}

// The server

pub fn is_running() -> bool {
    SERVER.with_borrow(|s| s.is_some())
}

fn start_process() -> bool {
    match Server::start() {
        Ok(server) => SERVER.set(Some(server)),
        Err(problem) => {
            show_error(null_mut(), &problem);
            return false;
        }
    }
    true
}

fn start_server() {
    if !is_running() && start_process() {
        balloon("The server was started", NIIF_INFO);
    }
}

fn stop_server() {
    if let Some(server) = SERVER.take() {
        server.stop();
    }
}

pub fn restart_server() {
    stop_server();
    start_server();
}

fn open_page() {
    if is_running() || ask(null_mut(), "The server is not running. Do you want to start it?") {
        start_server();
        if is_running() {
            open(&address());
        }
    }
}

// The icon

fn icon_data() -> NOTIFYICONDATAW {
    // SAFETY: a structure of numbers, for which 0 is allowed
    let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = window();
    data.uID = 1;
    data
}

fn show_icon() {
    let mut data = icon_data();
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    data.uCallbackMessage = WM_ICON;
    fill(&mut data.szTip, NAME);
    // SAFETY: the structure is complete, and the icon is part of this program
    unsafe {
        let size = GetSystemMetrics(SM_CXSMICON);
        data.hIcon = LoadImageW(GetModuleHandleW(null()), 1 as *const u16, IMAGE_ICON, size, size, LR_SHARED);
        let shown = Shell_NotifyIconW(NIM_ADD, &data) != 0 || Shell_NotifyIconW(NIM_MODIFY, &data) != 0;
        if shown {
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            Shell_NotifyIconW(NIM_SETVERSION, &data);
            KillTimer(window(), TIMER_ICON);
        } else {
            // Right after signing in the taskbar is not always ready
            SetTimer(window(), TIMER_ICON, 2000, None);
        }
        ICON_SHOWN.set(shown);
    }
}

fn hide_icon() {
    // SAFETY: the structure names the icon
    unsafe { Shell_NotifyIconW(NIM_DELETE, &icon_data()) };
    ICON_SHOWN.set(false);
}

fn balloon(text: &str, kind: NOTIFY_ICON_INFOTIP_FLAGS) {
    log(text);
    PROBLEM_SHOWN.set(kind == NIIF_ERROR);
    if ICON_SHOWN.get() {
        let mut data = icon_data();
        data.uFlags = NIF_INFO | NIF_SHOWTIP;
        data.dwInfoFlags = kind;
        fill(&mut data.szInfoTitle, NAME);
        fill(&mut data.szInfo, text);
        // SAFETY: the structure is complete
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }
}

fn show_menu(x: i32, y: i32) {
    let running = is_running();
    let checked = |on: bool| if on { MF_CHECKED } else { 0 };
    let usable = |on: bool| if on { 0 } else { MF_GRAYED };
    let entries: &[(usize, &str, u32)] = &[
        (OPEN, "&Open Audiobookshelf...", 0),
        (AT_LOGIN, "Start Audiobookshelf at &Login", checked(is_on("StartAtLogin"))),
        (AUTO_UPDATE, "A&utomatically Check for Updates", checked(is_on("AutoCheckForUpdates"))),
        (SETTINGS, "S&ettings...", 0),
        (0, "", MF_SEPARATOR),
        (STOP, "S&top Server", usable(running)),
        (START, "&Start Server", usable(!running)),
        (LOGS, "Server &Messages...", 0),
        (0, "", MF_SEPARATOR),
        (ABOUT, "&About Audiobookshelf...", 0),
        (CHECK, "&Check for Updates...", usable(!UPDATING.get())),
        (0, "", MF_SEPARATOR),
        (EXIT, "E&xit", 0),
    ];
    // SAFETY: the menu is destroyed after it was used
    let chosen = unsafe {
        let menu = CreatePopupMenu();
        for (id, text, flags) in entries {
            AppendMenuW(menu, *flags | MF_STRING, *id, wide(text).as_ptr());
        }
        SetMenuDefaultItem(menu, OPEN as u32, 0);
        // Without this the menu stays open when one clicks somewhere else
        SetForegroundWindow(window());
        let side = if GetSystemMetrics(SM_MENUDROPALIGNMENT) != 0 { TPM_RIGHTALIGN } else { TPM_LEFTALIGN };
        let chosen = TrackPopupMenuEx(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | side, x, y, window(), null());
        PostMessageW(window(), WM_NULL, 0, 0);
        DestroyMenu(menu);
        chosen as usize
    };
    choose(chosen);
}

fn choose(entry: usize) {
    match entry {
        OPEN => open_page(),
        AT_LOGIN => {
            let on = !is_on("StartAtLogin");
            set_on("StartAtLogin", on);
            set_start_at_login(on);
        }
        AUTO_UPDATE => {
            let on = !is_on("AutoCheckForUpdates");
            set_on("AutoCheckForUpdates", on);
            if on {
                look_for_update(false);
            }
        }
        SETTINGS => dialogs::show_settings(),
        STOP => {
            stop_server();
            balloon("The server was stopped", NIIF_INFO);
        }
        START => start_server(),
        LOGS => dialogs::show_logs(),
        ABOUT => dialogs::show_about(),
        CHECK => look_for_update(true),
        EXIT => quit(),
        _ => {}
    }
}

// Updates

fn next_check(minutes: u32) {
    // SAFETY: a timer of this window
    unsafe { SetTimer(window(), TIMER_UPDATE, minutes * MINUTE, None) };
}

fn look_for_update(asked: bool) {
    if UPDATING.replace(true) {
        return;
    }
    std::thread::spawn(move || post_value(WM_FOUND, usize::from(asked), update::find()));
}

fn update_found(asked: bool, found: Result<Option<Release>, String>) {
    let installed = env!("CARGO_PKG_VERSION");
    next_check(if found.is_ok() { 24 * 60 } else { 60 });
    match found {
        Err(problem) => {
            log(&format!("Could not look for updates. {problem}"));
            if asked {
                message(null_mut(), &format!("Audiobookshelf could not look for updates.\n{problem}."), MB_OK | MB_ICONWARNING);
            }
        }
        Ok(Some(release)) if is_newer(&release.version, installed) => {
            log(&format!("Version {} is available. Installed is v{installed}", release.version));
            let wanted = asked || DECLINED.with_borrow(|d| *d != release.version);
            if wanted && ask(null_mut(), &format!("Version {} of Audiobookshelf is available. You have v{installed}.\n\nDo you want to install it now? The server stops for about a minute.", release.version)) {
                balloon(&format!("Version {} is being loaded", release.version), NIIF_INFO);
                std::thread::spawn(move || post_value(WM_LOADED, 0, update::download(&release)));
                return;
            }
            DECLINED.set(release.version);
        }
        Ok(_) => {
            log("There is no newer version");
            if asked {
                message(null_mut(), &format!("You have the newest version, v{installed}."), MB_OK | MB_ICONINFORMATION);
            }
        }
    }
    UPDATING.set(false);
}

fn update_loaded(result: Result<PathBuf, String>) {
    UPDATING.set(false);
    match result {
        Ok(installer) => {
            log(&format!("Installing {}", installer.display()));
            INSTALLER.set(Some(installer));
            quit();
        }
        Err(problem) => show_error(null_mut(), &format!("The update could not be loaded.\n{problem}.\n\nNothing was changed.")),
    }
}

// The window that receives everything. Nobody sees it.

fn quit() {
    hide_icon();
    dialogs::close_all();
    stop_server();
    // SAFETY: closes the window of this thread
    unsafe { DestroyWindow(window()) };
}

/// Takes back a value from `post_value`
unsafe fn value<T>(pointer: LPARAM) -> T {
    *Box::from_raw(pointer as *mut T)
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        WM_ICON => match (lparam & 0xFFFF) as u32 {
            WM_CONTEXTMENU => show_menu((wparam & 0xFFFF) as i16 as i32, ((wparam >> 16) & 0xFFFF) as i16 as i32),
            WM_LBUTTONDBLCLK => open_page(),
            // Windows reports Enter twice
            NIN_KEYSELECT if LAST_KEY.replace(Some(Instant::now())).is_none_or(|t| t.elapsed() > Duration::from_millis(700)) => open_page(),
            NIN_BALLOONUSERCLICK if PROBLEM_SHOWN.get() => dialogs::show_logs(),
            NIN_BALLOONUSERCLICK => open_page(),
            _ => {}
        },
        WM_LINES => {
            LINES_ON_THE_WAY.store(false, Ordering::Release);
            dialogs::update_logs();
        }
        WM_ENDED => {
            let current = SERVER.with_borrow(|s| s.as_ref().filter(|s| s.id() as usize == wparam).map(Server::has_run_for));
            if let Some(time) = current {
                SERVER.set(None);
                match lparam {
                    0 => balloon("The server has ended", NIIF_INFO),
                    // If it ends again soon after this, it would not help
                    code if time > Duration::from_secs(600) => {
                        log(&format!("The server has ended after {} minutes with code {code}", time.as_secs() / 60));
                        if start_process() {
                            balloon("The server has ended because of a problem and was started again. \"Server Messages\" in the menu says more.", NIIF_ERROR);
                        }
                    }
                    code => balloon(&format!("The server has ended because of a problem (code {code}). \"Server Messages\" in the menu says more."), NIIF_ERROR),
                }
            }
        }
        WM_FOUND => update_found(wparam != 0, value(lparam)),
        WM_LOADED => update_loaded(value(lparam)),
        WM_OPEN => open_page(),
        WM_TIMER if wparam == TIMER_ICON => show_icon(),
        WM_TIMER if wparam == TIMER_UPDATE => {
            if is_on("AutoCheckForUpdates") {
                look_for_update(false);
            } else {
                next_check(24 * 60);
            }
        }
        WM_CLOSE => quit(),
        // Windows shuts down or the user signs out
        WM_QUERYENDSESSION => {
            // Windows shows this if it takes longer
            ShutdownBlockReasonCreate(window, wide("Audiobookshelf saves the last changes").as_ptr());
            return 1;
        }
        WM_ENDSESSION => {
            if wparam != 0 {
                stop_server();
            }
            ShutdownBlockReasonDestroy(window);
        }
        WM_DESTROY => PostQuitMessage(0),
        _ if message != 0 && message == TASKBAR_CREATED.get() => show_icon(),
        _ => return DefWindowProcW(window, message, wparam, lparam),
    }
    0
}

/// A second start opens the page of the first one
fn is_second() -> bool {
    let (name, title) = (wide(TITLE), wide(TITLE));
    // SAFETY: the texts end with 0. The mutex stays until the program ends.
    unsafe {
        CreateMutexW(null(), 1, name.as_ptr());
        if GetLastError() != ERROR_ALREADY_EXISTS {
            return false;
        }
        let first = FindWindowW(wide(CLASS).as_ptr(), title.as_ptr());
        if first.is_null() {
            message(null_mut(), "Audiobookshelf is already running. Its icon is next to the clock.", MB_OK | MB_ICONINFORMATION);
        } else {
            AllowSetForegroundWindow(ASFW_ANY);
            PostMessageW(first, WM_OPEN, 0, 0);
        }
    }
    true
}

pub fn run() {
    std::panic::set_hook(Box::new(|info| log(&format!("Problem in the program: {info}"))));
    if is_second() {
        return;
    }
    log(&format!("=== Audiobookshelf v{} ===", env!("CARGO_PKG_VERSION")));
    // SAFETY: the texts and structures live until the calls are done
    unsafe {
        CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        let module = GetModuleHandleW(null());
        let (class, title) = (wide(CLASS), wide(TITLE));
        let info = WNDCLASSW { lpfnWndProc: Some(window_proc), hInstance: module, lpszClassName: class.as_ptr(), hIcon: LoadIconW(module, 1 as *const u16), ..std::mem::zeroed() };
        RegisterClassW(&info);
        TASKBAR_CREATED.set(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()));
        let window = CreateWindowExW(WS_EX_TOOLWINDOW, class.as_ptr(), title.as_ptr(), WS_POPUP, 0, 0, 0, 0, null_mut(), null_mut(), module, null());
        if window.is_null() {
            show_error(null_mut(), "Audiobookshelf could not be started.");
            return;
        }
        WINDOW.store(window as isize, Ordering::Release);
        show_icon();
        set_start_at_login(is_on("StartAtLogin"));
        set_on("SettingsMigrated", true);
        start_server();
        // The network needs a moment after signing in
        next_check(1);
        let mut message: MSG = std::mem::zeroed();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            if !dialogs::handle_message(&message) {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
    WINDOW.store(0, Ordering::Release);
    if let Some(installer) = INSTALLER.take() {
        if let Err(err) = std::process::Command::new(&installer).arg("/SILENT").spawn() {
            show_error(null_mut(), &format!("The installer {} could not be started: {err}", installer.display()));
        }
    }
    log("=== The program has ended ===");
}
