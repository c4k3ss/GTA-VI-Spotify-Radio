//! Self-update from the project's GitHub releases, for installed copies only (`vi_radio.asi` anywhere, or a DLL in a
//! `mods` folder; not the `dev` build). Once per game start, a minute after the station is in: ask GitHub for the
//! latest release; if it is newer than this build, download its asset of this file's name (`vi_radio.asi` or
//! `vi_radio.dll`, the same DLL; size and SHA-256 must match what GitHub reports for it, it must be an x64 DLL, and
//! every function it imports must exist on this PC), rename this file to `<name>.old` (Windows allows renaming a loaded
//! DLL) and put the new one in its place. It loads at the next game start. Loaders take only `.dll` / `.asi` files, so
//! the old copy and the download (`<name>.new`) are never loaded.
//!
//! The new version deletes `<name>.old` once it has run a minute with the station in. Until then it counts its
//! starts; it puts the old DLL back (from the next game start; that start patches nothing) and never downloads that
//! version again when it: rejects the game build the old one ran on, got the game ready twice without running a
//! minute, was loaded four times in a game process without the game getting ready, or cannot record those counts
//! (without them it could never roll back). `vi_radio_update.txt` keeps that state.
//! `auto_update = false` in `vi_radio.toml` next to the DLL turns the download off.
//!
//! Not covered: the process dying between the two renames of a swap (microseconds) leaves only `<name>.old`
//! (and `.new` / `.bad`): rename it back to `<name>` by hand.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::log;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const API_HOST: &str = "api.github.com";
const API_PATH: &str = "/repos/c4k3ss/GTA-VI-Spotify-Radio/releases/latest";
const DL_HOST: &str = "github.com";
/// Release assets are only fetched from here: `<DL_PREFIX><tag>/<asset>`.
const DL_PREFIX: &str = "/c4k3ss/GTA-VI-Spotify-Radio/releases/download/";
/// The release's copies of the DLL: `.asi` for .asi loaders, `.dll` for copies installed as vi_radio.dll (before 0.3).
const ASSET_ASI: &str = "vi_radio.asi";
const ASSET_DLL: &str = "vi_radio.dll";
/// The DLL is under 1 MB; anything this big is a mistake, not an update.
const MAX_DLL: usize = 16 << 20;
const MAX_JSON: usize = 1 << 20;
/// A new version that got the game ready this often without running a minute is put back.
const MAX_STARTS: u32 = 2;
/// A new version loaded this often without the game getting ready is put back (quitting at the menu counts too,
/// so this is higher).
const MAX_BOOTS: u32 = 4;
/// How long a new version runs with the station in before it counts as good.
const CONFIRM_AFTER: Duration = Duration::from_secs(60);

static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

/// A release build installed for play: `vi_radio.asi` (wherever its loader takes it from), or a DLL in a `mods` folder
/// (larp's). The only copies that update (or roll back) themselves; a dev copy loaded by tools/inject.py does not.
fn installed() -> bool {
    let me = crate::our_path();
    !cfg!(feature = "dev") && (is_asi(&me) || crate::our_dir().file_name().is_some_and(|n| n.eq_ignore_ascii_case("mods")))
}
fn is_asi(me: &Path) -> bool { me.extension().is_some_and(|e| e.eq_ignore_ascii_case("asi")) }
/// The release asset this copy updates from: the one of its own kind.
fn asset_for(me: &Path) -> &'static str { if is_asi(me) { ASSET_ASI } else { ASSET_DLL } }
/// `<me>.<what>` next to it: `vi_radio.asi.old`, `vi_radio.dll.new`, ...
fn aside(me: &Path, what: &str) -> PathBuf {
    let mut s = me.as_os_str().to_owned();
    s.push("."); s.push(what);
    PathBuf::from(s)
}
fn file_name(me: &Path) -> String { me.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() }

/// `auto_update = false` (any spacing, `#` comments) in `vi_radio.toml`.
fn opted_out(toml: &str) -> bool {
    toml.lines().any(|l| {
        let l: String = l.split('#').next().unwrap_or("").chars().filter(|c| !c.is_whitespace()).collect();
        l.eq_ignore_ascii_case("auto_update=false")
    })
}

/// Stable versions sort after release candidates with the same major/minor/patch.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Stage { Rc(u64), Stable }

/// The release tags we publish: `1.2.3`, `v1.2.3`, or either with `-rc.N`.
fn parse_version(s: &str) -> Option<(u64, u64, u64, Stage)> {
    let s = s.trim().trim_start_matches('v');
    let (base, stage) = match s.split_once("-rc.") {
        Some((base, rc)) if !rc.is_empty() && rc.bytes().all(|b| b.is_ascii_digit()) => (base, Stage::Rc(rc.parse().ok()?)),
        Some(_) => return None,
        None => (s, Stage::Stable),
    };
    let mut it = base.split('.').map(|p| p.parse::<u64>().ok());
    let v = (it.next()??, it.next()??, it.next()??, stage);
    if it.next().is_some() { return None; }
    Some(v)
}
fn newer(latest: &str, current: &str) -> bool {
    matches!((parse_version(latest), parse_version(current)), (Some(l), Some(c)) if l > c)
}

