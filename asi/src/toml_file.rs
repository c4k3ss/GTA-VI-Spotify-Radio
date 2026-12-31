//! vi_radio.toml, the player's settings: the one place that reads the file (link.rs, update.rs and player.rs look up
//! their settings in its text), and that writes it when there is none (TEMPLATE).
use std::path::Path;

/// The vi_radio.toml written when there is none (create_if_missing): every setting, commented out, so nothing changes
/// until the player takes a `#` away. Each value shown is the default. A test checks it against the settings that
/// link.rs, update.rs and player.rs look up (keys_read); a setting read elsewhere or another way has to be added by hand.
pub(crate) const TEMPLATE: &str = "\
# GTA VI Spotify Radio settings (vi_radio.toml)
#
# A line that starts with # does nothing, so every setting below is at its default. To change one, remove the # at the
# start of its line and set the value. The file is read when the game starts.
# More about each setting: https://github.com/c4k3ss/GTA-VI-Spotify-Radio#readme
#
# The mod made this file because there was none. It won't replace it; delete it to get a fresh one.

# Which music app the station plays: auto (the app you played last), spotify, deezer, spotifast, applemusic, pear
# (Pear Desktop, for YouTube Music), or a browser playing Spotify's web player or YouTube Music: chrome, edge, firefox.
# player = auto

# The cover of the song that's playing as the station's icon on the wheel.
# album_art = false

# The station's volume in dB, from -20 to +10 (4 = 4 dB louder than the game's stations).
# volume_db = 0

# Spotify local files: even out their loudness, and how loud they end up (-14 normal, -11 loud, -19 quiet).
# normalize_local_files = true
# local_files_lufs = -14

# Skip songs from the controller: hold d-pad left, B = next song, X = previous (Circle and Square on a DualSense).
# controller_skip = true

# Pause the music app if it's already playing when the game world loads.
# pause_on_start = true

# Radios in the world that the game tunes to the station (a shop's, another car's) play it too.
# world_radios = false

# Once you've tuned in, the music plays on unheard while you're away from the station, like the game's own stations.
# continuous_playback = false

# Pause the music while the game's pause menu or map is open (the radio and weapon wheels don't pause it).
# pause_in_menus = false

# Updates: on, ask or off for stable releases (off: no updates at all); off, on or ask for release candidates.
# auto_update = on
# auto_update_rc = off
";

/// Writes TEMPLATE (with Windows line ends) as `dir`'s vi_radio.toml if it has none; a file that is there is never
/// touched, whatever is in it. Ok(true) = written.
pub fn create_if_missing(dir: &Path) -> std::io::Result<bool> {
    use std::io::{ErrorKind, Write};
    let path = dir.join("vi_radio.toml");
    let mut f = match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => return Err(e),
    };
    if let Err(e) = f.write_all(TEMPLATE.replace('\n', "\r\n").as_bytes()) {
        drop(f);
        let _ = std::fs::remove_file(&path); // no half file
        return Err(e);
    }
    Ok(true)
}

