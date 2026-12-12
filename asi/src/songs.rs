//! Step 4: song title and artist on the radio wheel for our station.
//!
//! The wheel's script asks two natives for the playing song's text keys. Their helpers (title image+0x4c0bbd0, artist
//! image+0x4c0bd00, both `(16-byte entity handle*) -> u32 key`) resolve the entity's station, its current track and the
//! track's text ID, and return joaat("<id>s") / joaat("<id>a"), or 0 with no track. Our station has no track, so they
//! return 0 for it. Two detours:
//! - the helpers: when the player's car radio is tuned to our clone (emitter+0x1c0, as the helpers read it), or, on
//!   foot, the headphones are, answer our own keys, whatever the game's answer (item 3 gives the clone a carrier song
//!   with a name of its own). Any other radio on foot (a world radio the player holds) is told by its
//!   song: our keys only when the helper's key is our clone's carrier song's (on_foot_text);
//! - the text lookup (image+0x37580d0 `(ctx, key, flag, out) -> text object`): for our keys, our text objects
//!   {vtable of a real text object, char* to our buffer}; `out` (a text-block reference) is left as it is.
//! The wheel fetches a song's text only when the key changes (a fixed key showed the first song forever, 2026-12-08),
//! so each song gets its own key: base + (generation % 64). tools/radio_link.py bumps the u32 generation at data+0x40
//! after writing new text; the lookup accepts all 64 keys of each range (old keys the UI still holds resolve too).
//! Every detour is a plain `jmp` into a Rust function (no stub frames), and the original runs through a trampoline of
//! its own displaced prologue, so stack walks and exceptions see only real frames.
use crate::game::*;
use crate::{hook, log};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;
use windows_sys::Win32::System::Memory::{VirtualAlloc, MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE};

pub const FN_TITLE_KEY: usize = 0x4c0bbd0;
pub const FN_ARTIST_KEY: usize = 0x4c0bd00;
pub const FN_TEXT_RESOLVE: usize = 0x37580d0;
pub(crate) const PRO_KEY: [u8; 5] = [0x56, 0x48, 0x83, 0xec, 0x50];             // push rsi; sub rsp, 0x50
pub(crate) const PRO_RESOLVE: [u8; 6] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55];   // push r15; push r14; push r13
pub const BUF_MAX: usize = 0x200;
const GEN_OFF: usize = 0x40;     // u32 song generation in the data page, bumped by radio_link
const NKEYS: u32 = 64;
/// A station's current song id, the <id> of the helpers' keys: station+0x20 -> +0xc0 -> u32 at +0x4. Found at run
/// time (2026-12-12): of the paths from our clone to an id whose key the helpers gave for it, the one that followed a
/// carrier song change.
const SONG_PATH: [usize; 3] = [0x20, 0xc0, 0x4];

pub fn joaat(s: &str) -> u32 {
    let mut h: u32 = 0;
    for c in s.bytes() { h = h.wrapping_add(c.to_ascii_lowercase() as u32); h = h.wrapping_add(h << 10); h ^= h >> 6; }
    h = h.wrapping_add(h << 3); h ^= h >> 11; h.wrapping_add(h << 15)
}

static TITLE_KEY: AtomicUsize = AtomicUsize::new(0);
static ARTIST_KEY: AtomicUsize = AtomicUsize::new(0);
static TITLE_OBJ: AtomicUsize = AtomicUsize::new(0);
static ARTIST_OBJ: AtomicUsize = AtomicUsize::new(0);
pub static TITLE_BUF: AtomicUsize = AtomicUsize::new(0);
pub static ARTIST_BUF: AtomicUsize = AtomicUsize::new(0);
static ORIG_TITLE: AtomicUsize = AtomicUsize::new(0);
static ORIG_ARTIST: AtomicUsize = AtomicUsize::new(0);
static ORIG_RESOLVE: AtomicUsize = AtomicUsize::new(0);
static PATCHES: Mutex<Vec<(usize, Vec<u8>)>> = Mutex::new(Vec::new());
static GEN: AtomicUsize = AtomicUsize::new(0);

