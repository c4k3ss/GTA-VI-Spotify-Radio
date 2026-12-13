//! The music app the station plays: Spotify (the default) or Deezer, `player = deezer` in vi_radio.toml.
//! Both are Chromium desktop apps whose process tree plays the audio and which show up in Windows' media session, so
//! the station works the same way for each: the session (link.rs) is found by its app id, the audio (beat.rs) and the
//! volume (inject.rs) by the app's exe. What only Spotify has stays Spotify's: all the artists and the volume slider
//! from its page (artists.rs, diag.rs) and its local files' loudness (loud.rs, files.rs); with Deezer the wheel shows
//! the media session's artist and songs play as Deezer gives them.
//! Read once per process (the game's, or rundll32's for the exit guard): a change takes effect at the next game start.
use std::sync::OnceLock;

pub struct Player {
    /// the value of `player` in vi_radio.toml
    pub key: &'static str,
    /// shown on the wheel and in the log
    pub name: &'static str,
    /// the app's executable; its first process whose parent is not one of them holds the audio
    pub exe: &'static str,
    /// lowercase text in the app's media session id (SourceAppUserModelId)
    pub app_id: &'static str,
    /// Spotify's own extras: its page (all artists, volume slider) and its local files
    pub spotify: bool,
    /// where Spotify's volume, lowered while it plays through the game, is saved (inject.rs, the exit guard)
    pub volume_file: &'static str,
    /// the built-in wheel icon (an icon_rgba.bin next to the DLL still overrides it)
    pub icon: &'static [u8],
}

pub static SPOTIFY: Player = Player {
    key: "spotify", name: "Spotify", exe: "Spotify.exe", app_id: "spotify", spotify: true,
    volume_file: "vi_radio_spotify_volume.txt", icon: include_bytes!("../../assets/icon.png"),
};
pub static DEEZER: Player = Player {
    key: "deezer", name: "Deezer", exe: "Deezer.exe", app_id: "deezer", spotify: false,
    volume_file: "vi_radio_deezer_volume.txt", icon: include_bytes!("../../assets/icon_deezer.png"),
};
pub const ALL: [&Player; 2] = [&SPOTIFY, &DEEZER];

static CHOSEN: OnceLock<&'static Player> = OnceLock::new();

/// The player for this run, from vi_radio.toml next to the DLL.
pub fn get() -> &'static Player {
    CHOSEN.get_or_init(|| {
        let toml = std::fs::read_to_string(crate::our_dir().join("vi_radio.toml")).unwrap_or_default();
        let (p, bad) = from_toml(&toml);
        if let Some(v) = bad { crate::log(&format!("player: `player = {v}` is not spotify or deezer; Spotify")); }
        p
    })
}

/// The player `player = ...` names (Spotify when it is missing), and the value if it named none.
fn from_toml(toml: &str) -> (&'static Player, Option<String>) {
    match crate::link::toml_value(toml, "player") {
        None => (&SPOTIFY, None),
        Some(v) => {
            let v = v.trim_matches(|c| c == '"' || c == '\'').to_string();
            match ALL.iter().find(|p| p.key == v) { Some(p) => (p, None), None => (&SPOTIFY, Some(v)) }
        }
    }
}

/// A media session id (SourceAppUserModelId) of this player's app.
pub fn is_session(app_id: &str) -> bool { app_id.to_lowercase().contains(get().app_id) }

/// An executable name of this player's app.
pub fn is_exe(name: &str) -> bool { name.eq_ignore_ascii_case(get().exe) }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chosen_by_the_toml() {
        assert_eq!(from_toml("").0.key, "spotify");
        assert_eq!(from_toml("player = deezer").0.key, "deezer");
        assert_eq!(from_toml("Player = \"Deezer\"  # mine\n").0.key, "deezer");
        assert_eq!(from_toml("player = deezer\nplayer = spotify").0.key, "spotify"); // the last line wins
        let (p, bad) = from_toml("player = tidal");
        assert_eq!((p.key, bad.as_deref()), ("spotify", Some("tidal")));
    }
    #[test]
    fn deezer_ids() {
        // the Microsoft Store app's id, as Windows' media session gives it
        assert!("Deezer.62021768415AF_q7m17pa7q8kj0!Deezer.Music".to_lowercase().contains(DEEZER.app_id));
        assert!(!"SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify".to_lowercase().contains(DEEZER.app_id));
    }
}

/// cargo test --lib player::live -- --ignored --nocapture, with the app open and playing a song; VI_RADIO_PLAYER=deezer
/// for Deezer. Outside the game: the media session the station follows, the process tree its audio comes from, and
/// that audio captured (a tempo found in it means real music arrived).
#[cfg(test)]
mod live {
    use super::*;
    use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager as Manager;
    #[test]
    #[ignore]
    fn the_app_is_seen_and_heard() {
        let want = std::env::var("VI_RADIO_PLAYER").unwrap_or_else(|_| "spotify".into());
        let p = *ALL.iter().find(|p| p.key == want).expect("VI_RADIO_PLAYER: spotify or deezer");
        let _ = CHOSEN.set(p);
        assert_eq!(get().key, p.key);
        unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
        let mgr = Manager::RequestAsync().unwrap().join().unwrap();
        let sessions = mgr.GetSessions().unwrap();
        let mut found = None;
        for i in 0..sessions.Size().unwrap() {
            let s = sessions.GetAt(i).unwrap();
            let id = s.SourceAppUserModelId().unwrap().to_string();
            println!("media session: {id}");
            if is_session(&id) { found = Some(s); }
        }
        let s = found.unwrap_or_else(|| panic!("no {} media session (is it open and playing?)", p.name));
        let props = s.TryGetMediaPropertiesAsync().unwrap().join().unwrap();
        println!("{}: {:?}, {} / {} (album {}, track {})", p.name, s.GetPlaybackInfo().unwrap().PlaybackStatus().unwrap(),
                 props.Title().unwrap(), props.Artist().unwrap(), props.AlbumTitle().unwrap(), props.TrackNumber().unwrap_or(-1));
        let root = crate::beat::player_root().unwrap_or_else(|| panic!("no {} process", p.exe));
        println!("{} audio from the process tree of pid {root} ({} processes named so)", p.name, crate::inject::spotify_pids().len());
        // the volume inject.rs lowers while the station plays: read only here
        let vols = unsafe { crate::inject::spotify_sessions() };
        let levels: Vec<String> = vols.iter().map(|v| unsafe { v.GetMasterVolume() }.map_or("?".into(), |x| format!("{x:.2}"))).collect();
        println!("{} audio sessions with a volume: {} [{}]", p.name, vols.len(), levels.join(" "));
        assert!(!vols.is_empty(), "no audio session of {} to lower", p.exe);
        crate::beat::start();
        let t0 = std::time::Instant::now();
        while t0.elapsed() < std::time::Duration::from_secs(15) && crate::beat::current().is_none() {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        let ready = crate::beat::available();
        let tempo = crate::beat::current();
        crate::beat::stop();
        println!("capture ready {ready}, tempo {tempo:?} after {:.1} s", t0.elapsed().as_secs_f64());
        assert!(ready, "the process loopback capture did not start");
        assert!(tempo.is_some(), "no tempo in 15 s: no music captured from {}", p.name);
    }
}
