//! Which tab of a browser plays Spotify's web player or YouTube Music (player.rs Browser), read from the browser's tab
//! strip through Windows' accessibility interface (UI Automation), on the link thread. Windows' media controls name
//! only the browser, and Chromium hands them to whichever tab started playing last (a video started in another tab
//! takes them over), so the site, and the song while another tab holds them, come from the tabs' names.
//!
//! Measured 2026-12-29 (.plans/probes) in Chrome, Edge and Firefox Developer Edition, with the window minimized too:
//! a tab is a TabItem whose class name is the browser's (Chromium "Tab", Firefox "tabbrowser-tab"); one that plays
//! sound has a mute button (Chromium: class "AlertIndicatorButton", also on a pinned tab, which has no close button;
//! Firefox: automation id "main-button"). Its name is the page's title, plus Chromium's states after " - "
//! (" - Audio playing", " - Pinned", Edge " - Memory usage - 231 MB"). YouTube Music's title is "<song> | YouTube Music"
//! (plain "YouTube Music" before it sets one); Spotify's web player's is "<song> • <artists>" while it plays, else the
//! page's ("<playlist> | Spotify"). Only the tab strip is read, never a page: reading a page would switch on Chromium's
//! accessibility for pages (more CPU in the browser), and Chromium shows only the front tab's page anyway. The strip is
//! found once per window (a search from the window down through its containers only, never into a page, for the first
//! tab, then the tab list it sits in: a Tab element, Firefox "tabbrowser-tabs") and then searched alone, pinned tabs and
//! tab groups included.
//! The first read switches on Firefox's accessibility support (a little CPU in Firefox, none in the game).
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::*;

/// UIA calls into a busy or hung browser give up after this (artists.rs's).
const TIMEOUT_MS: u32 = 1500;
/// A browser's tabs are read again after this at the soonest (link.rs asks every tick it needs them).
pub const READ_EVERY: Duration = Duration::from_secs(1);
/// A browser window with no tabs (picture in picture, an app window, DevTools, a pop-up) is searched again after this;
/// one that could not be read (UI Automation failed) after FAILED_AGAIN, its browser's tabs unreadable meanwhile.
const NO_TABS_AGAIN: Duration = Duration::from_secs(60);
const FAILED_AGAIN: Duration = Duration::from_secs(5);
/// The search for a window's tab strip looks into this many containers at most, this deep at most (Firefox's tabs sit 3
/// below its window, Chrome's about 8).
const STRIP_CALLS: u32 = 200;
const STRIP_DEPTH: u32 = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Site { Spotify, YouTubeMusic }

impl Site {
    /// Its face (player.rs): what the wheel shows while the station plays it.
    pub fn face(self) -> usize {
        match self { Site::Spotify => crate::player::SPOTIFY_FACE, Site::YouTubeMusic => crate::player::YOUTUBE_MUSIC_FACE }
    }
    pub fn name(self) -> &'static str { match self { Site::Spotify => "Spotify's web player", Site::YouTubeMusic => "YouTube Music" } }
}

/// One tab as read: its name, whether it shows the mute button (plays sound), and its element (to know it again).
struct Tab {
    name: String,
    playing: bool,
    elem: Option<IUIAutomationElement>,
}

/// What a tab's name says (kind).
#[derive(Clone, PartialEq, Debug)]
enum Kind {
    /// YouTube Music, with the song's title if its name has one.
    YouTubeMusic(String),
    /// "<title> • <artists>": Spotify's web player playing a song, if the media controls or the tab seen before say so
    /// (another page could be named so).
    SpotifySong(String, String),
    /// A page of Spotify's (its name ends "| Spotify", or Spotify's own start page).
    SpotifyPage,
    Other,
}

/// The tab playing (or last seen with) Spotify's web player or YouTube Music.
#[derive(Clone, PartialEq, Debug)]
pub struct Music {
    pub site: Site,
    pub playing: bool,
    /// The song as the tab's name shows it (empty if it shows none): YouTube Music's title only, Spotify's title and
    /// artists (as Spotify writes them, "A, B, C").
    pub title: String,
    pub artists: String,
    /// Another tab of the browser plays sound too (then the media controls may be that tab's).
    pub others_playing: bool,
    /// The media controls' title when the tabs were read (empty: none).
    pub media_title: String,
    /// Which read this is (+1 at each read of the tabs; the same between two reads).
    pub read: u64,
}

