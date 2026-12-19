#![windows_subsystem = "windows"]

use std::ffi::OsStr;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Diagnostics::Debug::MessageBeep;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
};
use windows_sys::Win32::UI::Shell::DROPFILES;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, TranslateMessage, MB_ICONHAND, MB_OK, MSG, WM_HOTKEY,
};

const HOTKEY_ID: i32 = 1;
const TARGET_MB: f64 = 9.5; // Safe margin under Discord's 10 MB free limit
const CREATE_NO_WINDOW: u32 = 0x08000000;

fn main() {
    // Register Ctrl + Alt + C (0x43 = 'C') natively with Windows
    let registered = unsafe {
        RegisterHotKey(
            std::ptr::null_mut(),
            HOTKEY_ID,
            MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
            0x43,
        )
    };
    if registered == 0 {
        panic!("Failed to register global hotkey Ctrl+Alt+C");
    }

    // Build System Tray Menu
    let tray_menu = Menu::new();
    let compress_now = MenuItem::new("Compress Latest Clip (Ctrl+Alt+C)", true, None);
    let exit_item = MenuItem::new("Exit SongodaClip", true, None);

    let _ = tray_menu.append(&compress_now);
    let _ = tray_menu.append(&PredefinedMenuItem::separator());
    let _ = tray_menu.append(&exit_item);

    let _tray_icon = TrayIconBuilder::new()
        .with_menu(Box::new(tray_menu))
        .with_tooltip("SongodaClip (Ctrl+Alt+C)")
        .with_icon(create_icon())
        .build()
        .expect("Failed to create tray icon");

    let compress_id = compress_now.id().clone();
    let exit_id = exit_item.id().clone();

    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        if event.id == compress_id {
            thread::spawn(process_latest_clip);
        } else if event.id == exit_id {
            std::process::exit(0);
        }
    })));

    // Native Win32 event loop (blocks at 0% CPU until hotkey or tray click)
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if msg.message == WM_HOTKEY && msg.wParam as i32 == HOTKEY_ID {
                thread::spawn(process_latest_clip);
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn process_latest_clip() {
    let Some(clip_path) = find_latest_radeon_clip() else {
        unsafe { MessageBeep(MB_ICONHAND) };
        return;
    };

    wait_until_file_ready(&clip_path);

    // If clip is already under 9.8 MB, skip FFmpeg and copy directly
    if let Ok(meta) = fs::metadata(&clip_path) {
        if meta.len() <= (9.8 * 1024.0 * 1024.0) as u64 {
            if copy_file_to_clipboard(&clip_path) {
                unsafe { MessageBeep(MB_OK) };
            }
            return;
        }
    }

    let Some(duration) = get_video_duration(&clip_path) else {
        unsafe { MessageBeep(MB_ICONHAND) };
        return;
    };

    // Calculate exact video bitrate in kbps (reserving 96 kbps for audio)
    let total_kbps = ((TARGET_MB * 8192.0) / duration.max(1.0)) as u32;
    let video_kbps = total_kbps.saturating_sub(96).max(250);

    let out_path = std::env::temp_dir().join("songoda_discord_clip.mp4");

    let status = Command::new("ffmpeg")
        .args([
            "-y",
            "-i",
            clip_path.to_str().unwrap_or_default(),
            "-c:v",
            "h264_amf",
            "-b:v",
            &format!("{}k", video_kbps),
            "-maxrate",
            &format!("{}k", video_kbps),
            "-bufsize",
            &format!("{}k", video_kbps * 2),
            "-c:a",
            "aac",
            "-b:a",
            "96k",
            out_path.to_str().unwrap_or_default(),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .status();

    if matches!(status, Ok(s) if s.success()) && copy_file_to_clipboard(&out_path) {
        unsafe { MessageBeep(MB_OK) };
    } else {
        unsafe { MessageBeep(MB_ICONHAND) };
    }
}

fn find_latest_radeon_clip() -> Option<PathBuf> {
    let user_profile = std::env::var("USERPROFILE").ok()?;
    let replay_dir = PathBuf::from(user_profile).join("Videos").join("Radeon ReLive");

    let mut newest: Option<(SystemTime, PathBuf)> = None;
    visit_mp4s(&replay_dir, &mut newest);
    newest.map(|(_, path)| path)
}

fn visit_mp4s(dir: &Path, newest: &mut Option<(SystemTime, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            visit_mp4s(&path, newest);
        } else if path.extension().and_then(|s| s.to_str()).map(|s| s.eq_ignore_ascii_case("mp4")).unwrap_or(false) {
            if let Ok(modified) = entry.metadata().and_then(|m| m.modified()) {
                if newest.as_ref().map(|(t, _)| modified > *t).unwrap_or(true) {
                    *newest = Some((modified, path));
                }
            }
        }
    }
}

fn wait_until_file_ready(path: &Path) {
    let mut last_size = 0;
    for _ in 0..12 {
        let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if size > 0 && size == last_size {
            break;
        }
        last_size = size;
        thread::sleep(Duration::from_millis(250));
    }
}

fn get_video_duration(path: &Path) -> Option<f64> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            path.to_str()?,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;

    String::from_utf8_lossy(&output.stdout).trim().parse::<f64>().ok()
}

fn copy_file_to_clipboard(path: &Path) -> bool {
    let mut wide_path: Vec<u16> = OsStr::new(path).encode_wide().collect();
    wide_path.push(0); // Null-terminate string
    wide_path.push(0); // Double-null-terminate CF_HDROP list

    let header_size = std::mem::size_of::<DROPFILES>();
    let total_bytes = header_size + wide_path.len() * 2;

    unsafe {
        let hglobal = GlobalAlloc(GMEM_MOVEABLE, total_bytes);
        if hglobal.is_null() {
            return false;
        }

        let ptr = GlobalLock(hglobal) as *mut u8;
        if ptr.is_null() {
            return false;
        }

        let dropfiles = DROPFILES {
            pFiles: header_size as u32,
            pt: std::mem::zeroed(),
            fNC: 0,
            fWide: 1, // UTF-16LE Unicode paths
        };

        std::ptr::write(ptr as *mut DROPFILES, dropfiles);
        std::ptr::copy_nonoverlapping(
            wide_path.as_ptr() as *const u8,
            ptr.add(header_size),
            wide_path.len() * 2,
        );
        GlobalUnlock(hglobal);

        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return false;
        }
        EmptyClipboard();
        // 15 == CF_HDROP
        let res = SetClipboardData(15, hglobal);
        CloseClipboard();
        !res.is_null()
    }
}

fn create_icon() -> Icon {
    let size = 32u32;
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let border = x < 3 || x >= size - 3 || y < 3 || y >= size - 3;
            if border {
                rgba.extend_from_slice(&[237, 28, 36, 255]); // AMD Radeon Red border
            } else {
                rgba.extend_from_slice(&[24, 24, 27, 255]);
            }
        }
    }
    Icon::from_rgba(rgba, size, size).expect("Failed to build icon")
}