/// `vi_radio_update.txt`: `installed=<tag>` (put in place, not yet confirmed) with `starts=<n>` (game got ready) and
/// `boots=<n>` (loaded) so far, `skip=<tag>` (rolled back once: never again).
#[derive(Default, Debug, PartialEq, Clone)]
struct State { installed: Option<String>, starts: u32, boots: u32, skip: Option<String> }
impl State {
    fn parse(t: &str) -> State {
        let mut s = State::default();
        for l in t.lines() {
            match l.trim().split_once('=') {
                Some(("installed", v)) if !v.trim().is_empty() => s.installed = Some(v.trim().to_string()),
                Some(("starts", v)) => s.starts = v.trim().parse().unwrap_or(0),
                Some(("boots", v)) => s.boots = v.trim().parse().unwrap_or(0),
                Some(("skip", v)) if !v.trim().is_empty() => s.skip = Some(v.trim().to_string()),
                _ => {}
            }
        }
        s
    }
    fn text(&self) -> String {
        let mut t = String::new();
        if let Some(v) = &self.installed { t += &format!("installed={v}\nstarts={}\nboots={}\n", self.starts, self.boots); }
        if let Some(v) = &self.skip { t += &format!("skip={v}\n"); }
        t
    }
    fn load(dir: &Path) -> State { State::parse(&std::fs::read_to_string(dir.join("vi_radio_update.txt")).unwrap_or_default()) }
    /// Written whole to a temporary file, then renamed over the old one: never half written. Tried three times (a
    /// virus scanner can hold a fresh file for a moment), since a failed write of a pending update rolls it back.
    fn save(&self, dir: &Path) -> std::io::Result<()> {
        let mut r = self.save_once(dir);
        for _ in 0..2 {
            if r.is_ok() { break; }
            std::thread::sleep(Duration::from_millis(100));
            r = self.save_once(dir);
        }
        r
    }
    fn save_once(&self, dir: &Path) -> std::io::Result<()> {
        let p = dir.join("vi_radio_update.txt");
        let t = self.text();
        if t.is_empty() {
            return match std::fs::remove_file(&p) { Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e), _ => Ok(()) };
        }
        let tmp = dir.join("vi_radio_update.txt.tmp");
        std::fs::write(&tmp, t)?;
        std::fs::rename(&tmp, &p)
    }
    fn forget_pending(&mut self) { self.installed = None; self.starts = 0; self.boots = 0; }
}

/// The state if version `current` was just installed in place of `me` and is not yet confirmed; stale state is cleared.
fn pending(dir: &Path, me: &Path, current: &str) -> Option<State> {
    let mut st = State::load(dir);
    let ver = st.installed.clone()?;
    if parse_version(&ver) != parse_version(current) || !aside(me, "old").exists() {
        // the DLL was replaced by hand (or the old copy removed): nothing to watch any more
        st.forget_pending();
        let _ = st.save(dir);
        return None;
    }
    Some(st)
}

/// Put the previous DLL back in place of `me` (it loads from the next game start) and skip this version. True = done.
fn roll_back(dir: &Path, me: &Path, mut st: State, why: &str) -> bool {
    let ver = st.installed.clone().unwrap_or_default();
    let (old, bad) = (aside(me, "old"), aside(me, "bad"));
    let _ = std::fs::remove_file(&bad);
    if let Err(e) = std::fs::rename(me, &bad) {
        log(&format!("update: {ver} {why}, but it cannot be moved aside ({e}); it keeps running"));
        return false;
    }
    if let Err(e) = std::fs::rename(&old, me) {
        match std::fs::rename(&bad, me) {
            Ok(()) => log(&format!("update: {ver} {why}, but the previous version cannot be put back ({e}); {ver} keeps running")),
            Err(e2) => { let n = file_name(me); log(&format!("update: ROLLBACK FAILED ({e}; {e2}): rename {n}.old (or {n}.bad) in \
                                     {} back to {n} by hand", dir.display())) }
        }
        return false;
    }
    st.forget_pending();
    st.skip = Some(ver.clone());
    if let Err(e) = st.save(dir) { log(&format!("update: could not record the rollback ({e}); {ver} may be downloaded again")); }
    log(&format!("update: {ver} {why}; the previous version is back from the next game start, {ver} is skipped from now \
                  on, and this start leaves the game as it is"));
    true
}

/// Start of the start-up thread, before the game-build check. False = do not patch this session (rolled back).
pub fn on_boot() -> bool {
    if !installed() { return true; }
    boot_check(&crate::our_dir(), &crate::our_path(), VERSION)
}
fn boot_check(dir: &Path, me: &Path, current: &str) -> bool {
    let _ = std::fs::remove_file(aside(me, "bad")); // a rolled-back version, no longer loaded
    let _ = std::fs::remove_file(aside(me, "new")); // a download that was never put in place
    let Some(mut st) = pending(dir, me, current) else { return true };
    if st.boots >= MAX_BOOTS {
        return !roll_back(dir, me, st, &format!("was loaded {MAX_BOOTS} times without the game getting ready"));
    }
    st.boots += 1;
    if let Err(e) = st.save(dir) {
        return !roll_back(dir, me, st, &format!("cannot record its boot count ({e})"));
    }
    true
}

/// The game-build check failed: a just-installed version rejecting the build the previous one ran on goes back.
pub fn on_unsupported() {
    if !installed() { return; }
    let (dir, me) = (crate::our_dir(), crate::our_path());
    if let Some(st) = pending(&dir, &me, VERSION) {
        roll_back(&dir, &me, st, "does not accept this game build");
    }
}

/// Start-up, after the game is ready and before anything is patched. False = do not patch this session.
pub fn on_start() -> bool {
    if !installed() { return true; }
    start_check(&crate::our_dir(), &crate::our_path(), VERSION)
}
fn start_check(dir: &Path, me: &Path, current: &str) -> bool {
    let Some(mut st) = pending(dir, me, current) else { return true };
    if st.starts >= MAX_STARTS {
        return !roll_back(dir, me, st, &format!("got the game ready {MAX_STARTS} times without running a minute"));
    }
    st.starts += 1;
    if let Err(e) = st.save(dir) {
        return !roll_back(dir, me, st, &format!("cannot record its ready-start count ({e})"));
    }
    true
}