impl Music {
    /// The media controls' title is not this tab's song (its name names one).
    fn other_song(&self) -> bool { !self.title.is_empty() && !same(&self.media_title, &self.title) }

    /// It plays for the station: its tab plays sound, and the media controls say Playing (`media_playing`) or may be
    /// another tab's (another tab plays sound too, or they show another song: a paused video can keep them). Alone and
    /// showing its song, the tab's mute button would say so for a moment after a pause (Chromium keeps it a while).
    pub fn plays(&self, media_playing: bool) -> bool {
        self.playing && (media_playing || self.others_playing || self.other_song())
    }

    /// The media controls show another tab than this one (the worst case, link.rs): this tab plays, the media controls'
    /// title is not its song, and another tab plays too or they are not playing (a paused video kept them). Alone with
    /// them playing, a mismatch is the tab name and the media controls changing songs a moment apart.
    pub fn shows_other(&self, media_playing: bool) -> bool {
        self.playing && self.other_song() && (self.others_playing || !media_playing)
    }
}

/// A browser's tabs as last read.
#[derive(Clone, PartialEq, Debug)]
pub enum Found {
    /// Its tabs could not be read (UI Automation unavailable, no window).
    Unreadable,
    /// No tab of Spotify's web player or YouTube Music.
    NoMusic,
    Music(Music),
}

/// A tab's name without Chromium's states: everything from the first " - " after `from` on.
fn cut_states(name: &str, from: usize, chromium: bool) -> &str {
    if !chromium { return name; }
    match name[from..].find(" - ") { Some(i) => &name[..from + i], None => name }
}

/// What a tab's name says (see the module's measurements).
fn kind(name: &str, chromium: bool) -> Kind {
    const YTM: &str = "YouTube Music";
    if let Some(i) = name.find(" | YouTube Music") {
        return Kind::YouTubeMusic(name[..i].trim().to_string());
    }
    // before the page names the song: "YouTube Music", in Chromium with its states after " - "
    if name == YTM || (chromium && name.starts_with(YTM) && name[YTM.len()..].starts_with(" - ")) {
        return Kind::YouTubeMusic(String::new());
    }
    if let Some((title, rest)) = name.rsplit_once(" \u{2022} ") {
        let artists = cut_states(rest, 0, chromium).trim();
        if !title.trim().is_empty() && !artists.is_empty() {
            return Kind::SpotifySong(title.trim().to_string(), artists.to_string());
        }
    }
    // a page of Spotify's: Chromium's states cut first (they come after the page title)
    let page = if chromium { name.split(" - Audio").next().unwrap_or(name) } else { name };
    let page = page.trim_end();
    if page.ends_with("| Spotify") || page.contains("| Spotify - ") || page.starts_with("Spotify - Web Player") || page.starts_with("Spotify \u{2013} Web Player") {
        return Kind::SpotifyPage;
    }
    Kind::Other
}

/// The same text, ignoring case and the spaces around it.
pub(crate) fn same(a: &str, b: &str) -> bool { a.trim().eq_ignore_ascii_case(b.trim()) }

/// The music tab among `tabs`, from their names (pure, for the tests): playing tabs first, then one whose song is the
/// media controls' (`media`: title, artist), then the first. A "<title> • <artists>" tab counts as Spotify's only if it
/// shows the media controls' song (its title: how Spotify's web player writes the artist there is not measured) or is
/// the tab confirmed as Spotify's before (`known(i)`, asked only then).
fn pick(names: &[(&str, bool)], chromium: bool, media: Option<(&str, &str)>, known: impl Fn(usize) -> bool) -> Option<(usize, Music)> {
    let mut found: Vec<(usize, Music, bool)> = Vec::new(); // index, music, shows the media controls' song
    for (i, &(name, playing)) in names.iter().enumerate() {
        let (site, title, artists) = match kind(name, chromium) {
            Kind::YouTubeMusic(t) => (Site::YouTubeMusic, t, String::new()),
            Kind::SpotifySong(t, a) => {
                let shows = media.is_some_and(|(mt, _)| same(&t, mt));
                if !shows && !known(i) { continue; }
                (Site::Spotify, t, a)
            }
            Kind::SpotifyPage => (Site::Spotify, String::new(), String::new()),
            Kind::Other => continue,
        };
        let shows = !title.is_empty() && media.is_some_and(|(mt, _)| same(&title, mt));
        let media_title = media.map_or(String::new(), |(mt, _)| mt.to_string());
        found.push((i, Music { site, playing, title, artists, others_playing: false, media_title, read: 0 }, shows));
    }
    let rank = |m: &(usize, Music, bool)| (m.1.playing, m.2);
    let best = found.iter().enumerate().max_by(|(ia, a), (ib, b)| rank(a).cmp(&rank(b)).then(ib.cmp(ia)))?.1;
    let mut m = best.1.clone();
    m.others_playing = names.iter().enumerate().any(|(i, t)| i != best.0 && t.1);
    Some((best.0, m))
}

