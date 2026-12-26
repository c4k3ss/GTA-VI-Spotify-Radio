//! Output-only helpers shared by the ASI and the native Linux helper.
//!
//! Paths on disk are never rewritten. `log_path` only formats path strings for
//! logs, replacing the user's profile/home prefix and user-name components.
//! `append_line` serializes complete timestamped lines within this module instance.
use std::path::Path;

const PROFILE_TOKEN: &str = "%USERPROFILE%";
const HOME_TOKEN: &str = "$HOME";
const USER_TOKEN: &str = "<user>";

#[derive(Clone, Debug, PartialEq, Eq)]
enum RootKey {
    Unix,
    Drive(String),
    Unc(String, String),
    Relative,
}

#[derive(Clone, Copy, Debug)]
enum Shape {
    Rooted,
    Drive,
    VerbatimDrive,
    Unc {
        verbatim: bool,
        server: usize,
        share: Option<usize>,
    },
    Relative,
}

struct Parsed<'a> {
    seps: Vec<&'a str>,
    segs: Vec<&'a str>,
    shape: Shape,
    root: RootKey,
    normal_start: usize,
}

fn is_sep(byte: u8) -> bool {
    byte == b'/' || byte == b'\\'
}

fn is_drive(segment: &str) -> bool {
    let b = segment.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn lower(text: &str) -> String {
    text.to_lowercase()
}

fn parse(raw: &str) -> Parsed<'_> {
    let bytes = raw.as_bytes();
    let mut seps = Vec::new();
    let mut segs = Vec::new();
    let mut i = 0;
    loop {
        let start = i;
        while i < bytes.len() && is_sep(bytes[i]) {
            i += 1;
        }
        seps.push(&raw[start..i]);
        if i == bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() && !is_sep(bytes[i]) {
            i += 1;
        }
        segs.push(&raw[start..i]);
    }

    let extended = seps[0].len() == 2
        && segs.first().copied() == Some("?")
        && seps.len() >= 2
        && !seps[1].is_empty();
    if extended {
        if segs.len() >= 4 && segs[1].eq_ignore_ascii_case("UNC") && !seps[2].is_empty() {
            let root = RootKey::Unc(lower(segs[2]), lower(segs[3]));
            return Parsed {
                seps,
                segs,
                shape: Shape::Unc {
                    verbatim: true,
                    server: 2,
                    share: Some(3),
                },
                root,
                normal_start: 4,
            };
        }
        if segs.len() >= 2 && is_drive(segs[1]) {
            let root = RootKey::Drive(lower(segs[1]));
            return Parsed {
                seps,
                segs,
                shape: Shape::VerbatimDrive,
                root,
                normal_start: 2,
            };
        }
    }

    if !extended && seps[0].len() >= 2 && !segs.is_empty() {
        let (share, normal_start, root) = if segs.len() >= 2 {
            (
                Some(1),
                2,
                RootKey::Unc(lower(segs[0]), lower(segs[1])),
            )
        } else {
            (None, 1, RootKey::Unc(lower(segs[0]), String::new()))
        };
        return Parsed {
            seps,
            segs,
            shape: Shape::Unc {
                verbatim: false,
                server: 0,
                share,
            },
            root,
            normal_start,
        };
    }

    if seps[0].is_empty() && !segs.is_empty() && is_drive(segs[0]) {
        let root = RootKey::Drive(lower(segs[0]));
        return Parsed {
            seps,
            segs,
            shape: Shape::Drive,
            root,
            normal_start: 1,
        };
    }

    if !seps[0].is_empty() {
        return Parsed {
            seps,
            segs,
            shape: Shape::Rooted,
            root: RootKey::Unix,
            normal_start: 0,
        };
    }

    Parsed {
        seps,
        segs,
        shape: Shape::Relative,
        root: RootKey::Relative,
        normal_start: 0,
    }
}

#[derive(Clone, Debug)]
struct HomePath {
    root: RootKey,
    components: Vec<String>,
    token: &'static str,
}