/// After the station is in: the update thread (confirm a new version, then check for a newer one).
pub fn start() {
    if !installed() { return; }
    let Ok(mut t) = THREAD.lock() else { return };
    if t.is_some() { return; }
    match std::thread::Builder::new().name("vi_radio update".into()).spawn(run) {
        Ok(h) => *t = Some(h),
        Err(e) => log(&format!("update: thread spawn failed: {e}")),
    }
}

/// Unload (vi_link_stop, after QUIT is set): wait for the thread. False = still running (do not unload).
pub fn stop() -> bool {
    let h = match THREAD.lock() { Ok(mut t) => t.take(), Err(_) => return false };
    let Some(h) = h else { return true };
    let t0 = Instant::now();
    while !h.is_finished() {
        if t0.elapsed() > Duration::from_secs(40) {
            log("update: thread did not stop within 40 s");
            if let Ok(mut t) = THREAD.lock() { *t = Some(h); }
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = h.join();
    true
}

fn quit() -> bool { crate::QUIT.load(Ordering::SeqCst) }

fn run() {
    let t0 = Instant::now();
    while t0.elapsed() < CONFIRM_AFTER {
        if quit() { return; }
        std::thread::sleep(Duration::from_millis(200));
    }
    let (dir, me) = (crate::our_dir(), crate::our_path());
    confirm(&dir, &me, VERSION);
    let st = State::load(&dir);
    if opted_out(&std::fs::read_to_string(dir.join("vi_radio.toml")).unwrap_or_default()) {
        log("update: auto_update = false in vi_radio.toml; not checking");
        return;
    }
    match check_and_apply(&dir, &me, VERSION, st.skip.as_deref()) {
        Ok(msg) => log(&format!("update: {msg}")),
        Err(e) => log(&format!("update: check failed ({e}); this version keeps running")),
    }
}

/// This version has run a minute with the station in: it is good, the old copy goes.
fn confirm(dir: &Path, me: &Path, current: &str) {
    let Some(mut st) = pending(dir, me, current) else { return };
    st.forget_pending();
    if let Err(e) = st.save(dir) { log(&format!("update: could not record that {current} runs fine ({e})")); return; }
    let _ = std::fs::remove_file(aside(me, "old"));
    log(&format!("update: {current} ran a minute; the previous version's copy is removed"));
}

struct Release { tag: String, path: String, size: u64, sha256: String }

/// The latest release's tag and its `asset` (vi_radio.asi / vi_radio.dll), from the API's JSON; None = no such asset.
fn parse_release(json: &[u8], asset: &str) -> Result<Option<Release>, String> {
    let v: serde_json::Value = serde_json::from_slice(json).map_err(|e| format!("bad JSON: {e}"))?;
    let tag = v["tag_name"].as_str().ok_or("no tag_name")?.to_string();
    let version = parse_version(&tag).ok_or_else(|| format!("tag {tag:?} is not a version"))?;
    // Auto-update stays on stable releases, even when this installed build is a manually selected RC.
    if v["prerelease"].as_bool() == Some(true) || v["draft"].as_bool() == Some(true) || matches!(version.3, Stage::Rc(_)) {
        return Ok(None);
    }
    let Some(a) = v["assets"].as_array().and_then(|a| a.iter().find(|x| x["name"].as_str() == Some(asset))) else { return Ok(None) };
    let url = a["browser_download_url"].as_str().ok_or("asset without a URL")?;
    // only this repository's own release download for this very tag
    let want = format!("https://{DL_HOST}{DL_PREFIX}{tag}/{asset}");
    if url != want { return Err(format!("unexpected asset URL {url}")); }
    let size = a["size"].as_u64().ok_or("asset without a size")?;
    let sha256 = a["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")).ok_or("asset without a SHA-256 digest")?;
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) { return Err("bad SHA-256 digest".into()); }
    Ok(Some(Release { path: want[8 + DL_HOST.len()..].to_string(), tag, size, sha256: sha256.to_ascii_lowercase() }))
}

/// The download must match GitHub's size and SHA-256 and be an x64 DLL.
fn verify(rel: &Release, data: &[u8]) -> Result<(), String> {
    if data.len() as u64 != rel.size { return Err(format!("size {} differs from the release's {}", data.len(), rel.size)); }
    let got = format!("{:x}", Sha256::digest(data));
    if got != rel.sha256 { return Err("SHA-256 differs from the release's".into()); }
    let rd16 = |o: usize| data.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let pe = data.get(0x3c..0x40).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
    let ok = data.starts_with(b"MZ")
        && pe.is_some_and(|p| data.get(p..p + 4) == Some(b"PE\0\0".as_slice())
            && rd16(p + 4) == Some(0x8664)                      // x64
            && rd16(p + 22).is_some_and(|c| c & 0x2000 != 0)    // IMAGE_FILE_DLL
            && rd16(p + 24) == Some(0x20b));                    // PE32+ optional header
    if !ok { return Err("the download is not an x64 DLL".into()); }
    Ok(())
}

