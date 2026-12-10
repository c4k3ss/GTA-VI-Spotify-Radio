//! Step 3: a custom wheel icon. The wheel resolves a row's 64-bit icon key through the asset registry to a texture
//! slot index (`g_tex_mip_slots`, 16-byte entries {texture, refs, flags}) and draws that texture's view (+0x28).
//! We create our own texture with the title's creation thunk (larp's `tex_create_thunk(owner, desc, 1, 2, placement,
//! bind, 0, clear, 0, 0)`), placed over a buffer of ours holding 256x256 RGBA8 pixels in row-major layout (bind bit 5
//! -> D3D layout word 1 = linear, which larp uploads without detiling), then swap The Vault's slot (an off-wheel
//! station's icon) to it and give our row The Vault's icon key. Function addresses are larp's table for this build.
use crate::game::*;
use crate::{log, probe};
use std::sync::atomic::{AtomicUsize, Ordering};
use windows_sys::Win32::System::Memory::{VirtualAlloc, MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE};

pub const FN_TLS_INIT: usize = 0x55db994;   // sub_1455DB994(): the calling thread's static TLS block
pub const G_TLS_INDEX: usize = 0x6e08b2c;   // u32: the title's static TLS slot
pub const FN_D3D_DESC: usize = 0xc4b010;    // tex_desc_to_d3d_desc_thunk(out[56], desc, bind, 1)
pub const FN_CREATE: usize = 0x5204e60;     // tex_create_thunk(owner, desc, cpu, mapping, placement, bind, gpu, clear, packed, existing) -> texture
pub const G_SLOTS: usize = 0x9c3e108;       // g_tex_mip_slots: pointer to the 16-byte slots
pub const VAULT_ICON_KEY: u64 = 0x718dc4e912037335;
pub const W: usize = 256; pub const H: usize = 256; pub const PIXELS: usize = W * H * 4;

pub static TEX: AtomicUsize = AtomicUsize::new(0);
pub static SLOT_ENTRY: AtomicUsize = AtomicUsize::new(0);
pub static OLD_TEX: AtomicUsize = AtomicUsize::new(0);
pub static OLD_ROW_ICON: AtomicUsize = AtomicUsize::new(0);

#[inline] unsafe fn wq(a: usize, v: usize) { core::ptr::write_unaligned(a as *mut usize, v) }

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

unsafe fn our_row(r: usize) -> Option<usize> {
    let tab = rq(r + crate::setup::O_TAB); let n = (rd(r + crate::setup::O_TAB_CNT) & 0xffff) as usize;
    (0..n).map(|i| tab + i * 0x18).find(|&e| rd(e) == crate::setup::RC_HASH)
}

/// Slot index for an icon key: the registry's packed value, high 16 bits.
unsafe fn slot_index(image: usize, key: u64) -> Option<usize> {
    let lookup: unsafe extern "system" fn(u64) -> usize = std::mem::transmute(image + probe::FN_LOOKUP);
    let slot = lookup(key); if slot == 0 { return None; }
    let v = rq(slot); Some(v >> 48)
}

/// The Vault icon's slot entry, once the game has given that icon a slot holding a texture. The game streams the icon
/// in when a wheel row with its key is first shown (our row, after install): until then the key's slot index is 0.
unsafe fn vault_entry(image: usize) -> Option<usize> {
    let idx = slot_index(image, VAULT_ICON_KEY)?;
    let slots = rq(image + G_SLOTS);
    if idx == 0 || slots == 0 { return None; }
    let e = slots + 16 * idx;
    if rq(e) == 0 { None } else { Some(e) }
}

/// Keep our texture in The Vault's slot (lib.rs calls this a few times a second): swap it in once the game has
/// streamed the icon in, again if the game reloads it or gives it another slot; forget the slot if it is released.
pub unsafe fn keep(image: usize) {
    let t = TEX.load(Ordering::SeqCst); if t == 0 { return; }
    tls_ready(image);
    let e = SLOT_ENTRY.load(Ordering::SeqCst);
    match vault_entry(image) {
        Some(ne) => {
            let cur = rq(ne);
            if ne != e || cur != t {
                if cur != t { OLD_TEX.store(cur, Ordering::SeqCst); } // the game's own texture (put back on unload)
                SLOT_ENTRY.store(ne, Ordering::SeqCst);
                wq(ne, t);
                let why = if e == 0 { "" } else if ne != e { " (slot moved)" } else { " (game reloaded it)" };
                log(&format!("icon: slot entry {ne:#x}: texture {cur:#x} -> ours {t:#x}{why}"));
            }
        }
        None => if e != 0 { SLOT_ENTRY.store(0, Ordering::SeqCst); log("icon: The Vault's slot was released; waiting for it again"); }
    }
}