impl HomePath {
    fn new(raw: &str, token: &'static str) -> Option<Self> {
        let parsed = parse(raw);
        let components: Vec<String> = parsed.segs[parsed.normal_start..]
            .iter()
            .map(|s| lower(s))
            .collect();
        let last = components.last()?;
        // A bare profile root such as C:\Users\ or /home/ has no user name
        // of its own and would wrongly turn the next component into the home.
        if last.is_empty()
            || last == "."
            || last == ".."
            || last == "users"
            || last == "home"
        {
            return None;
        }
        Some(Self {
            root: parsed.root,
            components,
            token,
        })
    }
}

/// Environment-derived redactor: `USERPROFILE`, `HOME`, `USERNAME`, `USER` and `LOGNAME`.
#[derive(Clone, Debug)]
pub struct Redactor {
    homes: Vec<HomePath>,
    names: Vec<String>,
}

impl Redactor {
    fn add_home(homes: &mut Vec<HomePath>, value: Option<&std::ffi::OsStr>, token: &'static str) {
        if let Some(value) = value {
            if let Some(home) = HomePath::new(&value.to_string_lossy(), token) {
                homes.push(home);
            }
        }
    }

    fn add_name(names: &mut Vec<String>, value: &str) {
        let name = lower(value);
        if !name.is_empty()
            && name != "."
            && name != ".."
            && !names.iter().any(|existing| existing == &name)
        {
            names.push(name);
        }
    }

    pub fn from_env() -> Self {
        let mut homes = Vec::new();
        Self::add_home(
            &mut homes,
            std::env::var_os("USERPROFILE").as_deref(),
            PROFILE_TOKEN,
        );
        Self::add_home(
            &mut homes,
            std::env::var_os("HOME").as_deref(),
            HOME_TOKEN,
        );
        let mut names = Vec::new();
        for key in ["USERNAME", "USER", "LOGNAME"] {
            if let Some(value) = std::env::var_os(key) {
                Self::add_name(&mut names, &value.to_string_lossy());
            }
        }
        for home in &homes {
            if let Some(last) = home.components.last() {
                Self::add_name(&mut names, last);
            }
        }
        Self { homes, names }
    }

    #[cfg(test)]
    pub fn with_profile_home(
        profile: Option<&str>,
        home: Option<&str>,
        users: &[&str],
    ) -> Self {
        let mut homes = Vec::new();
        Self::add_home(&mut homes, profile.map(std::ffi::OsStr::new), PROFILE_TOKEN);
        Self::add_home(&mut homes, home.map(std::ffi::OsStr::new), HOME_TOKEN);
        let mut names = Vec::new();
        for user in users {
            Self::add_name(&mut names, user);
        }
        for home in &homes {
            if let Some(last) = home.components.last() {
                Self::add_name(&mut names, last);
            }
        }
        Self { homes, names }
    }

    fn named(&self, segment: &str) -> bool {
        let key = lower(segment);
        self.names.iter().any(|name| name == &key)
    }

    fn push_hidden_named(&self, out: &mut String, segment: &str) {
        if self.named(segment) {
            out.push_str(USER_TOKEN);
        } else {
            out.push_str(segment);
        }
    }

