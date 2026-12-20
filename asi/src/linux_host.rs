//! Bootstrap the native host half from the ASI, without requiring a game launcher wrapper.
//! Wine's start.exe /unix delegates to the host; the helper owns its session directory.
use crate::log;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};
use std::time::{SystemTime, UNIX_EPOCH};

const HOST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/vi_radio_host"));

fn unix_to_wine(path: &str) -> PathBuf {
    PathBuf::from(format!("Z:{}", path.replace('/', "\\")))
}

pub fn start() {
    // The feature-enabled binary still retains its Windows path if loaded outside Wine.
    if std::env::var_os("WINEPREFIX").is_none()
        && std::env::var_os("STEAM_COMPAT_DATA_PATH").is_none()
        && std::env::var_os("LARP_LINUX_DATA").is_none()
    {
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
    let wine_dir = unix_to_wine(&unix_dir);
    let result = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(&wine_dir)?;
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
            log(&format!("Linux bridge: native helper ready in {unix_dir}"));
        } else {
            log(&format!("Linux bridge: helper not ready after 8s; see {host_log}"));
        }
        Ok(())
    })();
    if let Err(e) = result {
        log(&format!("Linux bridge: startup failed: {e}"));
        let _ = std::fs::remove_dir_all(wine_dir);
    }
}