/// Every function the DLL imports exists here (a DLL whose imports do not resolve would not load, and a DLL that
/// does not load cannot roll itself back). Each imported DLL is the one already loaded in the game (larp brings the
/// VC++ runtime itself), else the one in System32.
fn imports_resolve(data: &[u8]) -> Result<(), String> {
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
    let bad = || "malformed import table".to_string();
    let u16_at = |o: usize| data.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let u32_at = |o: usize| data.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let u64_at = |o: usize| data.get(o..o + 8).map(|b| u64::from_le_bytes(b.try_into().unwrap()));
    let pe = u32_at(0x3c).ok_or_else(bad)? as usize;
    let nsec = u16_at(pe + 6).ok_or_else(bad)? as usize;
    let opt = pe + 24;
    let opt_size = u16_at(pe + 20).ok_or_else(bad)? as usize;
    if opt_size < 128 || u32_at(opt + 108).ok_or_else(bad)? < 2 || nsec == 0 { return Err(bad()); }
    let sec = opt + opt_size;
    if data.get(sec..sec + 40 * nsec).is_none() { return Err(bad()); }
    let rva_off = |rva: u32| -> Option<usize> {
        (0..nsec).find_map(|i| {
            let s = sec + 40 * i;
            let (va, vsize, raw, rsize) = (u32_at(s + 12)?, u32_at(s + 8)?, u32_at(s + 20)?, u32_at(s + 16)?);
            if rva < va || rva - va >= vsize.max(rsize) || rva - va >= rsize { return None; }
            raw.checked_add(rva - va).map(|o| o as usize)
        })
    };
    let cstr = |off: usize| -> Option<&str> {
        let s = data.get(off..)?;
        let n = s.iter().take(512).position(|&b| b == 0)?;
        std::str::from_utf8(&s[..n]).ok().filter(|t| !t.is_empty() && t.is_ascii())
    };
    let imp = u32_at(opt + 120).ok_or_else(bad)?; // data directory 1 (imports) of a PE32+ optional header
    if imp == 0 { return Ok(()); }
    let imp = rva_off(imp).ok_or_else(bad)?;
    for k in 0..1024 {
        let d = imp + 20 * k;
        let (oft, name, ft) = (u32_at(d).ok_or_else(bad)?, u32_at(d + 12).ok_or_else(bad)?, u32_at(d + 16).ok_or_else(bad)?);
        if oft == 0 && name == 0 && ft == 0 { return Ok(()); }
        if ft == 0 { return Err(bad()); }
        let dll = rva_off(name).and_then(cstr).ok_or_else(bad)?;
        // Search flags constrain a bare module name, not an absolute/UNC path supplied by the download.
        if dll.bytes().any(|b| matches!(b, b'/' | b'\\' | b':')) || dll == "." || dll == ".." { return Err(bad()); }
        let w: Vec<u16> = dll.encode_utf16().chain(Some(0)).collect();
        let here = unsafe { GetModuleHandleW(w.as_ptr()) };
        let h = if here.is_null() { unsafe { LoadLibraryExW(w.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) } } else { here };
        if h.is_null() { return Err(format!("it needs {dll}, which this PC does not have")); }
        let mut res = Err(bad()); // success requires a terminating zero thunk, even at the iteration limit
        let thunks = rva_off(if oft != 0 { oft } else { ft }).ok_or_else(bad);
        match thunks {
            Err(e) => res = Err(e),
            Ok(t) => for j in 0..65536 {
                let Some(v) = u64_at(t + 8 * j) else { res = Err(bad()); break };
                if v == 0 { res = Ok(()); break; }
                let (p, what) = if v & (1 << 63) != 0 {
                    if v & 0x7fff_ffff_ffff_0000 != 0 { res = Err(bad()); break; }
                    (unsafe { GetProcAddress(h, (v & 0xffff) as usize as *const u8) }, format!("#{}", v & 0xffff))
                } else {
                    if v > 0x7fff_ffff { res = Err(bad()); break; }
                    let Some(n) = rva_off(v as u32 + 2).and_then(cstr) else { res = Err(bad()); break };
                    let c: Vec<u8> = n.bytes().chain(Some(0)).collect();
                    (unsafe { GetProcAddress(h, c.as_ptr()) }, n.to_string())
                };
                if p.is_none() { res = Err(format!("it needs {dll}!{what}, which this PC's Windows does not have")); break; }
            },
        }
        if here.is_null() { unsafe { FreeLibrary(h) }; }
        res?;
    }
    Err(bad())
}

/// One check: a newer release's DLL is downloaded, verified and put in place of `me` (the old one kept as
/// `<name>.old`). Returns what happened.
fn check_and_apply(dir: &Path, me: &Path, current: &str, skip: Option<&str>) -> Result<String, String> {
    let json = unsafe { http_get(API_HOST, API_PATH, "application/vnd.github+json", MAX_JSON)? };
    let asset = asset_for(me);
    let Some(rel) = parse_release(&json, asset)? else { return Ok(format!("the latest release has no {asset}; staying on {current}")) };
    if !newer(&rel.tag, current) { return Ok(format!("up to date ({current}, latest release {})", rel.tag)); }
    if skip.is_some_and(|s| parse_version(s) == parse_version(&rel.tag)) {
        return Ok(format!("{} is out but was rolled back once; staying on {current}", rel.tag));
    }
    if rel.size as usize > MAX_DLL { return Err(format!("{} is {} bytes, too big", rel.tag, rel.size)); }
    let data = unsafe { http_get(DL_HOST, &rel.path, "application/octet-stream", MAX_DLL)? };
    verify(&rel, &data)?;
    imports_resolve(&data).map_err(|e| format!("{} would not load here: {e}", rel.tag))?;
    install(dir, me, &rel.tag, &data)?;
    Ok(format!("{} downloaded (SHA-256 checked); it loads at the next game start ({current} kept as {}.old \
                until it has run a minute)", rel.tag, file_name(me)))
}

/// Put `data` (version `tag`) in place of `me`. The pending state is written first: an update it cannot record
/// (and so could not roll back) is not applied.
fn install(dir: &Path, me: &Path, tag: &str, data: &[u8]) -> Result<(), String> {
    let fresh = aside(me, "new");
    let old = aside(me, "old");
    std::fs::write(&fresh, data).map_err(|e| format!("cannot write {}: {e}", fresh.display()))?;
    let before = State::load(dir);
    let mut st = before.clone();
    st.installed = Some(tag.to_string());
    st.starts = 0;
    st.boots = 0;
    if let Err(e) = st.save(dir) {
        let _ = std::fs::remove_file(&fresh);
        return Err(format!("cannot record the update ({e}); not applied"));
    }
    let undo = |why: String| {
        let _ = before.save(dir);
        let _ = std::fs::remove_file(&fresh);
        Err(why)
    };
    let _ = std::fs::remove_file(&old);
    if let Err(e) = std::fs::rename(me, &old) { return undo(format!("cannot move this DLL aside: {e}")); }
    if let Err(e) = std::fs::rename(&fresh, me) {
        if let Err(e2) = std::fs::rename(&old, me) {
            let n = file_name(me);
            return undo(format!("cannot put the new DLL in place ({e}) nor this one back ({e2}): rename {n}.old \
                                 in {} back to {n} by hand", dir.display()));
        }
        return undo(format!("cannot put the new DLL in place: {e}"));
    }
    Ok(())
}