struct Uia {
    uia: IUIAutomation,
    cache: IUIAutomationCacheRequest, // Name + ClassName + AutomationId, and the same for the children
    walk: IUIAutomationCacheRequest,  // ControlType + ClassName (find_strip)
    all: IUIAutomationCondition,      // every element (find_strip: a container's children)
}

/// The tab reader: the UIA client, and per browser window the tab strip found last (read again without a search).
pub struct Tabs {
    uia: Option<Uia>,
    init_failed: Option<Instant>,
    strips: Vec<(&'static str, isize, IUIAutomationElement)>, // player key, window, its tab strip
    no_tabs: Vec<(&'static str, isize, Instant, bool)>,       // player key, window searched without a tab, when, failed
    last: Vec<(&'static str, Instant, Found)>,                // per player key: read when, what was found
    known: Vec<(&'static str, IUIAutomationElement)>,         // per player key: the tab confirmed as Spotify's
    reads: u64,
}

impl Tabs {
    pub const fn new() -> Self {
        Self { uia: None, init_failed: None, strips: Vec::new(), no_tabs: Vec::new(), last: Vec::new(), known: Vec::new(), reads: 0 }
    }

    fn ready(&mut self) -> bool {
        if self.uia.is_some() { return true; }
        if self.init_failed.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) { return false; }
        match unsafe { init() } {
            Ok(u) => { self.uia = Some(u); true }
            Err(e) => { crate::log(&format!("tabs: UI Automation unavailable: {e}")); self.init_failed = Some(Instant::now()); false }
        }
    }

    /// The music tab of browser `p` (Spotify's web player or YouTube Music), read at most every READ_EVERY (else the
    /// last read's answer); `media`: the browser's media controls' song (title, artist), asked for only when the tabs
    /// are read.
    pub fn music(&mut self, p: &'static crate::player::Player, media: impl FnOnce() -> Option<(String, String)>) -> Found {
        if let Some((_, t, m)) = self.last.iter().find(|l| l.0 == p.key) {
            if t.elapsed() < READ_EVERY { return m.clone(); }
        }
        let m = self.read_music(p, media);
        match self.last.iter_mut().find(|l| l.0 == p.key) {
            Some(l) => { l.1 = Instant::now(); l.2 = m.clone(); }
            None => self.last.push((p.key, Instant::now(), m.clone())),
        }
        m
    }

    /// The last read's answer is no longer good (the station switched app, a song changed): the next music() reads.
    pub fn forget(&mut self, key: &str) { self.last.retain(|l| l.0 != key); }

    fn read_music(&mut self, p: &'static crate::player::Player, media: impl FnOnce() -> Option<(String, String)>) -> Found {
        let Some(b) = p.browser else { return Found::Unreadable };
        let Some(tabs) = self.read(p) else { return Found::Unreadable };
        let Some(uia) = self.uia.as_ref().map(|u| u.uia.clone()) else { return Found::Unreadable };
        self.reads += 1;
        let media = media();
        let known_elem = self.known.iter().find(|k| k.0 == p.key).map(|k| k.1.clone());
        let known = |i: usize| known_elem.as_ref().is_some_and(|e| tabs[i].elem.as_ref()
            .is_some_and(|x| unsafe { uia.CompareElements(x, e) }.map_or(false, |r| r.as_bool())));
        let names: Vec<(&str, bool)> = tabs.iter().map(|t| (t.name.as_str(), t.playing)).collect();
        let Some((i, mut m)) = pick(&names, b.chromium, media.as_ref().map(|(t, a)| (t.as_str(), a.as_str())), known) else {
            return Found::NoMusic;
        };
        m.read = self.reads;
        // a Spotify tab found by its song or its page: known again later, while another tab holds the media controls
        if m.site == Site::Spotify {
            if let Some(e) = tabs[i].elem.clone() {
                self.known.retain(|k| k.0 != p.key);
                self.known.push((p.key, e));
            }
        }
        Found::Music(m)
    }

    /// Every tab of browser `p`'s windows (the top-level windows of its main process). None if its tabs can't be read.
    fn read(&mut self, p: &'static crate::player::Player) -> Option<Vec<Tab>> {
        let b = p.browser?;
        if !self.ready() { return None; }
        let root = p.root()?;
        let wins = windows_of(root);
        // only this browser's: Chrome's and Edge's tabs share a class
        self.strips.retain(|s| s.0 != p.key || wins.contains(&s.1));
        self.no_tabs.retain(|s| s.0 != p.key
            || (wins.contains(&s.1) && s.2.elapsed() < if s.3 { FAILED_AGAIN } else { NO_TABS_AGAIN }));
        let u = self.uia.as_ref()?;
        let mut out = Vec::new();
        let mut failed = false;
        for hwnd in wins {
            if let Some(s) = self.no_tabs.iter().find(|s| s.0 == p.key && s.1 == hwnd) { failed |= s.3; continue; }
            // the tab strip found before; gone or empty (the window rebuilt it): searched for again
            let strip = self.strips.iter().find(|s| s.0 == p.key && s.1 == hwnd).map(|s| s.2.clone());
            let mut got = strip.and_then(|s| unsafe { tabs_under(u, &s, b) }).filter(|t| !t.is_empty());
            if got.is_none() {
                self.strips.retain(|s| s.0 != p.key || s.1 != hwnd);
                match unsafe { find_strip(u, hwnd, b) } {
                    Ok(Some(s)) => {
                        // a strip found with a tab in it whose tabs can't be listed: the window could not be read
                        got = unsafe { tabs_under(u, &s, b) }.filter(|t| !t.is_empty());
                        if got.is_some() { self.strips.push((p.key, hwnd, s)); }
                        else { failed = true; self.no_tabs.push((p.key, hwnd, Instant::now(), true)); }
                    }
                    Ok(None) => self.no_tabs.push((p.key, hwnd, Instant::now(), false)),
                    Err(()) => { failed = true; self.no_tabs.push((p.key, hwnd, Instant::now(), true)); }
                }
            }
            out.extend(got.unwrap_or_default());
        }
        // a window that could not be read may hold the music tab: not "no music"
        if failed { None } else { Some(out) }
    }
}

unsafe fn init() -> windows::core::Result<Uia> {
    let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
    if let Ok(u2) = windows::core::Interface::cast::<IUIAutomation2>(&uia) {
        let _ = u2.SetConnectionTimeout(TIMEOUT_MS);
        let _ = u2.SetTransactionTimeout(TIMEOUT_MS);
    }
    let cache = uia.CreateCacheRequest()?;
    cache.AddProperty(UIA_NamePropertyId)?;
    cache.AddProperty(UIA_ClassNamePropertyId)?;
    cache.AddProperty(UIA_AutomationIdPropertyId)?;
    cache.SetTreeScope(TreeScope(TreeScope_Element.0 | TreeScope_Children.0))?;
    let walk = uia.CreateCacheRequest()?;
    walk.AddProperty(UIA_ControlTypePropertyId)?;
    walk.AddProperty(UIA_ClassNamePropertyId)?;
    let all = uia.CreateTrueCondition()?;
    Ok(Uia { uia, cache, walk, all })
}

/// A browser tab (TabItem of one of the browser's tab classes).
unsafe fn tab_condition(u: &Uia, b: &crate::player::Browser) -> Option<IUIAutomationCondition> {
    let mut class: Option<IUIAutomationCondition> = None;
    for &c in b.tab_classes {
        let one = u.uia.CreatePropertyCondition(UIA_ClassNamePropertyId, &VARIANT::from(c)).ok()?;
        class = Some(match class { None => one, Some(any) => u.uia.CreateOrCondition(&any, &one).ok()? });
    }
    u.uia.CreateAndCondition(
        &u.uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_TabItemControlTypeId.0)).ok()?,
        &class?).ok()
}

/// Window `hwnd`'s tab strip: the first tab, searched for from the window down in tree order (the strip comes before
/// the page) through containers only (windows, panes, groups, toolbars, tab lists, custom elements), never into a page
/// (a Document), STRIP_CALLS / STRIP_DEPTH at most; then the tab list above it (a Tab element, up to 4 levels up; else
/// the tab's parent). Ok(None): no tab in that window (or none within those bounds); Err: the window could not be read.
unsafe fn find_strip(u: &Uia, hwnd: isize, b: &crate::player::Browser) -> Result<Option<IUIAutomationElement>, ()> {
    let w = u.uia.ElementFromHandle(HWND(hwnd as _)).map_err(|_| ())?;
    let containers = [UIA_WindowControlTypeId, UIA_PaneControlTypeId, UIA_GroupControlTypeId, UIA_ToolBarControlTypeId,
                      UIA_TabControlTypeId, UIA_CustomControlTypeId];
    let mut stack: Vec<(IUIAutomationElement, u32)> = vec![(w, 0)];
    let mut calls = 0;
    let mut first = None;
    let mut failed = false; // a container below the window could not be read: the strip may be in it
    'search: while let Some((e, depth)) = stack.pop() {
        if calls >= STRIP_CALLS { break; }
        calls += 1;
        let kids = match e.FindAllBuildCache(TreeScope_Children, &u.all, &u.walk) {
            Ok(k) => k,
            Err(_) if depth == 0 => return Err(()), // the window itself
            Err(_) => { failed = true; continue }
        };
        let mut deeper = Vec::new();
        let Ok(n) = kids.Length() else { failed = true; continue };
        for i in 0..n.max(0) {
            let Ok(k) = kids.GetElement(i) else { failed = true; continue };
            let Ok(ct) = k.CachedControlType() else { failed = true; continue };
            if ct == UIA_TabItemControlTypeId {
                match k.CachedClassName() {
                    Ok(c) if b.tab_classes.contains(&c.to_string().as_str()) => { first = Some(k); break 'search; }
                    Ok(_) => {}
                    Err(_) => failed = true,
                }
            } else if depth + 1 < STRIP_DEPTH && containers.contains(&ct) {
                deeper.push(k);
            }
        }
        stack.extend(deeper.into_iter().rev().map(|k| (k, depth + 1)));
    }
    let Some(first) = first else { return if failed { Err(()) } else { Ok(None) } };
    let walker = u.uia.ControlViewWalker().map_err(|_| ())?;
    let parent = walker.GetParentElement(&first).map_err(|_| ())?;
    let mut e = parent.clone();
    for _ in 0..4 {
        if e.CurrentControlType().ok() == Some(UIA_TabControlTypeId) { return Ok(Some(e)); }
        match walker.GetParentElement(&e) { Ok(up) => e = up, Err(_) => break }
    }
    Ok(Some(parent))
}

/// The tabs under the strip `e`, with whether each shows the mute button. None if any of it could not be read (a tab
/// missed could be the one playing). A tab without children (Chromium's pinned tab that plays nothing has no button)
/// comes back from UI Automation as no child list at all: no mute button.
unsafe fn tabs_under(u: &Uia, e: &IUIAutomationElement, b: &crate::player::Browser) -> Option<Vec<Tab>> {
    let arr = e.FindAllBuildCache(TreeScope_Descendants, &tab_condition(u, b)?, &u.cache).ok()?;
    let mut out = Vec::new();
    for i in 0..arr.Length().ok()?.max(0) {
        let t = arr.GetElement(i).ok()?;
        let name = t.CachedName().ok()?.to_string();
        let mut playing = false;
        if let Ok(kids) = t.GetCachedChildren() {
            for j in 0..kids.Length().ok()?.max(0) {
                let k = kids.GetElement(j).ok()?;
                let class = k.CachedClassName().ok()?.to_string();
                let id = k.CachedAutomationId().ok()?.to_string();
                if b.marker_class.is_some_and(|c| class == c) || b.marker_id.is_some_and(|m| id == m) { playing = true; }
            }
        }
        out.push(Tab { name, playing, elem: Some(t) });
    }
    Some(out)
}

/// The visible top-level windows of process `pid` (a minimized one counts), unowned and with a title: its browser
/// windows.
fn windows_of(pid: u32) -> Vec<isize> {
    use windows_sys::Win32::Foundation::{BOOL, HWND as RawHwnd, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    struct Found { pid: u32, out: Vec<isize> }
    unsafe extern "system" fn each(h: RawHwnd, lp: LPARAM) -> BOOL {
        let f = &mut *(lp as *mut Found);
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, &mut pid);
        if pid == f.pid && IsWindowVisible(h) != 0 && GetWindow(h, GW_OWNER).is_null() && GetWindowTextLengthW(h) > 0 {
            f.out.push(h as isize);
        }
        1
    }
    let mut f = Found { pid, out: Vec::new() };
    unsafe { EnumWindows(Some(each), &mut f as *mut Found as LPARAM); }
    f.out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no(_: usize) -> bool { false }

    /// Live, read-only: every browser's music tab as the station would see it, read twice (the second from the
    /// cached strip). cargo test --release --lib live_tabs -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_tabs() {
        unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
        let mut t = Tabs::new();
        for p in crate::player::PLAYERS.iter().filter(|p| p.browser.is_some()) {
            for round in 0..2 {
                let t0 = Instant::now();
                let r = p.root().map(|pid| windows_of(pid).len());
                let tabs = t.read(p);
                let ms = t0.elapsed().as_secs_f32() * 1000.0;
                println!("{} round {round}: root windows {r:?}, {} tabs in {ms:.1} ms", p.key, tabs.as_ref().map_or(-1, |v| v.len() as i32));
                if round == 0 { for x in tabs.iter().flatten() { println!("  {}{}", if x.playing { "[playing] " } else { "" }, x.name); } }
            }
            t.last.clear();
            println!("  music: {:?}", t.music(p, || None));
        }
    }