/// Make our texture and point our wheel row at The Vault's icon key; the slot swap itself is keep()'s job.
#[no_mangle]
pub unsafe extern "system" fn vi_icon_install(_: *const u64) -> u32 {
    if !crate::build_ok() { return 1; }
    let image = match crate::find_image() { Some((b, _)) => b, None => return 1 };
    let r = radio_object(image); if r == 0 { return 2; }
    if TEX.load(Ordering::SeqCst) != 0 { log("icon: already installed"); return 0; }
    // pixels: asi/out/icon_rgba.bin next to the DLL
    let path = crate::our_dir().join("icon_rgba.bin");
    let data = match std::fs::read(&path) { Ok(d) if d.len() == PIXELS => d, Ok(d) => { log(&format!("icon: {} has {} bytes, want {PIXELS}", path.display(), d.len())); return 3; } Err(e) => { log(&format!("icon: {e}")); return 3; } };
    // the title's thread-local block, as larp makes it before calling title code from its own threads
    tls_ready(image);
    // our row must exist before anything is made, so a failed try leaves nothing behind (lib.rs retries 8)
    let row = match our_row(r) { Some(x) => x, None => { log("icon: our UI row not found"); return 8; } };
    let buf = VirtualAlloc(std::ptr::null(), 0x40000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as usize;
    if buf == 0 { return 4; }
    std::ptr::copy_nonoverlapping(data.as_ptr(), buf as *mut u8, PIXELS);
    // rage_tex_desc: The Vault icon's class description with the format changed to R8G8B8A8_UNORM (0x1c) and the
    // swizzle byte (+8) zeroed: tex_desc_to_d3d_desc then writes layout word 0x100 (swizzle 0), larp's linear layout
    // (rows aligned to 256 bytes: our 1024-byte rows as they are). A nonzero swizzle gives 0x100|swizzle, tiled.
    let desc: [u8; 16] = [0x00, 0x01, 0x00, 0x01, 0x01, 0x00, 0x01, 0x1c, 0x00, 0x00, 0x01, 0x00, 0x40, 0x00, 0x00, 0x00];
    let mut placement = [0u8; 48];
    placement[0x10..0x18].copy_from_slice(&(buf as u64).to_le_bytes());
    placement[0x18..0x20].copy_from_slice(&(PIXELS as u64).to_le_bytes());
    let clear = [0u8; 16];
    let create: unsafe extern "system" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64 = std::mem::transmute(image + FN_CREATE);
    let bind: u64 = 8;   // shader resource, as the mip sites pass it
    // the D3D description the title derives: word 11 is the layout; 0x100 = swizzle 0 = larp's linear rows
    let mut d3d = [0u32; 14];
    let to_d3d: unsafe extern "system" fn(u64, u64, u64, u64) -> u64 = std::mem::transmute(image + FN_D3D_DESC);
    to_d3d(d3d.as_mut_ptr() as u64, desc.as_ptr() as u64, bind, 1);
    log(&format!("icon: d3d desc {:x?}", d3d));
    if d3d[11] != 0x100 { log("icon: layout word is not 0x100 (linear); not creating"); return 9; }
    let t = create(VAULT_ICON_KEY, desc.as_ptr() as u64, 1, 2, placement.as_ptr() as u64, bind, 0, clear.as_ptr() as u64, 0, 0) as usize;
    log(&format!("icon: tex_create_thunk -> {t:#x} (pixels at {buf:#x})"));
    if t == 0 { return 5; }
    probe::dump(image, t, 0x70, "icon: texture");
    let view = rq(t + 0x28);
    if view != 0 { probe::dump(image, view, 0x20, "icon: view object"); }
    TEX.store(t, Ordering::SeqCst);
    // our wheel row: The Vault's icon key (showing the row is what makes the game stream that icon in)
    if rq(row + 8) != VAULT_ICON_KEY as usize { OLD_ROW_ICON.store(rq(row + 8), Ordering::SeqCst); }
    wq(row + 8, VAULT_ICON_KEY as usize); set_changed(r);
    log(&format!("icon: row {row:#x} icon key -> {VAULT_ICON_KEY:#x}"));
    // the slot: now if The Vault's icon is already loaded (a reload mid-game), else as soon as it is
    keep(image);
    if SLOT_ENTRY.load(Ordering::SeqCst) == 0 { log("icon: The Vault's icon not loaded yet; swapping in ours once the wheel shows it"); }
    0
}

/// Undo the swap (the texture itself stays; nothing frees it).
#[no_mangle]
pub unsafe extern "system" fn vi_icon_remove(_: *const u64) -> u32 {
    // never installed (no icon file, or start-up stopped early, e.g. on another game build): touch nothing
    if TEX.load(Ordering::SeqCst) == 0 && SLOT_ENTRY.load(Ordering::SeqCst) == 0 && OLD_ROW_ICON.load(Ordering::SeqCst) == 0 { return 0; }
    let image = match crate::find_image() { Some((b, _)) => b, None => return 1 };
    let r = radio_object(image); if r == 0 { return 2; }
    let e = SLOT_ENTRY.swap(0, Ordering::SeqCst);
    if e != 0 { wq(e, OLD_TEX.load(Ordering::SeqCst)); }
    if let Some(row) = our_row(r) { let old = OLD_ROW_ICON.load(Ordering::SeqCst); if old != 0 { wq(row + 8, old); set_changed(r); } }
    log("icon: removed (slot + row restored)");
    0
}
