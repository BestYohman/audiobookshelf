//! The windows: settings, and the messages of the server. Their form is in app.rc.
use crate::server::{port, LINES};
use crate::settings::{parse_environment, parse_port};
use crate::win::*;
use crate::{app, update};
use std::cell::Cell;
use std::path::Path;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{GetDC, GetTextExtentPoint32W, ReleaseDC, SelectObject};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, SetFocus, VK_CONTROL};
use windows_sys::Win32::UI::Shell::{SHBrowseForFolderW, SHGetPathFromIDListW, BFFM_INITIALIZED, BFFM_SETSELECTIONW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const IDD_SETTINGS: u16 = 100;
const IDD_LOGS: u16 = 101;
const IDC_PORT: i32 = 1001;
const IDC_FOLDER: i32 = 1002;
const IDC_BROWSE: i32 = 1003;
const IDC_ENVIRONMENT: i32 = 1004;
const IDC_LINES: i32 = 1010;
const IDC_COPY: i32 = 1011;
const IDC_COPY_ALL: i32 = 1012;
const IDC_OPEN_FOLDER: i32 = 1013;

fn resource(id: u16) -> *const u16 {
    id as usize as *const u16
}

fn field(window: HWND, id: i32) -> String {
    // SAFETY: the buffer is as long as it says
    unsafe {
        let control = GetDlgItem(window, id);
        let mut text = vec![0u16; GetWindowTextLengthW(control) as usize + 1];
        GetWindowTextW(control, text.as_mut_ptr(), text.len() as i32);
        from_wide(&text)
    }
}

fn set_field(window: HWND, id: i32, text: &str) {
    let text = wide(text);
    // SAFETY: the text ends with 0
    unsafe { SetDlgItemTextW(window, id, text.as_ptr()) };
}

fn focus(window: HWND, id: i32) {
    // SAFETY: only uses controls of this window
    unsafe { SendMessageW(window, WM_NEXTDLGCTL, GetDlgItem(window, id) as usize, 1) };
}

fn set_icon(window: HWND) {
    // SAFETY: the icon is part of this program
    unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        for (kind, size) in [(ICON_BIG, SM_CXICON), (ICON_SMALL, SM_CXSMICON)] {
            let size = GetSystemMetrics(size);
            SendMessageW(window, WM_SETICON, kind as usize, LoadImageW(module, resource(1), IMAGE_ICON, size, size, LR_SHARED) as isize);
        }
    }
}

// Settings

thread_local! {
    static SETTINGS: Cell<HWND> = const { Cell::new(null_mut()) };
    static LOGS: Cell<HWND> = const { Cell::new(null_mut()) };
    /// Number of the last message in the window
    static SHOWN: Cell<u64> = const { Cell::new(0) };
    static WIDTH: Cell<i32> = const { Cell::new(0) };
}

pub fn show_settings() {
    let open = SETTINGS.get();
    // SAFETY: the dialog is part of this program
    unsafe {
        if open.is_null() {
            DialogBoxParamW(GetModuleHandleW(std::ptr::null()), resource(IDD_SETTINGS), null_mut(), Some(settings_proc), 0);
            SETTINGS.set(null_mut());
        } else {
            SetForegroundWindow(open);
        }
    }
}

unsafe extern "system" fn settings_proc(window: HWND, message: u32, wparam: WPARAM, _: LPARAM) -> isize {
    match message {
        WM_INITDIALOG => {
            SETTINGS.set(window);
            set_icon(window);
            set_field(window, IDC_PORT, port().trim());
            set_field(window, IDC_FOLDER, &data_folder().to_string_lossy());
            SendDlgItemMessageW(window, IDC_ENVIRONMENT, 0x00C5 /* EM_SETLIMITTEXT */, 40_000, 0);
            set_field(window, IDC_ENVIRONMENT, &setting("Environment").unwrap_or_default());
            SetForegroundWindow(window);
            1
        }
        WM_COMMAND => {
            match (wparam & 0xFFFF) as i32 {
                IDOK => {
                    if save_settings(window) {
                        EndDialog(window, 1);
                    }
                }
                IDCANCEL => {
                    EndDialog(window, 0);
                }
                IDC_BROWSE => {
                    if let Some(folder) = choose_folder(window, &field(window, IDC_FOLDER)) {
                        set_field(window, IDC_FOLDER, &folder);
                    }
                }
                _ => return 0,
            }
            1
        }
        _ => 0,
    }
}