unsafe fn gen() -> u32 { let g = GEN.load(Ordering::Relaxed); if g == 0 { 0 } else { std::ptr::read_volatile(g as *const u32) % NKEYS } }

/// Wheel queries answered with our keys while the emitter was tuned to our station but not yet "playing" (state != 2,
/// a retune): before 2026-12-10 those frames showed the carrier song's own name. Logged by link.rs.
pub static EARLY: AtomicU32 = AtomicU32::new(0);
pub static EARLY_STATE: AtomicU32 = AtomicU32::new(0);
/// The helpers' key for song `id`: joaat("<id>s") for the title (`suffix` b's'), joaat("<id>a") for the artist.
fn id_key(id: u32, suffix: u8) -> u32 {
    let mut b = [0u8; 11];
    let mut n = b.len() - 1;
    b[n] = suffix;
    let mut x = id;
    loop { n -= 1; b[n] = b'0' + (x % 10) as u8; x /= 10; if x == 0 { break; } }
    joaat(std::str::from_utf8(&b[n..]).unwrap_or(""))
}

/// The helpers' keys (title, artist) for our clone's current song (SONG_PATH), or None while it has none. Read with
/// copies: the song's records go away when its stream stops.
unsafe fn clone_keys(clone: usize) -> Option<(u32, u32)> {
    let p = usize::from_le_bytes(crate::setup::copy::<8>(clone + SONG_PATH[0])?);
    if p <= 0x10000 { return None; }
    let q = usize::from_le_bytes(crate::setup::copy::<8>(p + SONG_PATH[1])?);
    if q <= 0x10000 { return None; }
    let id = u32::from_le_bytes(crate::setup::copy::<4>(q + SONG_PATH[2])?);
    (id != 0).then(|| (id_key(id, b's'), id_key(id, b'a')))
}

/// What a song-text helper answers: our keys, the game's own key, or 0 (no song).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Text { Ours, Game, Silent }

/// On foot (no vehicle emitter). The headphones (R+0xF60) on our clone: ours. Any other radio (a world radio the
/// player holds) never sets R+0xF60, and the helpers' handle is not resolved here, so the station asked about
/// is told by its song: it is ours when the helper's key (`key`) is our clone's current song's (`clone_key`); any other
/// station keeps its own text (a station playing the very same song at that moment would get ours too). Ours plays
/// Spotify (`spotify`, link.rs) or silence (world_radios off, not the player's own radio): then no song, not the
/// carrier's.
fn on_foot_text(cur: usize, clone: usize, key: u32, clone_key: Option<u32>, spotify: bool) -> Text {
    if cur == clone { return Text::Ours; }
    if key == 0 || clone_key != Some(key) { return Text::Game; }
    if spotify { Text::Ours } else { Text::Silent }
}

/// What to answer for the station the helpers were asked about (`key`: their own answer; `artist`: which helper). In a
/// car: ours when the player's car radio is tuned to our clone (driver or passenger), playing or not. The helpers read
/// the station the same way (emitter+0x1c0, no state check: 0x4c0bc3a), so this agrees with them on every frame.
/// player_station() also wants state 2, which a retune leaves for a frame or two: then the carrier's name got through.
/// On foot: on_foot_text.
unsafe fn text_for(key: u32, artist: bool) -> Text {
    let image = crate::image_base(); if image == 0 { return Text::Game; }
    let r = radio_object(image); if r == 0 { return Text::Game; }
    let clone = crate::setup::CLONE.load(Ordering::Relaxed);
    if clone == 0 { return Text::Game; }
    let em = player_emitter(image, r);
    if em == 0 {
        let cur = current_station(r);
        let ck = if cur != clone && key != 0 { clone_keys(clone).map(|(t, a)| if artist { a } else { t }) } else { None };
        return on_foot_text(cur, clone, key, ck, crate::link::spotify_plays());
    }
    if rq(em + EM_STATION) != clone { return Text::Game; }
    let s = rd(em + EM_STATE);
    if s != 2 { EARLY.fetch_add(1, Ordering::Relaxed); EARLY_STATE.store(s, Ordering::Relaxed); }
    Text::Ours
}