    #[test]
    fn names_as_measured() {
        // YouTube Music, in Chromium (states after " - ") and in Firefox
        assert_eq!(kind("DWNPLY Pax | YouTube Music - Audio playing", true), Kind::YouTubeMusic("DWNPLY Pax".into()));
        assert_eq!(kind("tipla (feat. Trap House Moldova) | YouTube Music - Pinned - Audio playing", true),
                   Kind::YouTubeMusic("tipla (feat. Trap House Moldova)".into()));
        assert_eq!(kind("De la | YouTube Music - Audio playing - Memory usage - 231 MB", true), Kind::YouTubeMusic("De la".into()));
        assert_eq!(kind("YouTube Music - Audio playing", true), Kind::YouTubeMusic(String::new()));
        assert_eq!(kind("YouTube Music", false), Kind::YouTubeMusic(String::new()));
        // Firefox adds no states: a page whose title starts so is another page
        assert_eq!(kind("YouTube Music - Wikipedia", false), Kind::Other);
        // Spotify's web player playing, both browsers; a title with a dash keeps it (only the artists lose Chromium's states)
        assert_eq!(kind("Sticle \u{2022} Ian, werkin - Audio playing", true), Kind::SpotifySong("Sticle".into(), "Ian, werkin".into()));
        assert_eq!(kind("MOGUL \u{2022} Amuly, MVRCU, Ian, YNG Raul", false),
                   Kind::SpotifySong("MOGUL".into(), "Amuly, MVRCU, Ian, YNG Raul".into()));
        assert_eq!(kind("Song - Remix \u{2022} A - Pinned - Audio playing", true), Kind::SpotifySong("Song - Remix".into(), "A".into()));
        // Spotify's pages (paused, browsing)
        assert_eq!(kind("\u{2020}sotto\u{2020} - playlist by \u{2020}c4k3ss\u{2020} | Spotify", false), Kind::SpotifyPage);
        assert_eq!(kind("\u{2020}sotto\u{2020} - playlist by \u{2020}c4k3ss\u{2020} | Spotify - Audio playing", true), Kind::SpotifyPage);
        assert_eq!(kind("Spotify - Web Player: Music for everyone", true), Kind::SpotifyPage);
        // others
        assert_eq!(kind("(1143) Why Everyone Is Quitting Forza Horizon 6 - YouTube - Audio playing", true), Kind::Other);
        assert_eq!(kind("New Tab", true), Kind::Other);
        assert_eq!(kind("youtube music - Search - Memory usage - 109 MB", true), Kind::Other);
        assert_eq!(kind("GTA VI PC mods: launchers, menus and multiplayer | PortWatch", false), Kind::Other);
    }