/// Returns if the window can be closed
fn save_settings(window: HWND) -> bool {
    let refuse = |id: i32, text: &str| {
        message(window, text, MB_OK | MB_ICONERROR);
        focus(window, id);
        false
    };
    let Some(new_port) = parse_port(&field(window, IDC_PORT)) else { return refuse(IDC_PORT, "The port has to be a number from 1 to 65535.") };
    let environment = field(window, IDC_ENVIRONMENT);
    if let Err(problem) = parse_environment(&environment) {
        return refuse(IDC_ENVIRONMENT, &problem);
    }
    let folder = field(window, IDC_FOLDER).trim().to_string();
    let (old, new) = (data_folder(), Path::new(&folder));
    if !new.is_absolute() {
        return refuse(IDC_FOLDER, "The data folder needs a full path, such as D:\\Audiobookshelf.");
    }
    if !new.is_dir() {
        if !ask(window, &format!("The folder {folder} does not exist. Do you want to make it?")) {
            focus(window, IDC_FOLDER);
            return false;
        }
        if let Err(err) = std::fs::create_dir_all(new) {
            return refuse(IDC_FOLDER, &format!("The folder could not be made: {err}"));
        }
    }
    let has_data = |folder: &Path| folder.join("config").join("absdatabase.sqlite").exists();
    if new != old && has_data(&old) && !has_data(new) {
        let text = format!(
            "There is no data of Audiobookshelf in {folder}. The server would start empty, without your libraries and users.\n\nYour data stays in {}. To move it, exit Audiobookshelf first and copy the folders \"config\" and \"metadata\".\n\nDo you want to use the new folder anyway?",
            old.display()
        );
        if !ask(window, &text) {
            focus(window, IDC_FOLDER);
            return false;
        }
    }
    let new_port = new_port.to_string();
    if new == old && new_port == port().trim() && environment == setting("Environment").unwrap_or_default() {
        return true;
    }
    set_setting("ServerPort", &new_port);
    set_setting("DataDir", &folder);
    set_setting("Environment", &environment);
    log("The settings were changed");
    let running = app::is_running();
    let question = if running { "The server has to start again to use the new settings. Do you want that now?" } else { "Do you want to start the server now?" };
    if ask(window, question) {
        app::restart_server();
    }
    true
}

unsafe extern "system" fn browse_proc(window: HWND, message: u32, _: LPARAM, start: LPARAM) -> i32 {
    if message == BFFM_INITIALIZED && start != 0 {
        SendMessageW(window, BFFM_SETSELECTIONW, 1, start);
    }
    0
}

fn choose_folder(owner: HWND, current: &str) -> Option<String> {
    let (title, start) = (wide("The folder for the data of Audiobookshelf (database, covers, backups)"), wide(current));
    let mut name = [0u16; 260];
    let info = BROWSEINFOW {
        hwndOwner: owner,
        pidlRoot: null_mut(),
        pszDisplayName: name.as_mut_ptr(),
        lpszTitle: title.as_ptr(),
        ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
        lpfn: Some(browse_proc),
        lParam: start.as_ptr() as isize,
        iImage: 0,
    };
    // SAFETY: the texts live until the window is closed, and the result has room for a path
    unsafe {
        let chosen = SHBrowseForFolderW(&info);
        if chosen.is_null() {
            return None;
        }
        let mut path = [0u16; 1024];
        let found = SHGetPathFromIDListW(chosen, path.as_mut_ptr()) != 0;
        CoTaskMemFree(chosen.cast());
        found.then(|| from_wide(&path)).filter(|p| !p.is_empty())
    }
}

// Messages of the server

