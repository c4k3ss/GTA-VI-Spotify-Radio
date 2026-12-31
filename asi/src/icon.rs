//! Step 3: the wheel icon, in an icon slot of our own. The wheel resolves a row's 64-bit icon key through the asset
//! registry (image+0x4f66960) to an 8-byte entry {texture description index : 12, ..., pack : byte 4, mip slot : u16 at
//! +6}, reads the slot (`g_tex_mip_slots`, 16-byte entries {texture, u16 refs, u16 next free, residency bytes}) and draws
//! that texture's view (+0x28). Our row (setup.rs, a row of our own) carries OWN_KEY, a key no pack has. Only the wheel's own two lookups (the row size,
//! return address image+0x15be97c, and the draw, image+0x4037a2d) get our entry for it; the wheel's loaded checks
//! (image+0x13b8a20 from LOADED_SITES) are told it is loaded. Every other caller sees an unknown key, as for any key no
//! pack has: the game's texture cache falls back to its placeholder, its stream request for the key never completes,
//! both harmless (the lab tests of 2026-12-14, D:\gta6-re\out\icon-notes.md).
//! Our entry lives in a page of ours that is never freed and names a mip slot taken from the game's own allocator
//! (image+0x55cc180, lock-free), holding our texture with a standing ref: nothing of the game's knows the entry, so
//! nothing releases the slot (a save load released every game icon slot and left ours alone).
//! The texture is made with the title's creation thunk (larp's `tex_create_thunk(owner, desc, 1, 2, placement, bind, 0,
//! clear, 0, 0)`), placed over a buffer of ours holding 256x256 RGBA8 pixels in row-major layout (bind bit 5 -> D3D
//! layout word 1 = linear, which larp uploads without detiling). The open wheel can retain that texture/view, so they
//! stay stable; covers change the view's descriptor pointer (+0x18), never the descriptor records or resources a
//! submitted draw might still use. Function addresses are this build's.
use crate::game::*;
use crate::{hook, log, probe};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Memory::{VirtualAlloc, MEM_COMMIT, MEM_RESERVE, MEM_RESET, PAGE_READWRITE};

pub const FN_TLS_INIT: usize = 0x55db994;   // sub_1455DB994(): the calling thread's static TLS block
pub const G_TLS_INDEX: usize = 0x6e08b2c;   // u32: the title's static TLS slot
pub const FN_D3D_DESC: usize = 0xc4b010;    // tex_desc_to_d3d_desc_thunk(out[64], desc, bind, 1): writes 64 bytes, see SPARE
pub const FN_CREATE: usize = 0x5204e60;     // tex_create_thunk(owner, desc, cpu, mapping, placement, bind, gpu, clear, packed, existing) -> texture
pub const G_SLOTS: usize = 0x9c3e108;       // g_tex_mip_slots: pointer to the 16-byte slots
const G_SLOT_N: usize = 0x92a7f4c;          // u32: slots in g_tex_mip_slots
const G_SLOT_USED: usize = 0x9c3e118;       // u32: slots in use
/// Free slots there must be before we take one: the allocator stops the game (int3) when none is left, and other
/// threads may take some between our check and our call.
const SLOT_MARGIN: u32 = 256;
const FN_SLOT_ALLOC: usize = 0x55cc180;     // (entry): pops a free slot into entry+6, refs 0 (int3 when none is left)
const G_DESC: usize = 0x9c3e1d0;            // 0x38-byte texture descriptions (an entry's low 12 bits); +8 u16 width, u16 height
const DESC_CLASS: u64 = 0x10;               // the description of the game's 256 x 256 station icons
const FN_LOADED: usize = 0x13b8a20;         // (obj) -> bool: is the asset keyed at obj+8 loaded?
const PRO_LOOKUP: [u8; 5] = [0x56, 0x48, 0x83, 0xec, 0x20];       // push rsi; sub rsp, 0x20
const PRO_LOADED: [u8; 6] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55]; // push r15; push r14; push r13
/// Return addresses (image offsets) of the wheel's registry lookups: the row size (image+0x15be960) and the draw
/// (image+0x4037a10). Only these get our entry.
const LOOKUP_SITES: [usize; 2] = [0x15be97c, 0x4037a2d];
/// Return addresses of the wheel's loaded checks: the widget's request (image+0x13b8880), right before the draw
/// (image+0x22cabb0), and the widget update (image+0x15be700).
const LOADED_SITES: [usize; 3] = [0x13b88dc, 0x22cad08, 0x15be7a6];
/// Our row's icon key: no pack of this build has it (checked at install).
pub const OWN_KEY: u64 = 0xf878_d05e_3192_c97e;
pub const W: usize = 256; pub const H: usize = 256; pub const PIXELS: usize = W * H * 4;