    #[test]
    fn the_playing_music_tab_is_picked() {
        // YouTube Music playing behind a video that holds the media controls (Chrome, 2026-12-29)
        let tabs = [("Facem Cashu | YouTube Music - Audio playing", true),
                    ("(1143) Why Everyone Is Quitting Forza Horizon 6 - YouTube - Audio playing", true), ("New Tab", false)];
        let (i, m) = pick(&tabs, true, Some(("Why Everyone Is Quitting Forza Horizon 6", "The Aussie Gamer")), no).unwrap();
        assert_eq!((i, m.site, m.playing, m.title.as_str(), m.others_playing), (0, Site::YouTubeMusic, true, "Facem Cashu", true));
        // a paused YouTube Music tab still tells the site
        let (_, m) = pick(&[("YouTube Music", false), ("New Tab", false)], false, None, no).unwrap();
        assert_eq!((m.site, m.playing, m.others_playing), (Site::YouTubeMusic, false, false));
        // a playing one wins over a paused one
        let (i, m) = pick(&[("A | YouTube Music", false), ("B | YouTube Music - Audio playing", true)], true, None, no).unwrap();
        assert_eq!((i, m.others_playing), (1, false));
        // no music tab
        assert!(pick(&[("New Tab", false), ("x - YouTube - Audio playing", true)], true, None, no).is_none());
    }