// Our keys whenever the station asked about is ours (text_for): with item 3 the station has a carrier song of its
// own (its key is not 0), and that song's name must not show. 0 (no song) while ours plays silence.
unsafe extern "system" fn title_key_hook(handle: usize) -> u32 {
    let f: unsafe extern "system" fn(usize) -> u32 = std::mem::transmute(ORIG_TITLE.load(Ordering::Relaxed));
    let k = f(handle);
    match text_for(k, false) {
        Text::Ours => (TITLE_KEY.load(Ordering::Relaxed) as u32).wrapping_add(gen()),
        Text::Silent => 0,
        Text::Game => k,
    }
}
unsafe extern "system" fn artist_key_hook(handle: usize) -> u32 {
    let f: unsafe extern "system" fn(usize) -> u32 = std::mem::transmute(ORIG_ARTIST.load(Ordering::Relaxed));
    let k = f(handle);
    match text_for(k, true) {
        Text::Ours => (ARTIST_KEY.load(Ordering::Relaxed) as u32).wrapping_add(gen()),
        Text::Silent => 0,
        Text::Game => k,
    }
}
unsafe extern "system" fn resolve_hook(ctx: usize, key: u32, flag: usize, out: usize) -> usize {
    if key.wrapping_sub(TITLE_KEY.load(Ordering::Relaxed) as u32) < NKEYS { return TITLE_OBJ.load(Ordering::Relaxed); }
    if key.wrapping_sub(ARTIST_KEY.load(Ordering::Relaxed) as u32) < NKEYS { return ARTIST_OBJ.load(Ordering::Relaxed); }
    let f: unsafe extern "system" fn(usize, u32, usize, usize) -> usize = std::mem::transmute(ORIG_RESOLVE.load(Ordering::Relaxed));
    f(ctx, key, flag, out)
}

/// Write `text` into a song buffer (UTF-8, cut to fit, NUL-terminated).
pub unsafe fn write_buf(buf: usize, text: &str) {
    if buf == 0 { return; }
    let mut n = text.len().min(BUF_MAX - 1);
    while !text.is_char_boundary(n) { n -= 1; }
    std::ptr::copy_nonoverlapping(text.as_ptr(), buf as *mut u8, n);
    std::ptr::write_bytes((buf + n) as *mut u8, 0, BUF_MAX - n);
}

/// New song: both texts, then a new generation (fresh keys, so the wheel re-reads them). Called by link.rs.
pub unsafe fn set_song(title: &str, artist: &str) {
    write_buf(TITLE_BUF.load(Ordering::SeqCst), title);
    write_buf(ARTIST_BUF.load(Ordering::SeqCst), artist);
    let g = GEN.load(Ordering::SeqCst);
    if g != 0 { std::ptr::write_volatile(g as *mut u32, std::ptr::read_volatile(g as *const u32).wrapping_add(1)); }
}

