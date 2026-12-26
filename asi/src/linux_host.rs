//! Bootstrap the native host half from the ASI, without requiring a game launcher wrapper.
//! Wine's start.exe /unix delegates to the host; the helper owns its session directory.
use crate::log;
use std::path::PathBuf;
use std::ffi::{c_char, CStr, CString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::process::Command;
use std::time::{Duration, Instant};
use std::time::{SystemTime, UNIX_EPOCH};

const HOST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/vi_radio_host"));

#[path = "linux_paths.rs"]
mod paths;

fn wine_export(module: &[u8], name: &[u8]) -> windows_sys::Win32::Foundation::FARPROC {
    unsafe {
        let handle = windows_sys::Win32::System::LibraryLoader::GetModuleHandleA(module.as_ptr());
        if handle.is_null() { None } else {
            windows_sys::Win32::System::LibraryLoader::GetProcAddress(handle, name.as_ptr())
        }
    }
}

fn is_wine() -> bool {
    wine_export(b"ntdll.dll\0", b"wine_get_version\0").is_some()
        || std::env::var_os("WINEPREFIX").is_some()
        || std::env::var_os("STEAM_COMPAT_DATA_PATH").is_some()
        || std::env::var_os("LARP_LINUX_DATA").is_some()
}

fn unix_to_wine(path: &str) -> Option<PathBuf> {
    use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapFree};
    let input = CString::new(path).ok()?;
    if !path.starts_with('/') { return None; }
    if let Some(export) = wine_export(b"kernel32.dll\0", b"wine_get_dos_file_name\0") {
        unsafe {
            let convert: unsafe extern "system" fn(*const c_char) -> *mut u16 = std::mem::transmute(export);
            let result = convert(input.as_ptr());
            if !result.is_null() {
                let mut len = 0;
                while *result.add(len) != 0 { len += 1; }
                let wide = std::slice::from_raw_parts(result, len);
                let output = PathBuf::from(std::ffi::OsString::from_wide(wide));
                HeapFree(GetProcessHeap(), 0, result.cast());
                return Some(output);
            }
        }
        return None;
    }
    log("Linux bridge: Wine path API unavailable; trying conventional Z: mapping");
    paths::unix_to_z(path)
}

fn wine_to_unix(path: &std::path::Path) -> Option<String> {
    use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapFree};
    if let Some(export) = wine_export(b"kernel32.dll\0", b"wine_get_unix_file_name\0") {
        unsafe {
            let convert: unsafe extern "system" fn(*const u16) -> *mut c_char = std::mem::transmute(export);
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            let result = convert(wide.as_ptr());
            if result.is_null() { return None; }
            let output = CStr::from_ptr(result).to_string_lossy().into_owned();
            HeapFree(GetProcessHeap(), 0, result.cast());
            return output.starts_with('/').then_some(output);
        }
    }
    // The bootstrap already has a Unix path; callers can retain that when the
    // reverse conversion API does not exist.
    None
}

pub fn start() {
    // The feature-enabled binary is Linux/Wine-only. Link/capture fail closed
    // without the bridge; use the default build for native Windows.
    if !is_wine() {
        return;
    }
    let base = std::env::var("LARP_LINUX_DATA").ok()
        .filter(|s| s.starts_with('/'))
        .or_else(|| std::env::var("HOME").ok().filter(|s| s.starts_with('/'))
            .map(|home| format!("{home}/.local/share/larp")));
    let Some(base) = base else {
        log("Linux bridge: no absolute LARP_LINUX_DATA or HOME; cannot start host helper");
        return;
    };
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let unix_dir = format!("{base}/vi-radio-{}-{nonce}", std::process::id());
    let Some(wine_dir) = unix_to_wine(&unix_dir) else {
        log("Linux bridge: Wine could not map the Linux data directory");
        return;
    };
    let result = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(&wine_dir)?;
        let unix_dir = wine_to_unix(&wine_dir).unwrap_or_else(|| unix_dir.clone());
        let host = wine_dir.join("vi_radio_host");
        std::fs::write(&host, HOST)?;
        // A file created through Wine has no Unix execute bit. Proton's Steam
        // Runtime container lacks pactl/parec; launch-client runs our helper on
        // the actual host, where those tools and Spotify's session bus live.
        // The paths are positional arguments, not interpolated shell text.
        let unix_host = format!("{unix_dir}/vi_radio_host");
        let host_log = format!("{base}/vi_radio_host.log");
        let status = Command::new(r"C:\windows\system32\start.exe")
            .args(["/unix", "/bin/sh", "-c",
                   "chmod 700 \"$1\" || exit; if command -v steam-runtime-launch-client >/dev/null 2>&1; then exec steam-runtime-launch-client --host \"$1\" \"$2\" >> \"$3\" 2>&1; else exec \"$1\" \"$2\" >> \"$3\" 2>&1; fi",
                   "vi-radio", &unix_host, &unix_dir, &host_log])
            .status()?;
        if !status.success() {
            return Err(std::io::Error::other(format!("Wine start /unix exited with {status}")));
        }
        std::env::set_var("LARP_SPOTIFY_BRIDGE", &wine_dir);
        let deadline = Instant::now() + Duration::from_secs(8);
        while !wine_dir.join("ready").exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        if wine_dir.join("ready").exists() {
            log(&format!("Linux bridge: native helper ready in {}", crate::log_path(std::path::Path::new(&unix_dir))));
        } else {
            log(&format!("Linux bridge: helper not ready after 8s; see {}", crate::log_path(std::path::Path::new(&host_log))));
        }
        Ok(())
    })();
    if let Err(e) = result {
        log(&format!("Linux bridge: startup failed: {e}"));
        let _ = std::fs::remove_dir_all(wine_dir);
    }
}