    pub fn redact(&self, raw: &str) -> String {
        let parsed = parse(raw);
        let mut out = String::new();

        let normals: Vec<String> = parsed.segs[parsed.normal_start..]
            .iter()
            .map(|s| lower(s))
            .collect();
        let mut matched: Option<(&HomePath, usize)> = None;
        for home in &self.homes {
            if home.root != parsed.root || normals.len() < home.components.len() {
                continue;
            }
            if normals[..home.components.len()] != home.components[..] {
                continue;
            }
            if matched
                .as_ref()
                .is_none_or(|(best, _)| home.components.len() > best.components.len())
            {
                matched = Some((home, parsed.normal_start + home.components.len() - 1));
            }
        }

        let start_segment = if let Some((home, end)) = matched {
            out.push_str(home.token);
            end + 1
        } else {
            match parsed.shape {
                Shape::Rooted | Shape::Relative => parsed.normal_start,
                Shape::Drive => {
                    out.push_str(parsed.segs[0]);
                    parsed.normal_start
                }
                Shape::VerbatimDrive => {
                    out.push_str(parsed.seps[0]);
                    out.push_str(parsed.segs[0]);
                    out.push_str(parsed.seps[1]);
                    out.push_str(parsed.segs[1]);
                    parsed.normal_start
                }
                Shape::Unc {
                    verbatim,
                    server,
                    share,
                } => {
                    if verbatim {
                        out.push_str("\\\\");
                        self.push_hidden_named(&mut out, parsed.segs[server]);
                        if let Some(share) = share {
                            out.push_str(parsed.seps[share]);
                            self.push_hidden_named(&mut out, parsed.segs[share]);
                        }
                    } else {
                        out.push_str(parsed.seps[0]);
                        self.push_hidden_named(&mut out, parsed.segs[server]);
                        if let Some(share) = share {
                            out.push_str(parsed.seps[share]);
                            self.push_hidden_named(&mut out, parsed.segs[share]);
                        }
                    }
                    parsed.normal_start
                }
            }
        };

        let mut normal = 0;
        let mut users_or_home = false;
        for index in start_segment..parsed.segs.len() {
            out.push_str(parsed.seps[index]);
            let segment = parsed.segs[index];
            let key = lower(segment);
            normal += 1;
            let replace = self.named(segment) || (normal == 2 && users_or_home);
            if normal == 1 {
                users_or_home = key == "users" || key == "home";
            }
            if replace {
                out.push_str(USER_TOKEN);
            } else {
                out.push_str(segment);
            }
        }
        out.push_str(parsed.seps[parsed.segs.len()]);
        out
    }

    pub fn path(&self, path: &Path) -> String {
        self.redact(&path.to_string_lossy())
    }
}

/// Format a path for logs without changing the real path.
pub fn log_path(path: &Path) -> String {
    Redactor::from_env().path(path)
}

/// Format one timestamped ASI log line; the newline is included.
pub fn format_line(timestamp: u64, message: &str) -> String {
    format!("{:>6} {}\n", timestamp % 100000, message)
}

