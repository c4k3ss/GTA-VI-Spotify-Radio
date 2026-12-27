//! vi_radio.toml, the player's settings: the one place that reads the file (link.rs and update.rs look up their settings
//! in its text).
use std::path::Path;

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