pub unsafe fn install(image: usize) -> Result<(usize, usize, usize), String> {
    if TITLE_BUF.load(Ordering::SeqCst) != 0 { return Ok((TITLE_BUF.load(Ordering::SeqCst), ARTIST_BUF.load(Ordering::SeqCst), GEN.load(Ordering::SeqCst))); }
    let model = crate::setup::TEXT_OBJ.load(Ordering::SeqCst);
    if model == 0 { return Err("no model text object (set_name has not run)".into()); }
    // data: two text objects {vtable, char*} (+0, +0x10), the song generation (+0x40, zeroed by VirtualAlloc), two buffers
    let data = VirtualAlloc(std::ptr::null(), 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as usize;
    if data == 0 { return Err("VirtualAlloc failed".into()); }
    let (tobj, aobj, tbuf, abuf) = (data, data + 0x10, data + 0x100, data + 0x100 + BUF_MAX);
    std::ptr::write_unaligned(tobj as *mut usize, rq(model)); std::ptr::write_unaligned((tobj + 8) as *mut usize, tbuf);
    std::ptr::write_unaligned(aobj as *mut usize, rq(model)); std::ptr::write_unaligned((aobj + 8) as *mut usize, abuf);
    write_buf(tbuf, "Spotify"); write_buf(abuf, "");
    TITLE_KEY.store(joaat("vi_radio_song_title") as usize, Ordering::SeqCst);
    ARTIST_KEY.store(joaat("vi_radio_song_artist") as usize, Ordering::SeqCst);
    TITLE_OBJ.store(tobj, Ordering::SeqCst); ARTIST_OBJ.store(aobj, Ordering::SeqCst); GEN.store(data + GEN_OFF, Ordering::SeqCst);
    TITLE_BUF.store(tbuf, Ordering::SeqCst); ARTIST_BUF.store(abuf, Ordering::SeqCst);
    // code: trampolines + thunks within rel32 reach of the image
    let page = hook::near_page(image).ok_or("no free page near the image")?;
    let mut at = page;
    // the text lookup first: our keys must resolve before the helpers can hand them out
    hook::detour(&mut at, image + FN_TEXT_RESOLVE, &PRO_RESOLVE, resolve_hook as *const () as usize, false, &ORIG_RESOLVE, &PATCHES)?;
    hook::detour(&mut at, image + FN_TITLE_KEY, &PRO_KEY, title_key_hook as *const () as usize, false, &ORIG_TITLE, &PATCHES)?;
    hook::detour(&mut at, image + FN_ARTIST_KEY, &PRO_KEY, artist_key_hook as *const () as usize, false, &ORIG_ARTIST, &PATCHES)?;
    log(&format!("songs: hooks in (title keys {:#010x}+0..{NKEYS}, artist keys {:#010x}+0..{NKEYS}); buffers title {tbuf:#x} artist {abuf:#x}, generation {:#x}",
        TITLE_KEY.load(Ordering::SeqCst), ARTIST_KEY.load(Ordering::SeqCst), data + GEN_OFF));
    Ok((tbuf, abuf, data + GEN_OFF))
}

/// Restore the patched prologues and give in-flight calls time to leave our code.
pub unsafe fn teardown() {
    let n = hook::undo_detours(&PATCHES);
    log(&format!("songs: {n} hooks removed"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_song_id_gives_the_helpers_keys() {
        for id in [0u32, 7, 1536, 1570, u32::MAX] {
            assert_eq!(id_key(id, b's'), joaat(&format!("{id}s")), "title key of {id}");
            assert_eq!(id_key(id, b'a'), joaat(&format!("{id}a")), "artist key of {id}");
        }
    }

    #[test]
    fn on_foot_only_our_station_gets_our_text() {
        let (clone, other) = (0x1000, 0x2000);
        let (ours, theirs) = (id_key(1570, b's'), id_key(1536, b's'));
        assert_eq!(on_foot_text(clone, clone, 0, None, false), Text::Ours, "headphones on ours, whatever the helper said");
        assert_eq!(on_foot_text(0, clone, ours, Some(ours), true), Text::Ours, "a radio on ours that plays Spotify");
        assert_eq!(on_foot_text(0, clone, ours, Some(ours), false), Text::Silent, "a radio on ours that plays silence");
        assert_eq!(on_foot_text(0, clone, theirs, Some(ours), true), Text::Game, "another station, Spotify plays nearby");
        assert_eq!(on_foot_text(0, clone, theirs, None, true), Text::Game, "our song not known");
        assert_eq!(on_foot_text(0, clone, 0, Some(0), true), Text::Game, "a station without a song");
        assert_eq!(on_foot_text(other, clone, ours, Some(ours), true), Text::Ours, "headphones elsewhere, a radio on ours");
        assert_eq!(on_foot_text(other, clone, theirs, Some(ours), true), Text::Game, "the headphones' own station");
    }
}