pub fn show_logs() {
    let open = LOGS.get();
    // SAFETY: the dialog is part of this program
    unsafe {
        if open.is_null() {
            SHOWN.set(0);
            WIDTH.set(0);
            let window = CreateDialogParamW(GetModuleHandleW(std::ptr::null()), resource(IDD_LOGS), null_mut(), Some(logs_proc), 0);
            LOGS.set(window);
            ShowWindow(window, SW_SHOWNORMAL);
            SetForegroundWindow(window);
        } else {
            if IsIconic(open) != 0 {
                ShowWindow(open, SW_RESTORE);
            }
            SetForegroundWindow(open);
        }
    }
}

/// Adds the messages that are new. What is selected stays selected.
pub fn update_logs() {
    let window = LOGS.get();
    if window.is_null() {
        return;
    }
    let (new, total) = {
        let lines = LINES.lock().unwrap_or_else(|e| e.into_inner());
        let count = (lines.1 - SHOWN.get()).min(lines.0.len() as u64) as usize;
        (lines.0.iter().skip(lines.0.len() - count).cloned().collect::<Vec<_>>(), lines.1)
    };
    SHOWN.set(total);
    if new.is_empty() {
        return;
    }
    // SAFETY: only uses the list of this window, and texts that end with 0
    unsafe {
        let list = GetDlgItem(window, IDC_LINES);
        let send = |message: u32, a: usize, b: isize| SendMessageW(list, message, a, b);
        let mut client: RECT = std::mem::zeroed();
        GetClientRect(list, &mut client);
        let visible = (client.bottom as isize / send(LB_GETITEMHEIGHT, 0, 0).max(1)).max(1);
        let at_end = send(LB_GETTOPINDEX, 0, 0) + visible >= send(LB_GETCOUNT, 0, 0);
        send(WM_SETREDRAW, 0, 0);
        let dc = GetDC(list);
        let font = SelectObject(dc, send(WM_GETFONT, 0, 0) as _);
        for line in &new {
            let text = wide(line);
            send(LB_ADDSTRING, 0, text.as_ptr() as isize);
            let mut size = std::mem::zeroed();
            GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32 - 1, &mut size);
            WIDTH.set(WIDTH.get().max(size.cx + 12));
        }
        SelectObject(dc, font);
        ReleaseDC(list, dc);
        while send(LB_GETCOUNT, 0, 0) > 4000 {
            send(LB_DELETESTRING, 0, 0);
        }
        send(LB_SETHORIZONTALEXTENT, WIDTH.get() as usize, 0);
        if at_end {
            send(LB_SETTOPINDEX, (send(LB_GETCOUNT, 0, 0) - 1).max(0) as usize, 0);
        }
        send(WM_SETREDRAW, 1, 0);
        windows_sys::Win32::Graphics::Gdi::InvalidateRect(list, std::ptr::null(), 1);
    }
}

fn lines_of(window: HWND, all: bool) -> String {
    let mut out = String::new();
    // SAFETY: each buffer is as long as the list says
    unsafe {
        let list = GetDlgItem(window, IDC_LINES);
        for i in 0..SendMessageW(list, LB_GETCOUNT, 0, 0) as usize {
            if all || SendMessageW(list, LB_GETSEL, i, 0) > 0 {
                let mut text = vec![0u16; SendMessageW(list, LB_GETTEXTLEN, i, 0).max(0) as usize + 1];
                SendMessageW(list, LB_GETTEXT, i, text.as_mut_ptr() as isize);
                out.push_str(&from_wide(&text));
                out.push_str("\r\n");
            }
        }
    }
    out
}

fn copy(window: HWND, all: bool) {
    let text = lines_of(window, all);
    if text.is_empty() {
        message(window, if all { "There are no messages yet." } else { "No message is selected." }, MB_OK | MB_ICONINFORMATION);
    } else if !copy_text(window, &text) {
        message(window, "The messages could not be copied. Please try again.", MB_OK | MB_ICONERROR);
    }
}