    #[test]
    fn playing_and_the_worst_case() {
        let m = |playing: bool, others: bool, title: &str, media: &str| Music { site: Site::YouTubeMusic, playing,
            title: title.into(), artists: String::new(), others_playing: others, media_title: media.into(), read: 1 };
        // alone, the media controls showing its song: their state decides (a paused tab keeps its mute button a moment)
        assert!(m(true, false, "A", "A").plays(true));
        assert!(!m(true, false, "A", " a ").plays(false));
        assert!(!m(false, false, "A", "A").plays(true));
        // with another tab sounding the media controls may be that tab's: its own button decides
        assert!(m(true, true, "A", "Some video").plays(false));
        assert!(m(true, true, "A", "A").plays(false));
        assert!(!m(false, true, "A", "Some video").plays(true));
        // the media controls kept by a paused video (another song, not playing): it plays, and that is the worst case
        assert!(m(true, false, "A", "Some video").plays(false));
        assert!(m(true, false, "A", "Some video").shows_other(false));
        // the worst case with the video playing
        assert!(m(true, true, "A", "Some video").shows_other(true));
        assert!(!m(true, true, "A", " a ").shows_other(true));
        // alone with the media controls playing: a mismatch is a song change seen a moment apart, not the worst case
        assert!(!m(true, false, "A", "B").shows_other(true));
        assert!(m(true, false, "A", "B").plays(true));
        // not playing, or no song in its name: nothing to tell
        assert!(!m(false, true, "A", "Some video").shows_other(false));
        assert!(!m(true, true, "", "Some video").shows_other(false));
        assert!(!m(true, false, "", "Some video").plays(false));
    }