/// HTTPS GET through WinHTTP (the system's TLS and proxy settings; redirects followed). 200 only, at most `max` bytes.
unsafe fn http_get(host: &str, path: &str, accept: &str, max: usize) -> Result<Vec<u8>, String> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Networking::WinHttp::*;
    struct H(*mut core::ffi::c_void);
    impl Drop for H {
        fn drop(&mut self) { if !self.0.is_null() { unsafe { let _ = WinHttpCloseHandle(self.0); } } }
    }
    let err = |what: &str| format!("{what} failed ({})", windows::core::Error::from_thread());
    let s = H(WinHttpOpen(&HSTRING::from(format!("vi_radio/{VERSION}")), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                          PCWSTR::null(), PCWSTR::null(), 0));
    if s.0.is_null() { return Err(err("WinHttpOpen")); }
    let _ = WinHttpSetTimeouts(s.0, 15_000, 15_000, 15_000, 30_000);
    let c = H(WinHttpConnect(s.0, &HSTRING::from(host), INTERNET_DEFAULT_HTTPS_PORT, 0));
    if c.0.is_null() { return Err(err("WinHttpConnect")); }
    let r = H(WinHttpOpenRequest(c.0, &HSTRING::from("GET"), &HSTRING::from(path), PCWSTR::null(), PCWSTR::null(),
                                 std::ptr::null(), WINHTTP_FLAG_SECURE));
    if r.0.is_null() { return Err(err("WinHttpOpenRequest")); }
    let headers: Vec<u16> = format!("Accept: {accept}\r\n").encode_utf16().collect();
    WinHttpSendRequest(r.0, Some(&headers), None, 0, 0, 0).map_err(|e| format!("request to {host}: {e}"))?;
    WinHttpReceiveResponse(r.0, std::ptr::null_mut()).map_err(|e| format!("response from {host}: {e}"))?;
    let mut status: u32 = 0;
    let mut len = 4u32;
    WinHttpQueryHeaders(r.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, PCWSTR::null(),
                        Some(&mut status as *mut u32 as *mut core::ffi::c_void), &mut len, std::ptr::null_mut())
        .map_err(|e| format!("status from {host}: {e}"))?;
    if status != 200 { return Err(format!("{host} answered HTTP {status}")); }
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        if quit() { return Err("stopping".into()); }
        let mut n = 0u32;
        WinHttpReadData(r.0, buf.as_mut_ptr() as *mut core::ffi::c_void, buf.len() as u32, &mut n)
            .map_err(|e| format!("reading from {host}: {e}"))?;
        if n == 0 { break; }
        out.extend_from_slice(&buf[..n as usize]);
        if out.len() > max { return Err(format!("{host} sent more than {max} bytes")); }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare() {
        assert!(newer("v0.2.0", "0.1.0"));
        assert!(newer("1.0.0", "0.9.9"));
        assert!(!newer("v0.1.0", "0.1.0"));
        assert!(!newer("v0.1.0", "0.2.0"));
        assert!(!newer("latest", "0.1.0"));
        assert!(!newer("v0.2.0.1", "0.1.0"));
        assert!(!newer("v0.3.1", "0.3.2-rc.1"));
        assert!(newer("v0.3.2", "0.3.2-rc.1"));
        assert!(newer("v0.3.2-rc.2", "0.3.2-rc.1"));
        assert!(newer("v0.3.2-rc.10", "0.3.2-rc.2"));
        assert!(!newer("v0.3.2-rc.1", "0.3.2"));
        assert!(!newer("v0.3.2-rc.no", "0.3.1"));
        assert!(!newer("v0.3.2-rc.1.2", "0.3.1"));
        assert!(parse_version("0.3.2-rc.1").is_some());
    }

    #[test]
    fn opt_out() {
        assert!(opted_out("auto_update = false\n"));
        assert!(opted_out("# settings\n  auto_update=false   # no updates\n"));
        assert!(opted_out("AUTO_UPDATE = FALSE"));
        assert!(!opted_out("auto_update = true\n"));
        assert!(!opted_out("# auto_update = false\n"));
        assert!(!opted_out(""));
    }

    #[test]
    fn state_round_trip() {
        let s = State { installed: Some("v0.2.0".into()), starts: 2, boots: 3, skip: Some("v0.1.5".into()) };
        assert_eq!(State::parse(&s.text()), s);
        assert_eq!(State::parse("installed=v0.3.0\r\nstarts=x\r\n"), State { installed: Some("v0.3.0".into()), ..State::default() });
        assert_eq!(State::default().text(), "");
    }

    fn release_json(tag: &str, url: &str, digest: &str) -> Vec<u8> {
        let name = url.rsplit('/').next().unwrap_or("");
        format!(r#"{{"tag_name":"{tag}","assets":[{{"name":"vi_radio.zip","browser_download_url":"x","size":1}},
            {{"name":"{name}","browser_download_url":"{url}","size":448512,"digest":"{digest}"}}]}}"#).into_bytes()
    }

    fn parse_release_dll(json: &[u8]) -> Result<Option<Release>, String> { parse_release(json, ASSET_DLL) }

    #[test]
    fn asset_of_each_kind() {
        let d = format!("sha256:{}", "ab".repeat(32));
        let asi = release_json("v0.3.0", "https://github.com/c4k3ss/GTA-VI-Spotify-Radio/releases/download/v0.3.0/vi_radio.asi", &d);
        // an .asi copy takes the .asi asset, a .dll copy the .dll one (absent here: no update for it)
        assert_eq!(parse_release(&asi, asset_for(Path::new(r"C:\g\plugins\vi_radio.asi"))).unwrap().unwrap().path,
                   "/c4k3ss/GTA-VI-Spotify-Radio/releases/download/v0.3.0/vi_radio.asi");
        assert!(parse_release(&asi, asset_for(Path::new(r"C:\g\Larp\mods\vi_radio.dll"))).unwrap().is_none());
        // the .asi asset's URL must name the .asi file
        let wrong = format!(r#"{{"tag_name":"v0.3.0","assets":[{{"name":"vi_radio.asi","browser_download_url":"https://github.com/c4k3ss/GTA-VI-Spotify-Radio/releases/download/v0.3.0/vi_radio.dll","size":1,"digest":"{d}"}}]}}"#);
        assert!(parse_release(wrong.as_bytes(), ASSET_ASI).is_err());
        assert_eq!(aside(Path::new(r"C:\g\vi_radio.asi"), "old"), Path::new(r"C:\g\vi_radio.asi.old"));
        assert!(is_asi(Path::new("x/VI_RADIO.ASI")) && !is_asi(Path::new("x/vi_radio.dll")));
    }

    #[test]
    fn asi_update_round_trip() {
        // the whole pending/rollback cycle with an .asi copy: its own .old/.bad names
        let dir = temp_mods("asi");
        let me = dir.join("vi_radio.asi");
        std::fs::write(&me, b"new").unwrap();
        std::fs::write(dir.join("vi_radio.asi.old"), b"old").unwrap();
        State { installed: Some("v0.3.0".into()), starts: MAX_STARTS, ..State::default() }.save(&dir).unwrap();
        assert!(!start_check(&dir, &me, "0.3.0"));
        assert_eq!(std::fs::read(&me).unwrap(), b"old");
        assert_eq!(std::fs::read(dir.join("vi_radio.asi.bad")).unwrap(), b"new");
        assert!(boot_check(&dir, &me, "0.2.0"));
        assert!(!dir.join("vi_radio.asi.bad").exists());
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn auto_update_rejects_prereleases_and_drafts() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let stable = release_json("v0.3.2", "https://github.com/c4k3ss/GTA-VI-Spotify-Radio/releases/download/v0.3.2/vi_radio.dll", &digest);
        assert!(parse_release_dll(&stable).unwrap().is_some());
        for field in ["prerelease", "draft"] {
            let mut json: serde_json::Value = serde_json::from_slice(&stable).unwrap();
            json[field] = true.into();
            assert!(parse_release_dll(&serde_json::to_vec(&json).unwrap()).unwrap().is_none());
        }
        let rc = release_json("v0.3.2-rc.1", "https://github.com/c4k3ss/GTA-VI-Spotify-Radio/releases/download/v0.3.2-rc.1/vi_radio.dll", &digest);
        assert!(parse_release_dll(&rc).unwrap().is_none()); // reject RC tags even if GitHub's flag were missing
    }

    #[test]
    fn release_parsing() {
        let d = format!("sha256:{}", "ab".repeat(32));
        let ok = parse_release_dll(&release_json("v0.2.0", "https://github.com/c4k3ss/GTA-VI-Spotify-Radio/releases/download/v0.2.0/vi_radio.dll", &d)).unwrap().unwrap();
        assert_eq!(ok.path, "/c4k3ss/GTA-VI-Spotify-Radio/releases/download/v0.2.0/vi_radio.dll");
        assert_eq!((ok.size, ok.sha256.len()), (448512, 64));
        // another repository, another tag, no digest, a broken digest: refused
        assert!(parse_release_dll(&release_json("v0.2.0", "https://github.com/someone/else/releases/download/v0.2.0/vi_radio.dll", &d)).is_err());
        assert!(parse_release_dll(&release_json("v0.2.0", "https://github.com/c4k3ss/GTA-VI-Spotify-Radio/releases/download/v0.1.0/vi_radio.dll", &d)).is_err());
        assert!(parse_release_dll(&release_json("v0.2.0", "https://github.com/c4k3ss/GTA-VI-Spotify-Radio/releases/download/v0.2.0/vi_radio.dll", "")).is_err());
        assert!(parse_release_dll(&release_json("v0.2.0", "https://github.com/c4k3ss/GTA-VI-Spotify-Radio/releases/download/v0.2.0/vi_radio.dll", "sha256:zz")).is_err());
        assert!(parse_release_dll(br#"{"tag_name":"v0.2.0","assets":[]}"#).unwrap().is_none());
    }

    fn fake_dll(n: usize) -> Vec<u8> {
        let mut d = vec![0u8; n];
        d[..2].copy_from_slice(b"MZ");
        d[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        d[0x80..0x84].copy_from_slice(b"PE\0\0");
        d[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        d[0x96..0x98].copy_from_slice(&0x2022u16.to_le_bytes());
        d[0x98..0x9a].copy_from_slice(&0x20bu16.to_le_bytes());
        d
    }

    #[test]
    fn verify_checks_everything() {
        let d = fake_dll(4096);
        let rel = |size: u64, sha: String| Release { tag: "v9.9.9".into(), path: String::new(), size, sha256: sha };
        let sha = format!("{:x}", Sha256::digest(&d));
        assert!(verify(&rel(4096, sha.clone()), &d).is_ok());
        assert!(verify(&rel(4095, sha.clone()), &d).is_err());
        assert!(verify(&rel(4096, "00".repeat(32)), &d).is_err());
        let mut x86 = d.clone();
        x86[0x84..0x86].copy_from_slice(&0x14cu16.to_le_bytes());
        assert!(verify(&rel(4096, format!("{:x}", Sha256::digest(&x86))), &x86).is_err());
        let mut exe = d.clone();
        exe[0x96..0x98].copy_from_slice(&0x0022u16.to_le_bytes());
        assert!(verify(&rel(4096, format!("{:x}", Sha256::digest(&exe))), &exe).is_err());
    }

    fn temp_mods(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("vi_radio_{tag}_{}", std::process::id())).join("mods");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn rollback_after_failed_starts() {
        let dir = temp_mods("rollback");
        let me = dir.join("vi_radio.dll");
        std::fs::write(&me, b"new").unwrap();
        std::fs::write(dir.join("vi_radio.dll.old"), b"old").unwrap();
        State { installed: Some("v0.3.0".into()), ..State::default() }.save(&dir).unwrap();
        for _ in 0..2 { assert!(boot_check(&dir, &me, "0.3.0") && start_check(&dir, &me, "0.3.0")); }
        assert_eq!((State::load(&dir).starts, State::load(&dir).boots), (2, 2));
        assert!(boot_check(&dir, &me, "0.3.0"));
        assert!(!start_check(&dir, &me, "0.3.0")); // 3rd ready start: rolled back, this start patches nothing
        assert_eq!(std::fs::read(&me).unwrap(), b"old");
        assert_eq!(std::fs::read(dir.join("vi_radio.dll.bad")).unwrap(), b"new");
        assert!(!dir.join("vi_radio.dll.old").exists());
        assert_eq!(State::load(&dir), State { skip: Some("v0.3.0".into()), ..State::default() });
        // the old version's next start: .bad cleaned, nothing pending
        assert!(boot_check(&dir, &me, "0.2.0") && start_check(&dir, &me, "0.2.0"));
        assert!(!dir.join("vi_radio.dll.bad").exists());
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn rollback_when_never_ready() {
        let dir = temp_mods("boots");
        let me = dir.join("vi_radio.dll");
        std::fs::write(&me, b"new").unwrap();
        std::fs::write(dir.join("vi_radio.dll.old"), b"old").unwrap();
        State { installed: Some("v0.3.0".into()), ..State::default() }.save(&dir).unwrap();
        for _ in 0..MAX_BOOTS { assert!(boot_check(&dir, &me, "0.3.0")); }
        assert!(!boot_check(&dir, &me, "0.3.0"));
        assert_eq!(std::fs::read(&me).unwrap(), b"old");
        assert_eq!(State::load(&dir).skip.as_deref(), Some("v0.3.0"));
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn confirm_and_stale_state() {
        let dir = temp_mods("confirm");
        let me = dir.join("vi_radio.dll");
        std::fs::write(&me, b"new").unwrap();
        std::fs::write(dir.join("vi_radio.dll.old"), b"old").unwrap();
        State { installed: Some("v0.3.0".into()), skip: Some("v0.2.5".into()), ..State::default() }.save(&dir).unwrap();
        assert!(boot_check(&dir, &me, "0.3.0") && start_check(&dir, &me, "0.3.0"));
        confirm(&dir, &me, "0.3.0");
        assert!(!dir.join("vi_radio.dll.old").exists());
        assert_eq!(State::load(&dir), State { skip: Some("v0.2.5".into()), ..State::default() });
        // pending for another version (DLL replaced by hand): forgotten, nothing moved
        std::fs::write(dir.join("vi_radio.dll.old"), b"old").unwrap();
        State { installed: Some("v0.4.0".into()), starts: 5, ..State::default() }.save(&dir).unwrap();
        assert!(boot_check(&dir, &me, "0.3.0") && start_check(&dir, &me, "0.3.0"));
        assert_eq!(State::load(&dir), State::default());
        assert_eq!(std::fs::read(&me).unwrap(), b"new");
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn install_records_first_or_not_at_all() {
        let dir = temp_mods("install");
        let me = dir.join("vi_radio.dll");
        std::fs::write(&me, b"cur").unwrap();
        install(&dir, &me, "v0.3.0", b"next").unwrap();
        assert_eq!(std::fs::read(&me).unwrap(), b"next");
        assert_eq!(std::fs::read(dir.join("vi_radio.dll.old")).unwrap(), b"cur");
        assert_eq!(State::load(&dir), State { installed: Some("v0.3.0".into()), ..State::default() });
        // the state cannot be written (a folder in the way): nothing is swapped
        std::fs::remove_file(dir.join("vi_radio_update.txt")).unwrap();
        std::fs::create_dir(dir.join("vi_radio_update.txt.tmp")).unwrap();
        assert!(install(&dir, &me, "v0.4.0", b"later").is_err());
        assert_eq!(std::fs::read(&me).unwrap(), b"next");
        assert!(!dir.join("vi_radio.dll.new").exists());
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn failed_counter_write_rolls_back() {
        for ready in [false, true] {
            let dir = temp_mods(if ready { "start_save" } else { "boot_save" });
            let me = dir.join("vi_radio.dll");
            std::fs::write(&me, b"new").unwrap();
            std::fs::write(dir.join("vi_radio.dll.old"), b"old").unwrap();
            State { installed: Some("v0.3.0".into()), ..State::default() }.save(&dir).unwrap();
            std::fs::create_dir(dir.join("vi_radio_update.txt.tmp")).unwrap();
            assert!(!if ready { start_check(&dir, &me, "0.3.0") } else { boot_check(&dir, &me, "0.3.0") });
            assert_eq!(std::fs::read(&me).unwrap(), b"old");
            let _ = std::fs::remove_dir_all(dir.parent().unwrap());
        }
    }

    #[test]
    fn malformed_imports_are_rejected() {
        let mut d = fake_dll(0x4000);
        d[0x86..0x88].copy_from_slice(&1u16.to_le_bytes()); // one section
        d[0x94..0x96].copy_from_slice(&240u16.to_le_bytes());
        d[0x104..0x108].copy_from_slice(&16u32.to_le_bytes()); // directory count
        d[0x110..0x114].copy_from_slice(&0x1000u32.to_le_bytes()); // imports
        let sec = 0x188;
        for (off, v) in [(8, 0x3000u32), (12, 0x1000), (16, 0x3000), (20, 0x200)] {
            d[sec + off..sec + off + 4].copy_from_slice(&v.to_le_bytes());
        }
        for (off, v) in [(0x200, 0x1080u32), (0x20c, 0x1040), (0x210, 0x1080)] {
            d[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
        d[0x240..0x24d].copy_from_slice(b"kernel32.dll\0");
        d[0x280..0x288].copy_from_slice(&0x1100u64.to_le_bytes());
        d[0x302..0x316].copy_from_slice(b"GetCurrentProcessId\0");
        imports_resolve(&d).unwrap();
        for thunk in [0x1_0000_1100u64, 0x8000_0000_0001_0001, 0xffff_ffff] {
            let mut x = d.clone();
            x[0x280..0x288].copy_from_slice(&thunk.to_le_bytes());
            assert!(imports_resolve(&x).is_err());
        }
        for name in [b"C:\\bad.dll\0".as_slice(), b"\\\\host\\x.dll\0".as_slice()] {
            let mut x = d.clone();
            x[0x240..0x240 + name.len()].copy_from_slice(name);
            assert_eq!(imports_resolve(&x).unwrap_err(), "malformed import table");
        }
        let mut x = d.clone();
        x[sec + 20..sec + 24].copy_from_slice(&0xffff_f200u32.to_le_bytes());
        x[0x110..0x114].copy_from_slice(&0x2000u32.to_le_bytes());
        assert!(imports_resolve(&x).is_err()); // raw offset must not wrap back into the file
        let mut x = d.clone();
        x[0x86..0x88].fill(0); // header-only image is not a loadable update
        assert!(imports_resolve(&x).is_err());
        let t = 0x4000;
        let mut x = d.clone();
        x.resize(t + 8 * 65536 + 8, 0);
        let size = (x.len() - 0x200) as u32;
        x[sec + 8..sec + 12].copy_from_slice(&size.to_le_bytes());
        x[sec + 16..sec + 20].copy_from_slice(&size.to_le_bytes());
        x[0x200..0x204].copy_from_slice(&((t - 0x200 + 0x1000) as u32).to_le_bytes());
        for thunk in x[t..t + 8 * 65536].chunks_exact_mut(8) { thunk.copy_from_slice(&0x1100u64.to_le_bytes()); }
        assert!(imports_resolve(&x).is_err()); // limit reached without a zero terminator
    }

    /// Our own release DLL's imports resolve; a renamed import does not.
    #[test]
    fn imports_of_our_dll() {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release/vi_radio.dll");
        let Ok(d) = std::fs::read(&p) else { println!("no {} (build it first)", p.display()); return };
        imports_resolve(&d).unwrap();
        let name = b"WinHttpQueryHeaders\0";
        let at = d.windows(name.len()).position(|w| w == name).expect("WinHttpQueryHeaders import");
        let mut e = d.clone();
        e[at + 7] = b'X';
        let err = imports_resolve(&e).unwrap_err();
        assert!(err.contains("WinHttpXueryHeaders"), "{err}");
        let _ = imports_resolve(&fake_dll(4096)); // a header-only fake: no panic
    }

    /// Network: the real API and a real asset download (redirects included), checked against GitHub's digest.
    /// `cargo test --release -- --ignored live`
    #[test]
    #[ignore]
    fn live_github() {
        let json = unsafe { http_get(API_HOST, API_PATH, "application/vnd.github+json", MAX_JSON) }.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&json).unwrap();
        let tag = v["tag_name"].as_str().unwrap();
        println!("latest release {tag}");
        let a = v["assets"].as_array().unwrap().iter().find(|a| a["name"].as_str() == Some("vi_radio.zip")).unwrap();
        let path = format!("{DL_PREFIX}{tag}/vi_radio.zip");
        let data = unsafe { http_get(DL_HOST, &path, "application/octet-stream", MAX_DLL) }.unwrap();
        assert_eq!(data.len() as u64, a["size"].as_u64().unwrap());
        assert_eq!(format!("sha256:{:x}", Sha256::digest(&data)), a["digest"].as_str().unwrap());
        println!("downloaded {} bytes, digest matches", data.len());
    }

    /// A loaded DLL can be renamed aside and replaced (what check_and_apply does to the running copy).
    #[test]
    #[ignore]
    fn live_swap_of_loaded_dll() {
        use windows_sys::Win32::Foundation::FreeLibrary;
        use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;
        let dir = std::env::temp_dir().join(format!("vi_radio_swap_{}", std::process::id())).join("mods");
        std::fs::create_dir_all(&dir).unwrap();
        let me = dir.join("vi_radio.dll");
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release/vi_radio.dll");
        std::fs::copy(&src, &me).unwrap();
        let w: Vec<u16> = me.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
        let h = unsafe { LoadLibraryW(w.as_ptr()) };
        assert!(!h.is_null(), "LoadLibraryW failed");
        assert!(std::fs::write(&me, b"x").is_err(), "a loaded DLL should not be writable");
        std::fs::rename(&me, dir.join("vi_radio.dll.old")).unwrap();
        std::fs::write(dir.join("vi_radio.dll.new"), fake_dll(4096)).unwrap();
        std::fs::rename(dir.join("vi_radio.dll.new"), &me).unwrap();
        assert_eq!(std::fs::read(&me).unwrap().len(), 4096);
        unsafe { FreeLibrary(h) };
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
}