/// Desired content: the base Spotify texture or a cover. The slot itself always holds ICON_TEX.
pub static TEX: AtomicUsize = AtomicUsize::new(0);
pub static ICON_TEX: AtomicUsize = AtomicUsize::new(0);
/// The followed app's logo (player.rs icon) as a texture, shown whenever no cover is: at first our slot's own texture
/// (ICON_TEX, over the pixels of the app followed at install, ICON_FOR); after a switch (player = auto) another, made
/// like a cover over pixels of its own (logo()).
static LOGO_TEX: AtomicUsize = AtomicUsize::new(0);
/// The app (index into player.rs PLAYERS) whose logo ICON_BUF holds.
static ICON_FOR: AtomicUsize = AtomicUsize::new(0);
/// A logo asked for (link.rs switch_to): the app's key and its pixels. keep() makes it.
static LOGO_WANT: Mutex<Option<(&'static str, Vec<u8>)>> = Mutex::new(None);
/// The logos made: (app key, pixel buffer, texture). Kept for when the station switches back, never freed (the game may
/// still hold them).
static LOGOS: Mutex<Vec<(&'static str, usize, usize)>> = Mutex::new(Vec::new());
/// icon_rgba.bin is the icon for every app: no logo switches.
static CUSTOM: AtomicBool = AtomicBool::new(false);
// Original descriptor record of the stable view, restored when a song has no artwork.
static ICON_RECORD: AtomicUsize = AtomicUsize::new(0);
// The descriptor record keep() last left in the stable view (steer_view); 0 = the view is not written to again.
static VIEW_RECORD: AtomicUsize = AtomicUsize::new(0);
// The base pixels; their texture is made once the game's own station icons are loaded.
static ICON_BUF: AtomicUsize = AtomicUsize::new(0);
/// Our registry entry, once its slot holds our texture (the hooks answer with it only then); 0 = not yet, or no more.
static ENTRY: AtomicUsize = AtomicUsize::new(0);
/// Our mip slot (address of its 16 bytes), kept for the checks in keep().
static SLOT: AtomicUsize = AtomicUsize::new(0);
static IMAGE: AtomicUsize = AtomicUsize::new(0);
static ORIG_LOOKUP: AtomicUsize = AtomicUsize::new(0);
static ORIG_LOADED: AtomicUsize = AtomicUsize::new(0);
static PATCHES: Mutex<Vec<(usize, Vec<u8>, Vec<u8>)>> = Mutex::new(Vec::new());
/// keep() runs under it and vi_icon_remove waits for it, so a removal never lands in the middle of a keep() that is
/// publishing our entry or steering a view. (At process exit removal does not run at all: see DllMain.)
static KEEP: Mutex<()> = Mutex::new(());
/// Every texture we made: never taken for the game's own.
static OURS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// Covers (art.rs): each its own pixel buffer and texture, kept for when the cover comes back (the next song of the
/// album). larp reads a texture's pixels when a view is made over them, at the next frame's submission at the latest;
/// once MAX_COVERS are kept, the one shown longest ago makes room: the new cover gets fresh memory and a new texture
/// over it, in its slot. Fresh, because a renderer can keep a picture by the memory it lives in: VODKA's Native renderer
/// showed a buffer's first cover for every new texture over that buffer (2026-12-29: Pardon My Back showed the
/// session's first cover, written to buffer 0 thirty-two covers before). The old buffer is never freed (nor is the
/// texture over it); its pages are only given back as RAM (MEM_RESET, still readable; Native keeps looking over the
/// memory of textures it holds, which brings them back), up to RETIRED_MAX buffers, past which the old buffer is written
/// again (right on Legacy, its pixels read MAX_COVERS covers ago, a minute or more).
/// The buffer written is never the one on the wheel.
struct Cover { hash: u64, buf: usize, tex: usize, used: u64 }
struct Art {
    want: Option<Option<(u64, Vec<u8>)>>, // asked for, not shown yet: Some(None) = the Spotify icon
    shown: Option<u64>,                    // the cover on the wheel (None: the Spotify icon)
    covers: Vec<Cover>,
    uses: u64,
    at: Option<Instant>,
    retired: usize,                        // cover buffers left behind for fresh memory (RETIRED_MAX)
}
static ART: Mutex<Art> = Mutex::new(Art { want: None, shown: None, covers: Vec::new(), uses: 0, at: None, retired: 0 });
const MAX_COVERS: usize = 32; // 8 MB of pixels
/// Most cover buffers left behind for fresh memory: 128 MB of address space and commit, none of it RAM.
const RETIRED_MAX: usize = 512;
/// Covers go up at most this often.
const ART_EVERY: Duration = Duration::from_millis(250);

#[inline] unsafe fn wq(a: usize, v: usize) { core::ptr::write_unaligned(a as *mut usize, v) }
#[inline] unsafe fn rw(a: usize) -> u16 { core::ptr::read_unaligned(a as *const u16) }

/// `ret` is one of `sites` (image offsets of return addresses).
#[inline] fn called_from(ret: usize, sites: &[usize]) -> bool {
    sites.contains(&ret.wrapping_sub(IMAGE.load(Ordering::Relaxed)))
}

/// The registry lookup (image+0x4f66960, called all the time): a compare, then the game's own function.
unsafe extern "system" fn lookup_hook(key: u64, a2: u64, ret: usize) -> u64 {
    if key == OWN_KEY {
        let e = ENTRY.load(Ordering::Acquire);
        if e != 0 && called_from(ret, &LOOKUP_SITES) { return e as u64; }
    }
    let f: unsafe extern "system" fn(u64, u64) -> u64 = std::mem::transmute(ORIG_LOOKUP.load(Ordering::Relaxed));
    f(key, a2)
}

/// The loaded check (image+0x13b8a20(obj), key at obj+8): from the wheel's sites, our key is loaded once published.
unsafe extern "system" fn loaded_hook(obj: u64, a2: u64, ret: usize) -> u64 {
    if ENTRY.load(Ordering::Acquire) != 0 && called_from(ret, &LOADED_SITES) && rq(obj as usize + 8) as u64 == OWN_KEY { return 1; }
    let f: unsafe extern "system" fn(u64, u64) -> u64 = std::mem::transmute(ORIG_LOADED.load(Ordering::Relaxed));
    f(obj, a2)
}

/// Read-only readiness check (start-up from Larp\mods\): the texture slot table exists.
pub unsafe fn ready(image: usize) -> bool { rq(image + G_SLOTS) != 0 }

/// larp's `tls_ready`: the title's TLS block for this thread, made if its byte +8 is still 0.
unsafe fn tls_ready(image: usize) {
    // once per thread: the check below does not always see the block init made, and init must not run on every keep()
    thread_local! { static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
    if DONE.with(|d| d.replace(true)) { return; }
    let array: usize;
    std::arch::asm!("mov {}, gs:[0x58]", out(reg) array, options(nostack, readonly, preserves_flags));
    let block = rq(array + 8 * rd(image + G_TLS_INDEX) as usize);
    if block == 0 || rb(block + 8) == 0 {
        let init: unsafe extern "system" fn() -> usize = std::mem::transmute(image + FN_TLS_INIT);
        let b = init(); log(&format!("icon: tls_init -> {b:#x} (block was {block:#x})"));
    }
}

/// The registry's entry for `key`, through the game's function (before our hook goes in) or our hook's original.
unsafe fn lookup(image: usize, key: u64) -> usize {
    let o = ORIG_LOOKUP.load(Ordering::SeqCst);
    let f: unsafe extern "system" fn(u64, u64) -> u64 = std::mem::transmute(if o != 0 { o } else { image + probe::FN_LOOKUP });
    f(key, 0) as usize
}

/// The game's own station icons are loaded (a wheel row other than ours has its texture resident): the point from
/// which a texture of ours made now is usable on the wheel. Read-only.
unsafe fn game_icons_loaded(image: usize) -> bool {
    let r = radio_object(image); if r == 0 { return false; }
    let slots = rq(image + G_SLOTS); if slots == 0 { return false; }
    let tab = rq(r + crate::setup::O_TAB); let n = (rd(r + crate::setup::O_TAB_CNT) & 0xffff) as usize;
    for i in 0..n.min(64) {
        let row = tab + i * 0x18;
        let key = rq(row + 8) as u64;
        if rd(row) == crate::setup::RC_HASH || key == 0 || key == OWN_KEY { continue; }
        let e = lookup(image, key); if e == 0 { continue; }
        let s = slots + 16 * rw(e + 6) as usize;
        if rw(e + 6) != 0 && rq(s) != 0 && rb(s + 0xc).min(rb(s + 0xe)) != 0 { return true; }
    }
    false
}

/// rage_tex_desc: the game's 256 x 256 station icon class with the format changed to R8G8B8A8_UNORM (0x1c) and the
/// swizzle byte (+8) zeroed: tex_desc_to_d3d_desc then writes layout word 0x100 (swizzle 0), larp's linear layout (rows
/// aligned to 256 bytes: our 1024-byte rows as they are). A nonzero swizzle gives 0x100|swizzle, tiled.
const DESC: [u8; 16] = [0x00, 0x01, 0x00, 0x01, 0x01, 0x00, 0x01, 0x1c, 0x00, 0x00, 0x01, 0x00, 0x40, 0x00, 0x00, 0x00];
const BIND: u64 = 8; // shader resource, as the mip sites pass it

/// Every buffer handed to title code is this big and zeroed past what it is known to use, so a title function that
/// reads or writes further than that stays inside it. tex_desc_to_d3d_desc writes 64 bytes (its last store is a zero
/// qword at +0x38), not the 56 this DLL gave it up to v0.3.0: the 8 bytes past the end zeroed whatever the compiler
/// put next on the stack. The rustc 1.93 builds put nothing that mattered there; the rustc 1.100 release build put our
/// wheel row there, and read address 0x8 a few lines later (the v0.3.0 crash as the game world loads, issue #1).
const SPARE: usize = 256;

/// The title wrote into the spare part of a buffer (past `used` bytes, all zeros before): logged once per call site.
fn spare_used(what: &str, buf: &[u8], used: usize) {
    if let Some(i) = buf[used..].iter().position(|&b| b != 0) {
        log(&format!("icon: {what} has bytes written past its first {used} (at +{:#x}); kept inside the spare room", used + i));
    }
}

/// A texture of ours over `buf` (PIXELS bytes, filled before: the view's creation is when larp reads them), `owner` the
/// icon key it is made for. 0 = failed.
unsafe fn create_over(image: usize, buf: usize, owner: u64) -> usize {
    let mut desc = [0u8; SPARE];
    desc[..DESC.len()].copy_from_slice(&DESC);
    let mut placement = [0u8; SPARE];
    placement[0x10..0x18].copy_from_slice(&(buf as u64).to_le_bytes());
    placement[0x18..0x20].copy_from_slice(&(PIXELS as u64).to_le_bytes());
    let mut clear = [0u8; SPARE];
    let create: unsafe extern "system" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64 = std::mem::transmute(image + FN_CREATE);
    let t = create(owner, desc.as_mut_ptr() as u64, 1, 2, placement.as_mut_ptr() as u64, BIND, 0,
                   clear.as_mut_ptr() as u64, 0, 0) as usize;
    // once: what the title does with them is the same for every texture
    static CHECKED: std::sync::Once = std::sync::Once::new();
    CHECKED.call_once(|| { spare_used("desc", &desc, DESC.len()); spare_used("placement", &placement, 48); spare_used("clear", &clear, 16); });
    if t != 0 { if let Ok(mut o) = OURS.lock() { o.push(t); } }
    t
}

/// The game's draw path (image+0x3a0c3) reads texture+0x28 -> view+0x18 -> descriptor record.
unsafe fn view_record(texture: usize) -> usize {
    if texture == 0 { return 0; }
    let view = rq(texture + 0x28);
    if view == 0 { 0 } else { rq(view + 0x18) }
}

/// One aligned pointer swap. Cached texture/view pointers remain valid; old descriptor records stay untouched.
unsafe fn retarget_view(view: usize, record: usize) -> bool {
    if view == 0 || record == 0 || rq(view + 0x18) == record { return false; }
    wq(view + 0x18, record);
    true
}

/// retarget_view only while the view still holds what keep() left there (`left`; 0 = stopped). Nothing else changes
/// that pointer while the texture lives; anything else there, the texture is being taken down: the view is not written
/// again. Returns what keep() leaves there now (0: stopped).
unsafe fn steer_view(view: usize, left: usize, record: usize) -> usize {
    if left == 0 || view == 0 || rq(view + 0x18) != left { return 0; }
    if retarget_view(view, record) { record } else { left }
}

/// art.rs: show this cover (`hash` of its pixels; 256x256 RGBA8, PIXELS bytes) on the wheel, or the Spotify icon again
/// (None). keep() does it.
pub fn show_art(cover: Option<(u64, Vec<u8>)>) {
    if cover.as_ref().is_some_and(|(_, p)| p.len() != PIXELS) { return; }
    if let Ok(mut a) = ART.lock() { a.want = Some(cover); }
}

/// link.rs switch_to: the station follows app `key` now, its logo (`icon`, a PNG) goes on the wheel where no cover is.
pub fn show_logo(key: &'static str, icon: &'static [u8]) {
    if CUSTOM.load(Ordering::SeqCst) { return; }
    let px = match crate::art::decode_icon(icon) {
        Ok(Some(px)) if px.len() == PIXELS => px,
        _ => { log(&format!("icon: the {key} logo could not be read; the icon stays as it is")); return; }
    };
    if let Ok(mut w) = LOGO_WANT.lock() { *w = Some((key, px)); }
}

/// The logo show_logo asked for, made into a texture (or the one made before for that app), then on the wheel unless a
/// cover is. Never over a buffer the wheel shows: each logo has its own.
unsafe fn logo(image: usize) {
    let Some((key, px)) = LOGO_WANT.lock().ok().and_then(|mut w| w.take()) else { return };
    let Ok(mut logos) = LOGOS.lock() else { return };
    let at = logos.iter().position(|l| l.0 == key);
    let t = match at.map(|i| logos[i]) {
        Some((_, _, t)) if t != 0 => t,
        made => {
            // a buffer of an earlier failed try (never shown) is used again
            let buf = match made {
                Some((_, b, _)) => b,
                None => VirtualAlloc(std::ptr::null(), 0x40000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as usize,
            };
            if buf == 0 { log("icon: no memory for a logo"); return; }
            std::ptr::copy_nonoverlapping(px.as_ptr(), buf as *mut u8, PIXELS);
            let t = create_over(image, buf, OWN_KEY);
            let t = if t != 0 && view_record(t) != 0 { t } else { 0 };
            match at { Some(i) => logos[i].2 = t, None => logos.push((key, buf, t)) }
            if t == 0 { log(&format!("icon: the {key} logo's texture/view not ready; the wheel keeps what it shows (tried again at the next switch to it)")); return; }
            t
        }
    };
    LOGO_TEX.store(t, Ordering::SeqCst);
    let cover = ART.lock().map(|a| a.shown.is_some()).unwrap_or(false);
    if !cover { TEX.store(t, Ordering::SeqCst); }
    log(&format!("icon: the {key} logo -> texture {t:#x}{}", if cover { " (shown when no cover is)" } else { "" }));
}

/// What the wheel shows or is about to: the hash of a cover, or None for the Spotify icon. A cover that could not be
/// made is not shown, so art.rs asks for it again at its next read.
pub fn art_target() -> Option<u64> {
    let Ok(a) = ART.lock() else { return None };
    match &a.want { Some(w) => w.as_ref().map(|(h, _)| *h), None => a.shown }
}

/// The cover art.rs asked for, made into a texture whose view record keep() then puts in our texture's view.
unsafe fn art(image: usize) {
    let icon = ICON_TEX.load(Ordering::SeqCst); if icon == 0 { return; }
    let Ok(mut a) = ART.lock() else { return };
    if a.at.is_some_and(|t| t.elapsed() < ART_EVERY) { return; }
    let Some(want) = a.want.take() else { return };
    a.at = Some(Instant::now());
    let Some((hash, px)) = want else {
        a.shown = None;
        let logo = match LOGO_TEX.load(Ordering::SeqCst) { 0 => icon, l => l };
        if TEX.swap(logo, Ordering::SeqCst) != logo { log(&format!("icon: no cover: the {} icon again", crate::player::face().name)); }
        return;
    };
    a.uses += 1;
    let now = a.uses;
    // a cover kept from before: its texture as it is
    if let Some(c) = a.covers.iter_mut().find(|c| c.tex != 0 && c.hash == hash) {
        c.used = now;
        let t = c.tex;
        a.shown = Some(hash);
        TEX.store(t, Ordering::SeqCst);
        log(&format!("icon: cover -> texture {t:#x} (kept)"));
        return;
    }
    let shown = TEX.load(Ordering::SeqCst);
    // a buffer without a texture first (a failed creation)
    let slot = if let Some(i) = a.covers.iter().position(|c| c.tex == 0) {
        i
    } else if a.covers.len() < MAX_COVERS {
        let buf = VirtualAlloc(std::ptr::null(), 0x40000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as usize;
        if buf == 0 { log("icon: no memory for a cover"); return; }
        a.covers.push(Cover { hash: 0, buf, tex: 0, used: 0 });
        a.covers.len() - 1
    } else {
        // the one shown longest ago, never the one on the wheel
        let i = match a.covers.iter().enumerate().filter(|(_, c)| c.tex != shown).min_by_key(|(_, c)| c.used) {
            Some((i, _)) => i,
            None => return,
        };
        // the new cover in fresh memory (see Cover); without any, the old buffer is written again
        if a.retired < RETIRED_MAX {
            let buf = VirtualAlloc(std::ptr::null(), 0x40000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as usize;
            if buf != 0 {
                let old = a.covers[i].buf;
                VirtualAlloc(old as *const core::ffi::c_void, 0x40000, MEM_RESET, PAGE_READWRITE);
                a.covers[i].buf = buf;
                a.retired += 1;
                if a.retired == 1 {
                    log(&format!("icon: {MAX_COVERS} covers kept; each new one gets fresh memory from now on (a renderer can keep \
                                  a picture by its memory), the old buffers' RAM given back"));
                }
                if a.retired == RETIRED_MAX {
                    log(&format!("icon: {RETIRED_MAX} cover buffers left behind; old buffers are written again from now on"));
                }
            }
        }
        i
    };
    let c = &mut a.covers[slot];
    // the slot's old cover goes (a failed creation below leaves the slot empty, never with pixels it does not show)
    c.hash = 0; c.tex = 0;
    std::ptr::copy_nonoverlapping(px.as_ptr(), c.buf as *mut u8, PIXELS);
    let t = create_over(image, c.buf, OWN_KEY);
    if t == 0 || view_record(t) == 0 { log("icon: cover texture/view not ready; not cached, the wheel keeps what it shows"); return; }
    *c = Cover { hash, buf: c.buf, tex: t, used: now };
    a.shown = Some(hash);
    TEX.store(t, Ordering::SeqCst);
    log(&format!("icon: cover -> texture {t:#x} (buffer {slot})"));
}

/// Our entry: a mip slot from the game's allocator holding `tex` with a standing ref and resident marks, named by an
/// 8-byte entry {DESC_CLASS, pack 0, slot} in a page of ours that is never freed. Nothing is published here.
/// Returns (entry, slot address), or why not.
unsafe fn make_entry(image: usize, tex: usize) -> Result<(usize, usize), String> {
    let d = image + G_DESC + DESC_CLASS as usize * 0x38;
    if (rw(d + 8), rw(d + 10)) != (W as u16, H as u16) {
        return Err(format!("texture description {DESC_CLASS:#x} is {} x {}, not {W} x {H}", rw(d + 8), rw(d + 10)));
    }
    let slots = rq(image + G_SLOTS);
    if slots == 0 { return Err("no mip slot table".into()); }
    let page = VirtualAlloc(std::ptr::null(), 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as usize;
    if page == 0 { return Err("no memory for the entry".into()); }
    core::ptr::write_unaligned(page as *mut u64, DESC_CLASS);
    let (n, used) = (rd(image + G_SLOT_N), rd(image + G_SLOT_USED));
    if n.saturating_sub(used) < SLOT_MARGIN { return Err(format!("only {} of {n} mip slots free", n.saturating_sub(used))); }
    let alloc: unsafe extern "system" fn(usize) = std::mem::transmute(image + FN_SLOT_ALLOC);
    alloc(page);
    let idx = rw(page + 6) as usize;
    if idx == 0 { return Err("the allocator gave slot 0".into()); }
    let s = slots + 16 * idx;
    wq(s, tex);
    core::ptr::write_unaligned((s + 8) as *mut u32, 1); // refs 1 (ours, never released); next free 0 = in use
    for o in [0xc, 0xd, 0xe] { core::ptr::write((s + o) as *mut u8, 1); } // resident, as the game's loaded icons
    core::ptr::write((s + 0xf) as *mut u8, 0);
    Ok((page, s))
}

/// Our slot as make_entry() left it: our texture, refs still ours, not on the free list. 0 (removed) is not.
unsafe fn slot_intact(s: usize, tex: usize) -> bool {
    s != 0 && rq(s) == tex && core::ptr::read_unaligned((s + 8) as *const u32) == 1
}

/// lib.rs calls this a few times a second: once the game's icons are loaded, our texture and slot, then publish (the
/// hooks start answering, the wheel redoes its rows); after that the covers, and checks that our slot stays ours.
pub unsafe fn keep(image: usize) {
    let _g = match KEEP.try_lock() { Ok(g) => g, Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(), Err(_) => return };
    if ICON_BUF.load(Ordering::SeqCst) == 0 { return; }
    tls_ready(image);
    let r = radio_object(image);
    if ENTRY.load(Ordering::SeqCst) == 0 {
        if !game_icons_loaded(image) { return; }
        let buf = ICON_BUF.load(Ordering::SeqCst);
        let t = create_over(image, buf, OWN_KEY);
        if t == 0 { log("icon: texture creation failed; no icon"); ICON_BUF.store(0, Ordering::SeqCst); return; }
        let record = view_record(t);
        if record == 0 { log("icon: texture view not ready; no icon"); ICON_BUF.store(0, Ordering::SeqCst); return; }
        let (entry, s) = match make_entry(image, t) {
            Ok(x) => x,
            Err(e) => { log(&format!("icon: {e}; no icon")); ICON_BUF.store(0, Ordering::SeqCst); return; }
        };
        ICON_RECORD.store(record, Ordering::SeqCst);
        VIEW_RECORD.store(record, Ordering::SeqCst);
        ICON_TEX.store(t, Ordering::SeqCst);
        LOGO_TEX.store(t, Ordering::SeqCst);
        if let Ok(mut l) = LOGOS.lock() {
            // after a remove and a new install: this app's logo is the new texture (the old one stays made, unused)
            let key = crate::player::PLAYERS[ICON_FOR.load(Ordering::SeqCst)].key;
            l.retain(|x| x.0 != key);
            if !CUSTOM.load(Ordering::SeqCst) { l.push((key, buf, t)); }
        }
        TEX.store(t, Ordering::SeqCst);
        SLOT.store(s, Ordering::SeqCst);
        // the slot is complete before the hooks hand out the entry
        ENTRY.store(entry, Ordering::Release);
        if r != 0 { set_changed(r); }
        if let Ok(mut a) = ART.lock() {
            // A cover already queued during startup goes up at the next keep(), not in the tick of the first publish.
            a.at = Some(Instant::now());
            // after a remove and a new install: the cover that was on the wheel, from its texture (ours, still made)
            if let Some(h) = a.shown {
                match a.covers.iter().find(|c| c.tex != 0 && c.hash == h) { Some(c) => TEX.store(c.tex, Ordering::SeqCst), None => a.shown = None }
            }
        }
        log(&format!("icon: texture {t:#x} over pixels {buf:#x} in our slot {:#x} (entry {entry:#x} = {:#018x}); the wheel shows it",
                     (s - rq(image + G_SLOTS)) / 16, rq(entry)));
        static DUMPED: std::sync::Once = std::sync::Once::new();
        DUMPED.call_once(|| probe::dump(image, t, 0x70, "icon: texture"));
        return;
    }
    let t = ICON_TEX.load(Ordering::SeqCst);
    let s = SLOT.load(Ordering::SeqCst);
    if s == 0 { return; } // vi_icon_remove ran since the check above
    if !slot_intact(s, t) {
        // never seen: the game would have taken our slot back. Stop answering (a blank icon), make nothing again.
        ENTRY.store(0, Ordering::SeqCst);
        ICON_BUF.store(0, Ordering::SeqCst);
        log("icon: our mip slot changed under us; the icon stays blank");
        if r != 0 { set_changed(r); }
        return;
    }
    art(image);
    logo(image);
    let content = TEX.load(Ordering::SeqCst);
    let record = if content == t { ICON_RECORD.load(Ordering::SeqCst) } else { view_record(content) };
    let left = VIEW_RECORD.load(Ordering::SeqCst);
    if left != 0 {
        let now = steer_view(rq(t + 0x28), left, record);
        VIEW_RECORD.store(now, Ordering::SeqCst);
        if now == 0 { log("icon: our texture's view changed under us; not writing to it again"); }
        else if now != left { log(&format!("icon: live view -> descriptor {record:#x} (content {content:#x})")); }
    }
}

/// A valid legacy/custom RGBA file wins; missing or broken overrides use the embedded PNG.
fn load_pixels(path: &std::path::Path) -> Result<Vec<u8>, String> {
    match std::fs::read(path) {
        Ok(data) if data.len() == PIXELS => return Ok(data),
        Ok(data) => log(&format!("icon: {} has {} bytes, want {PIXELS}; using built-in icon", crate::log_path(path), data.len())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
        Err(e) => log(&format!("icon: {}: {e}; using built-in icon", crate::log_path(path))),
    }
    crate::art::decode_icon(crate::player::PLAYERS[ICON_FOR.load(Ordering::SeqCst)].icon)
        .map_err(|e| format!("built-in icon: {e}"))?
        .ok_or_else(|| "built-in icon: no usable picture".to_string())
}

/// Prepare the pixels and hook the wheel's lookups (our row already carries OWN_KEY: a blank icon until keep() publishes
/// our slot).
/// 1/2/8 = not there yet (lib.rs retries); anything else is final.
#[no_mangle]
pub unsafe extern "system" fn vi_icon_install(_: *const u64) -> u32 {
    if !crate::build_ok() { return 1; }
    let image = match crate::find_image() { Some((b, _)) => b, None => return 1 };
    let r = radio_object(image); if r == 0 { return 2; }
    if ICON_BUF.load(Ordering::SeqCst) != 0 || !PATCHES.lock().map(|p| p.is_empty()).unwrap_or(false) {
        log("icon: already installed"); return 0;
    }
    let path = crate::our_dir().join("icon_rgba.bin");
    // the app first, then its pixels: a switch after this read only asks for another logo (show_logo)
    ICON_FOR.store(crate::player::face_index(), Ordering::SeqCst); // a browser: its site's logo
    let data = match load_pixels(&path) { Ok(data) => data, Err(e) => { log(&format!("icon: {e}")); return 3; } };
    CUSTOM.store(std::fs::metadata(&path).is_ok_and(|m| m.len() == PIXELS as u64), Ordering::SeqCst);
    use sha2::{Digest, Sha256};
    log(&format!("icon: {} pixels SHA-256 {:x}", if path.is_file() { "override/fallback" } else { "built-in" }, Sha256::digest(&data)));
    // the title's thread-local block, as larp makes it before calling title code from its own threads
    tls_ready(image);
    // our row must be answered before anything is made, so a failed try leaves nothing behind (lib.rs retries 8)
    if !crate::setup::row_in() { log("icon: our UI row is not in"); return 8; }
    if lookup(image, OWN_KEY) != 0 { log(&format!("icon: the game knows our icon key {OWN_KEY:#x}; not installing")); return 10; }
    let buf = VirtualAlloc(std::ptr::null(), 0x40000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as usize;
    if buf == 0 { return 4; }
    std::ptr::copy_nonoverlapping(data.as_ptr(), buf as *mut u8, PIXELS);
    // the D3D description the title derives: word 11 is the layout; 0x100 = swizzle 0 = larp's linear rows
    let mut d3d = [0u32; SPARE / 4]; // the title writes 64 bytes (16 words); see SPARE
    let mut desc = [0u8; SPARE];
    desc[..DESC.len()].copy_from_slice(&DESC);
    let to_d3d: unsafe extern "system" fn(u64, u64, u64, u64) -> u64 = std::mem::transmute(image + FN_D3D_DESC);
    to_d3d(d3d.as_mut_ptr() as u64, desc.as_mut_ptr() as u64, BIND, 1);
    log(&format!("icon: d3d desc {:x?}", &d3d[..16]));
    if let Some(i) = d3d[16..].iter().position(|&w| w != 0) {
        log(&format!("icon: d3d desc has words written past its first 16 (word {}); kept inside the spare room", 16 + i));
    }
    spare_used("desc (d3d)", &desc, DESC.len());
    if d3d[11] != 0x100 { log("icon: layout word is not 0x100 (linear); not creating"); return 9; }
    // the hooks: they answer only once keep() has published our entry
    IMAGE.store(image, Ordering::SeqCst);
    let page = match hook::near_page(image) { Some(p) => p, None => { log("icon: no free page near the image"); return 5; } };
    let mut at = page;
    let hooked = hook::detour(&mut at, image + probe::FN_LOOKUP, &PRO_LOOKUP, lookup_hook as *const () as usize, true, &ORIG_LOOKUP, &PATCHES)
        .and_then(|_| hook::detour(&mut at, image + FN_LOADED, &PRO_LOADED, loaded_hook as *const () as usize, true, &ORIG_LOADED, &PATCHES));
    if let Err(e) = hooked {
        let n = hook::undo_detours(&PATCHES);
        log(&format!("icon: {e} ({n} hooks taken out again); no icon"));
        return 6;
    }
    ICON_BUF.store(buf, Ordering::SeqCst);
    log(&format!("icon: hooks in; our row's icon key {OWN_KEY:#x} gets our slot once it is made"));
    // the slot: now if the game's icons are already loaded (a reload mid-game), else as soon as they are
    keep(image);
    if ENTRY.load(Ordering::SeqCst) == 0 { log("icon: the game's station icons are not loaded yet; our slot follows once they are"); }
    0
}

/// Undo: the hooks stop answering, then come out (our row's key is unknown again: a blank icon; on an unload setup.rs
/// takes our row out first). Our page, slot and textures stay: the game may still hold the entry's address or our
/// texture.
/// Live calls only (the export, or DllMain on FreeLibrary, where inject.py unload has stopped our threads first): it
/// waits for a running keep() to finish, and takes PATCHES, either of which a thread killed at process exit could hold.
#[no_mangle]
pub unsafe extern "system" fn vi_icon_remove(_: *const u64) -> u32 {
    // never installed (icon decoding failed, or start-up stopped early, e.g. on another game build): touch nothing
    if PATCHES.lock().map(|p| p.is_empty()).unwrap_or(true) { return 0; }
    let _g = KEEP.lock().unwrap_or_else(|p| p.into_inner());
    // the game parts only where they can still be found; the hooks come out in any case (this DLL may be unloading)
    let r = crate::find_image().map(|(b, _)| radio_object(b)).unwrap_or(0);
    if r != 0 {
        let display = ICON_TEX.load(Ordering::SeqCst);
        if display != 0 { steer_view(rq(display + 0x28), VIEW_RECORD.load(Ordering::SeqCst), ICON_RECORD.load(Ordering::SeqCst)); }
    }
    ENTRY.store(0, Ordering::SeqCst);
    ICON_BUF.store(0, Ordering::SeqCst);
    SLOT.store(0, Ordering::SeqCst);
    VIEW_RECORD.store(0, Ordering::SeqCst);
    let n = hook::undo_detours(&PATCHES);
    if r != 0 { set_changed(r); } // the wheel redoes its rows: our key, unknown now
    log(&format!("icon: removed ({n} hooks out; our slot and page stay)"));
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_wheels_sites_count() {
        IMAGE.store(0x1_4000_0000, Ordering::SeqCst);
        assert!(called_from(0x1_4000_0000 + 0x15be97c, &LOOKUP_SITES));
        assert!(called_from(0x1_4000_0000 + 0x22cad08, &LOADED_SITES));
        assert!(!called_from(0x1_4000_0000 + 0x15be97d, &LOOKUP_SITES), "one byte off");
        assert!(!called_from(0x15be97c, &LOOKUP_SITES), "below the image: wraps, never matches");
        assert!(!called_from(0x1_4000_0000 + 0x13b88dc, &LOOKUP_SITES), "a loaded-check site is not a lookup site");
    }

    #[test]
    fn our_slot_is_checked_as_left() {
        let mut s = [0u8; 16];
        let a = s.as_mut_ptr() as usize;
        unsafe {
            wq(a, 0x1234);
            core::ptr::write_unaligned((a + 8) as *mut u32, 1);
            assert!(slot_intact(a, 0x1234));
            assert!(!slot_intact(a, 0x9999), "another texture");
            core::ptr::write_unaligned((a + 8) as *mut u32, 0);
            assert!(!slot_intact(a, 0x1234), "refs gone");
            core::ptr::write_unaligned((a + 8) as *mut u32, 0x0005_0001);
            assert!(!slot_intact(a, 0x1234), "on the free list");
            assert!(!slot_intact(0, 0x1234), "removed: never read");
        }
    }

    #[test]
    fn a_view_changed_under_us_is_not_written_again() {
        let (ours, cover, theirs) = (0x111usize, 0x222usize, 0x333usize);
        let mut view = [0usize, 0, 0, ours];
        let v = view.as_mut_ptr() as usize;
        unsafe {
            assert_eq!(steer_view(v, ours, cover), cover, "what we left there: the cover goes up");
            assert_eq!(view[3], cover);
            assert_eq!(steer_view(v, cover, cover), cover, "nothing to change");
            assert_eq!(steer_view(v, cover, 0), cover, "no record: unchanged");
            view[3] = theirs;
            assert_eq!(steer_view(v, cover, ours), 0, "changed under us: stop");
            assert_eq!(view[3], theirs, "and leave it as it is");
            assert_eq!(steer_view(v, 0, ours), 0, "stopped stays stopped");
            assert_eq!(view[3], theirs);
            assert_eq!(steer_view(0, ours, cover), 0, "no view");
        }
    }

    #[test]
    fn cached_view_changes_content_without_replacing_its_identity() {
        // A draw already submitted with the old descriptor must still have its old content.
        let old_record = [11usize; 4];
        let new_record = [22usize; 4];
        let old = old_record.as_ptr() as usize;
        let new = new_record.as_ptr() as usize;
        let mut view = [0usize, 123, 456, old];
        let cached_view = view.as_mut_ptr() as usize;
        let queued_draw_record = view[3];
        unsafe {
            assert!(retarget_view(cached_view, new));
            assert_eq!(view, [0, 123, 456, new]);
            assert_eq!(*(queued_draw_record as *const usize), 11);
            assert_eq!(*(view[3] as *const usize), 22);
            assert!(!retarget_view(cached_view, new));
            assert!(!retarget_view(cached_view, 0));
            assert!(retarget_view(cached_view, old)); // no cover -> original Spotify descriptor
            assert_eq!(view[3], old);
        }
        assert_eq!(old_record, [11; 4]);
        assert_eq!(new_record, [22; 4]);
    }

    #[test]
    fn embedded_icon_and_optional_overrides() {
        let dir = std::env::temp_dir().join(format!("vi-radio-icon-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir(&dir).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
        let _cleanup = Cleanup(dir.clone());
        let path = dir.join("icon_rgba.bin");
        let built_in = load_pixels(&path).expect("missing override uses embedded PNG on a fresh thread");
        assert_eq!(built_in.len(), PIXELS);
        // SHA-256 of assets/icon.png's original RGBA pixels, identical to the legacy make_icon.py output.
        use sha2::{Digest, Sha256};
        assert_eq!(format!("{:x}", Sha256::digest(&built_in)),
            "b019615b7fd3b1c23531c7cfd9be1d501642f887399d83e9c39d7dc759f34e97",
            "embedded decoder must preserve the working legacy icon byte for byte");
        assert!(built_in.iter().skip(3).step_by(4).any(|&a| a < 255), "icon transparency is preserved");
        let custom = vec![37; PIXELS];
        std::fs::write(&path, &custom).unwrap();
        assert_eq!(load_pixels(&path).unwrap(), custom, "valid custom icon wins unchanged");
        std::fs::write(&path, [1, 2, 3]).unwrap();
        assert_eq!(load_pixels(&path).unwrap(), built_in, "invalid size falls back");
        assert_eq!(load_pixels(&dir).unwrap(), built_in, "unreadable override falls back");
    }
}