/// The text of `dir`'s vi_radio.toml; no file is no settings. A file that is there but cannot be read (another program
/// holds it, or it is not text) is an error, not an empty one: it may say `auto_update = off`.
pub fn read(dir: &Path) -> std::io::Result<String> {
    use std::io::{Error, ErrorKind};
    match std::fs::read(dir.join("vi_radio.toml")) {
        Ok(b) => text(&b).ok_or_else(|| Error::new(ErrorKind::InvalidData, "not UTF-8 or UTF-16 text: save it as UTF-8")),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}

/// The bytes as text, without the byte order mark: UTF-8 with or without one, or UTF-16 with one (what `>` in Windows
/// PowerShell 5.1 writes). None = something else.
fn text(b: &[u8]) -> Option<String> {
    let utf16 = |b: &[u8], unit: fn([u8; 2]) -> u16| {
        if b.len() % 2 != 0 { return None; }
        String::from_utf16(&b.chunks_exact(2).map(|c| unit([c[0], c[1]])).collect::<Vec<u16>>()).ok()
    };
    let t = match b {
        [0xff, 0xfe, rest @ ..] => utf16(rest, u16::from_le_bytes)?,
        [0xfe, 0xff, rest @ ..] => utf16(rest, u16::from_be_bytes)?,
        _ => std::str::from_utf8(b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(b)).ok()?.to_string(),
    };
    // zeros pass as UTF-8, but no text has them: UTF-16 without its mark, or a file whose data was lost
    if t.contains('\0') { None } else { Some(t) }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    /// `text` in the encodings read takes.
    pub(crate) fn encodings(text: &str) -> [(&'static str, Vec<u8>); 4] {
        let marked = format!("\u{feff}{text}");
        [("UTF-8", text.into()), ("UTF-8 with BOM", marked.clone().into()),
         ("UTF-16 LE", marked.encode_utf16().flat_map(u16::to_le_bytes).collect()),
         ("UTF-16 BE", marked.encode_utf16().flat_map(u16::to_be_bytes).collect())]
    }
    /// Files that are there but are not text in any of them.
    pub(crate) fn not_text() -> [(&'static str, Vec<u8>); 5] {
        let utf16: Vec<u8> = "auto_update = off\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
        [("garbage", vec![0x9c, 0xff, 0x00, 0xd8, 0x81]), ("zeros", vec![0; 64]), ("UTF-16 without BOM", utf16.clone()),
         ("UTF-16 cut in a character", [&[0xff, 0xfe], &utf16[..5]].concat()), ("UTF-16 half a pair", vec![0xff, 0xfe, 0x00, 0xd8])]
    }
    /// An empty folder for one test.
    pub(crate) fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vi_radio_toml_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn every_encoding_reads_the_same() {
        let dir = temp_dir("encodings");
        let text = "auto_update = off\r\n# Lautstärke, 音量 🎵\r\nvolume_db = 4\r\n";
        for (what, bytes) in encodings(text) {
            std::fs::write(dir.join("vi_radio.toml"), bytes).unwrap();
            assert_eq!(read(&dir).unwrap(), text, "{what}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn no_file_is_no_settings() {
        let dir = temp_dir("missing");
        assert_eq!(read(&dir).unwrap(), "");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn a_file_that_is_not_text_is_an_error() {
        let dir = temp_dir("not_text");
        for (what, bytes) in not_text() {
            std::fs::write(dir.join("vi_radio.toml"), bytes).unwrap();
            assert_eq!(read(&dir).map_err(|e| e.kind()), Err(std::io::ErrorKind::InvalidData), "{what}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn the_template_is_written_only_when_there_is_no_file() {
        let dir = temp_dir("template");
        assert!(create_if_missing(&dir).unwrap());
        let made = read(&dir).unwrap();
        assert_eq!(made, TEMPLATE.replace('\n', "\r\n"));
        assert!(!create_if_missing(&dir).unwrap()); // there now: left alone
        assert_eq!(read(&dir).unwrap(), made);
        std::fs::write(dir.join("vi_radio.toml"), "album_art = true\n").unwrap();
        assert!(!create_if_missing(&dir).unwrap());
        assert_eq!(read(&dir).unwrap(), "album_art = true\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// The settings the code reads (the calls that look them up in link.rs, update.rs and player.rs).
    pub(crate) fn keys_read() -> Vec<String> {
        let src = [include_str!("link.rs"), include_str!("update.rs"), include_str!("player.rs")];
        let calls = ["toml_bool(&toml, \"", "toml_num(&toml, \"", "toml_num(toml, \"", "toml_value(&toml, \"",
                     "setting(toml, \"", "= get(\""];
        let mut keys: Vec<String> = src.iter().flat_map(|s| calls.iter().flat_map(move |c| {
            s.match_indices(c).filter_map(move |(i, _)| s[i + c.len()..].split('"').next().map(str::to_string))
        })).collect();
        keys.sort();
        keys.dedup();
        keys
    }
    #[test]
    fn the_template_lists_every_setting() {
        let keys = keys_read();
        for k in ["player", "album_art", "volume_db", "pause_on_start", "auto_update", "auto_update_rc"] {
            assert!(keys.iter().any(|x| x == k), "the scan misses {k}: {keys:?}");
        }
        for k in &keys { assert!(TEMPLATE.contains(&format!("\n# {k} = ")), "{k} is not in TEMPLATE"); }
    }
    #[test]
    fn a_file_another_program_holds_is_an_error() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = temp_dir("held");
        std::fs::write(dir.join("vi_radio.toml"), "auto_update = off\n").unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(dir.join("vi_radio.toml")).unwrap();
        assert!(read(&dir).is_err());
        drop(held);
        assert_eq!(read(&dir).unwrap(), "auto_update = off\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