    #[test]
    fn a_spotify_song_tab_counts_once_confirmed() {
        let tab = [("MOGUL \u{2022} Amuly, MVRCU, Ian, YNG Raul", true)];
        // the media controls show its song: Spotify's
        let (_, m) = pick(&tab, false, Some(("MOGUL", "Amuly, MVRCU, Ian, YNG Raul")), no).unwrap();
        assert_eq!((m.site, m.title.as_str(), m.artists.as_str()), (Site::Spotify, "MOGUL", "Amuly, MVRCU, Ian, YNG Raul"));
        // the title decides, whatever the media controls say the artist is
        assert!(pick(&tab, false, Some(("MOGUL", "Amuly")), no).is_some());
        assert!(pick(&tab, false, Some((" mogul ", "")), no).is_some());
        assert!(pick(&tab, false, Some(("MOGUL (Remix)", "Amuly, MVRCU, Ian, YNG Raul")), no).is_none());
        // another page named "x • y" with nothing to confirm it: not taken for Spotify's
        assert!(pick(&tab, false, Some(("Some video", "A channel")), no).is_none());
        assert!(pick(&tab, false, None, no).is_none());
        // the tab confirmed before (a video holds the media controls now): still Spotify's, with its new song
        let (_, m) = pick(&[("Next \u{2022} Artist - Audio playing", true), ("x - YouTube - Audio playing", true)], true,
                          Some(("x", "chan")), |i| i == 0).unwrap();
        assert_eq!((m.site, m.title.as_str(), m.artists.as_str(), m.others_playing), (Site::Spotify, "Next", "Artist", true));
        // a Spotify page is Spotify's without a song
        let (_, m) = pick(&[("Liked Songs | Spotify", false)], false, None, no).unwrap();
        assert_eq!((m.site, m.title.as_str()), (Site::Spotify, ""));
    }
}