/// The controls keep their distance to the edges
fn arrange(window: HWND) {
    // SAFETY: only moves controls of this window
    unsafe {
        let mut client: RECT = std::mem::zeroed();
        GetClientRect(window, &mut client);
        let mut unit = RECT { left: 8, top: 18, right: 0, bottom: 7 };
        MapDialogRect(window, &mut unit);
        let (gap, list_top, below) = (unit.left, unit.top, unit.bottom);
        let place = |id: i32, from_right: bool, mut left: i32| -> i32 {
            let control = GetDlgItem(window, id);
            let mut area: RECT = std::mem::zeroed();
            GetWindowRect(control, &mut area);
            let (width, height) = (area.right - area.left, area.bottom - area.top);
            if from_right {
                left = client.right - gap - width;
            }
            SetWindowPos(control, null_mut(), left, client.bottom - below - height, width, height, SWP_NOZORDER | SWP_NOACTIVATE);
            left + width + gap
        };
        let mut left = gap;
        for id in [IDC_COPY, IDC_COPY_ALL, IDC_OPEN_FOLDER] {
            left = place(id, false, left);
        }
        place(IDCANCEL, true, 0);
        let mut area: RECT = std::mem::zeroed();
        GetWindowRect(GetDlgItem(window, IDCANCEL), &mut area);
        let bottom = client.bottom - below * 2 - (area.bottom - area.top);
        SetWindowPos(GetDlgItem(window, IDC_LINES), null_mut(), gap, list_top, (client.right - gap * 2).max(50), (bottom - list_top).max(50), SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

unsafe extern "system" fn logs_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> isize {
    match message {
        WM_INITDIALOG => {
            LOGS.set(window);
            set_icon(window);
            arrange(window);
            update_logs();
            let list = GetDlgItem(window, IDC_LINES);
            let last = SendMessageW(list, LB_GETCOUNT, 0, 0) - 1;
            if last >= 0 {
                SendMessageW(list, LB_SETSEL, 1, last);
                SendMessageW(list, LB_SETCARETINDEX, last as usize, 0);
            }
            SetFocus(list);
            0
        }
        WM_SIZE => {
            arrange(window);
            1
        }
        WM_GETMINMAXINFO => {
            let mut smallest = RECT { left: 0, top: 0, right: 350, bottom: 120 };
            MapDialogRect(window, &mut smallest);
            let info = &mut *(lparam as *mut MINMAXINFO);
            info.ptMinTrackSize.x = smallest.right;
            info.ptMinTrackSize.y = smallest.bottom;
            1
        }
        WM_COMMAND => {
            match (wparam & 0xFFFF) as i32 {
                IDCANCEL => {
                    DestroyWindow(window);
                }
                IDC_COPY => copy(window, false),
                IDC_COPY_ALL => copy(window, true),
                IDC_OPEN_FOLDER => open_folder(&data_folder().join("metadata").join("logs")),
                _ => return 0,
            }
            1
        }
        WM_DESTROY => {
            LOGS.set(null_mut());
            0
        }
        _ => 0,
    }
}

/// Keys of the window with the messages. Returns if the message is done.
pub fn handle_message(message: &MSG) -> bool {
    let window = LOGS.get();
    if window.is_null() {
        return false;
    }
    // SAFETY: only uses controls of this window
    unsafe {
        let list = GetDlgItem(window, IDC_LINES);
        if message.message == WM_KEYDOWN && message.hwnd == list && GetKeyState(VK_CONTROL as i32) < 0 {
            match message.wParam as u8 {
                b'C' => {
                    copy(window, false);
                    return true;
                }
                b'A' => {
                    SendMessageW(list, LB_SETSEL, 1, -1);
                    return true;
                }
                _ => {}
            }
        }
        IsDialogMessageW(window, message) != 0
    }
}

pub fn close_all() {
    // SAFETY: only closes windows of this program
    unsafe {
        if !LOGS.get().is_null() {
            DestroyWindow(LOGS.get());
        }
        if !SETTINGS.get().is_null() {
            EndDialog(SETTINGS.get(), 0);
        }
    }
}

pub fn show_about() {
    let server = setting("ServerVersion").unwrap_or_else(|| "unknown".into());
    let text = format!("Audiobookshelf\nYour own server for audiobooks and podcasts\n\nVersion of this program: v{}\nVersion of the server: {server}\n\nThis is the version of BestYohman. Updates come from\n{}", env!("CARGO_PKG_VERSION"), update::PAGE);
    message(null_mut(), &text, MB_OK | MB_ICONINFORMATION);
}