/// Serialize a complete buffered line across this module's callers, including
/// short-write retries. This is not a cross-process or cross-DLL file lock.
pub fn append_line<W: std::io::Write>(
    file: &mut W,
    timestamp: u64,
    message: &str,
) -> std::io::Result<()> {
    static APPEND: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let line = format_line(timestamp, message);
    let _guard = APPEND.lock().unwrap_or_else(|poison| poison.into_inner());
    file.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn redactor(profile: Option<&str>, home: Option<&str>, users: &[&str]) -> Redactor {
        Redactor::with_profile_home(profile, home, users)
    }

    #[test]
    fn windows_and_wine_profile_paths_hide_the_user() {
        let r = redactor(Some(r"C:\Users\Bob"), None, &[]);
        let cases = [
            (
                r"C:\Users\Bob\AppData\Local\AmericasLauncher\plugins",
                r"%USERPROFILE%\AppData\Local\AmericasLauncher\plugins",
            ),
            (r"c:\users\BOB\mods", r"%USERPROFILE%\mods"),
            (r"C:\Users\Bob", "%USERPROFILE%"),
            (r"C:\Users\Bob\", r"%USERPROFILE%\"),
            (r"\\?\C:\Users\Bob\Games\mods", r"%USERPROFILE%\Games\mods"),
            (r"C:/Users/Bob/mods", "%USERPROFILE%/mods"),
            (r"C:\Users\Bobby\mods", r"C:\Users\<user>\mods"),
            (r"\\?\C:\Users\Alice\mods", r"\\?\C:\Users\<user>\mods"),
            (r"D:\Games\bob\mods", r"D:\Games\<user>\mods"),
            (r"D:\Games\Bobby\mods", r"D:\Games\Bobby\mods"),
            (r"\\server\Bob\Games\mods", r"\\server\<user>\Games\mods"),
            (r"\\?\UNC\nas\Bob\mods", r"\\nas\<user>\mods"),
            (r"\\server\share\mods", r"\\server\share\mods"),
            (
                r"D:\Portfolio\vodka-release\v0.5.5\mods",
                r"D:\Portfolio\vodka-release\v0.5.5\mods",
            ),
            (r"D:\Games\Users\mods", r"D:\Games\Users\mods"),
            (r"C:\Users\Bob\backup\bob\mods", r"%USERPROFILE%\backup\<user>\mods"),
        ];
        for (input, want) in cases {
            assert_eq!(r.redact(input), want, "{input}");
        }
        let deck = redactor(Some(r"C:\users\deck"), None, &[]);
        assert_eq!(
            deck.redact(r"Z:\home\deck\.wine\drive_c\users\deck\Games\mods"),
            r"Z:\home\<user>\.wine\drive_c\users\<user>\Games\mods"
        );
    }

    #[test]
    fn profile_variants_separators_and_unc_are_handled() {
        let r = redactor(Some(r"D:\Profiles\Bob"), None, &[]);
        assert_eq!(
            r.redact(r"\\?\D:\Profiles\Bob\Games\mods"),
            r"%USERPROFILE%\Games\mods"
        );
        let r = redactor(Some(r"\\server\share\Bob"), None, &[]);
        assert_eq!(
            r.redact(r"\\?\UNC\server\share\Bob\mods"),
            r"%USERPROFILE%\mods"
        );
        let r = redactor(Some(r"C:\Users\Alice Smith"), None, &[]);
        assert_eq!(
            r.redact(r"C:\Users\ALICE SMITH\My Music\song.flac"),
            r"%USERPROFILE%\My Music\song.flac"
        );
        assert_eq!(
            r.redact(r"D:\Music\Alice Smith\song.flac"),
            r"D:\Music\<user>\song.flac"
        );
        let r = redactor(Some(r"C:\Users\João Silva"), None, &[]);
        assert_eq!(
            r.redact(r"C:\Users\João Silva\Música\canção.flac"),
            r"%USERPROFILE%\Música\canção.flac"
        );
        let unicode = redactor(Some(r"C:\Users\João"), None, &[]);
        assert_eq!(
            unicode.redact(r"\\JOÃO\share\mods"),
            r"\\<user>\share\mods"
        );
        for root_home in [r"C:\", r"C:\Users\", ""] {
            let r = redactor(Some(root_home), None, &[]);
            assert_eq!(
                r.redact(r"C:\Users\Bob\mods"),
                r"C:\Users\<user>\mods",
                "{root_home}"
            );
        }
        let r = redactor(Some(r"C:\Users\Bob.PC"), None, &["Bob"]);
        assert_eq!(
            r.redact(r"D:\Music\Bob\broken.flac"),
            r"D:\Music\<user>\broken.flac"
        );
        assert_eq!(r.redact(r"C:\Users\Bob.PC\mods"), r"%USERPROFILE%\mods");
        assert_eq!(r.redact(r"\\bob\share\mods"), r"\\<user>\share\mods");
        // A trailing separator, mixed and repeated separators keep their shape.
        assert_eq!(
            r.redact(r"C:\Users\Bob.PC\Music/album\song.flac"),
            r"%USERPROFILE%\Music/album\song.flac"
        );
        assert_eq!(
            r.redact(r"C:\\Users\\Bob.PC//Music\\\\song.flac"),
            r"%USERPROFILE%//Music\\\\song.flac"
        );
        assert_eq!(
            r.redact(r"\\?\UNC\server\share\mods"),
            r"\\server\share\mods"
        );
    }

    #[test]
    fn native_linux_home_and_components_are_redacted() {
        let r = redactor(None, Some("/home/alice"), &[]);
        let cases = [
            ("/home/alice/.local/share/larp/vi-radio-1-2", "$HOME/.local/share/larp/vi-radio-1-2"),
            ("/home/ALICE/mods", "$HOME/mods"),
            ("/home/alice/", "$HOME/"),
            ("/home/alice/backup/alice/file", "$HOME/backup/<user>/file"),
            ("/home/alice/../alice/file", "$HOME/../<user>/file"),
            ("/home/alice/Users/alice/file", "$HOME/Users/<user>/file"),
            ("/opt/alice/backup", "/opt/<user>/backup"),
            ("/opt/alice-tools/backup", "/opt/alice-tools/backup"),
            ("/home/alice\\music/alice/song.flac", "$HOME\\music/<user>/song.flac"),
            ("Z:\\home\\alice\\Games", "Z:\\home\\<user>\\Games"),
            ("/", "/"),
            ("", ""),
            ("/home/other/project", "/home/<user>/project"),
        ];
        for (input, want) in cases {
            assert_eq!(r.redact(input), want, "{input}");
        }
        let unicode = redactor(None, Some("/home/joão"), &[]);
        assert_eq!(
            unicode.redact("/home/joão/Música/canção.flac"),
            "$HOME/Música/canção.flac"
        );
        assert_eq!(
            unicode.redact("/mnt/JOÃO/arquivo.flac"),
            "/mnt/<user>/arquivo.flac"
        );
    }

    #[test]
    fn both_profile_and_home_are_considered() {
        let r = redactor(Some(r"C:\users\vanta"), Some("/home/vanta"), &["vanta"]);
        assert_eq!(
            r.redact(r"C:\users\vanta\AppData\Local"),
            r"%USERPROFILE%\AppData\Local"
        );
        assert_eq!(
            r.redact("/home/vanta/.local/share/larp"),
            "$HOME/.local/share/larp"
        );
        assert_eq!(
            r.redact(r"Z:\home\vanta\Projects\mods"),
            r"Z:\home\<user>\Projects\mods"
        );
    }

    #[test]
    fn relative_and_empty_paths_do_not_panic() {
        let r = redactor(Some(r"C:\Users\Bob"), Some("/home/bob"), &["Bob", ""]);
        for input in ["", ".", "..", "mods", r"C:\", r"\\server", "///"] {
            let out = r.redact(input);
            assert!(!out.contains("Bob") && !out.contains("bob"));
        }
        assert_eq!(r.redact("mods/Bob/file"), "mods/<user>/file");
    }

    #[test]
    fn metadata_is_preserved_while_profile_secrets_do_not_leak() {
        let secret = "s3cr3t-üser name";
        let r = redactor(Some(&format!(r"C:\Users\{secret}")), Some(&format!("/home/{secret}")), &[]);
        let out = r.redact(&format!(
            r"C:\Users\{secret}\AppData\Local\AmericasLauncher\plugins\vi_radio.asi"
        ));
        assert_eq!(out, r"%USERPROFILE%\AppData\Local\AmericasLauncher\plugins\vi_radio.asi");
        assert!(!out.contains(secret));
        let out = r.redact(&format!("/home/{secret}/.local/share/larp/vi-radio-42-7"));
        assert_eq!(out, "$HOME/.local/share/larp/vi-radio-42-7");
        assert!(!out.contains(secret));

        // Useful path metadata stays: drive, UNC server/share, Steam library,
        // game folder, filenames and URL-like tokens that only look similar.
        let r = redactor(Some(r"C:\Users\Bob"), Some("/home/bob"), &["Bob"]);
        for unchanged in [
            r"D:\SteamLibrary\steamapps\common\GTA VI\mods\vi_radio.asi",
            r"\\nas\share\SteamLibrary\GTA VI\mods\vi_radio.asi",
            "/opt/games/GTA VI/mods/vi_radio.asi",
            "D:\\Music\\Bob-Jr\\token-abc123.flac",
            "/mnt/bobby/private=keep",
        ] {
            assert_eq!(r.redact(unchanged), unchanged, "{unchanged}");
        }
    }

    #[test]
    fn long_components_and_paths_stay_bounded() {
        let long_user = format!("user-{}", "x".repeat(250));
        let r = redactor(None, Some(&format!("/home/{long_user}")), &[]);
        let nested = format!("/home/{long_user}/Música/{}", "y".repeat(250));
        assert!(nested.len() < 600);
        assert_eq!(
            r.redact(&nested),
            format!("$HOME/Música/{}", "y".repeat(250))
        );
        assert_eq!(
            r.redact(&format!("/mnt/{long_user}-backup/file.flac")),
            format!("/mnt/{long_user}-backup/file.flac")
        );
        // Near the common Windows path limit: redaction neither panics nor
        // matches a prefix inside a longer component.
        let r = redactor(Some(&format!(r"C:\Users\{long_user}")), None, &[]);
        assert_eq!(
            r.redact(&format!(r"C:\Users\{long_user}\mods")),
            r"%USERPROFILE%\mods"
        );
        let long_component = "z".repeat(250);
        assert_eq!(
            r.redact(&format!(r"D:\Games\{long_component}\mods")),
            format!(r"D:\Games\{long_component}\mods")
        );
        let r = redactor(Some(r"C:\Users\Bob"), None, &[]);
        let deep = format!(r"C:\Users\Bob\{}", "folder\\".repeat(400));
        let out = r.redact(&deep);
        assert!(out.starts_with(r"%USERPROFILE%\folder\"));
        assert!(!out.contains("Bob"));
    }

    #[test]
    fn complete_log_lines_survive_concurrent_writers() {
        let dir = std::env::temp_dir().join(format!(
            "vi-radio-log-lines-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.log");
        let threads: Vec<_> = (0..8)
            .map(|worker| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for item in 0..60 {
                        let mut file = std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(&path)
                            .unwrap();
                        let marker = format!("worker={worker} item={item}");
                        let payload = format!("{marker} {}", "x".repeat(4096));
                        append_line(&mut file, 42000 + worker * 100 + item, &payload).unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 480);
        let expected_len: usize = (0..8)
            .flat_map(|w| (0..60).map(move |i| (w, i)))
            .map(|(w, i)| 8 + format!("worker={w} item={i} ").len() + 4096)
            .sum();
        assert_eq!(text.len(), expected_len);
        for (worker, item) in (0..8).flat_map(|w| (0..60).map(move |i| (w, i))) {
            let prefix = format!("{:>6} worker={worker} item={item} ", (42000 + worker * 100 + item) % 100000);
            let line = text
                .lines()
                .find(|line| line.starts_with(&prefix))
                .unwrap_or_else(|| panic!("missing line for {worker}/{item}"));
            assert_eq!(line.len(), prefix.len() + 4096);
            assert!(line[prefix.len()..].bytes().all(|b| b == b'x'));
        }
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        write!(file, "cleanup").unwrap();
        drop(file);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn short_and_interrupted_writes_keep_concurrent_lines_together() {
        #[derive(Clone)]
        struct ShortWriter {
            bytes: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
            interrupt: bool,
        }
        impl Write for ShortWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.interrupt = !self.interrupt;
                if self.interrupt {
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                let count = bytes.len().min(3);
                self.bytes.lock().unwrap().extend_from_slice(&bytes[..count]);
                std::thread::yield_now();
                Ok(count)
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let workers: Vec<_> = (0..4).map(|worker| {
            let mut writer = ShortWriter { bytes: bytes.clone(), interrupt: false };
            std::thread::spawn(move || {
                for item in 0..30 {
                    append_line(&mut writer, 42, &format!("worker={worker} item={item}")).unwrap();
                }
            })
        }).collect();
        for worker in workers { worker.join().unwrap(); }
        let text = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert_eq!(text.lines().count(), 120);
        for worker in 0..4 {
            for item in 0..30 {
                let expected = format!("    42 worker={worker} item={item}");
                assert_eq!(text.lines().filter(|line| *line == expected).count(), 1);
            }
        }
    }
}
