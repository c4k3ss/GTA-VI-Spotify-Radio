//! Research: who resolves which text keys. Inline hook at the text engine's resolve function (image+0x37580d0:
//! `(ctx, key, flag, out)`); every new (caller, key) pair is logged once. Exports vi_textlog_on / vi_textlog_off.
use crate::{hook, log};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

pub const FN_TEXT_RESOLVE: usize = 0x37580d0;
const DISPLACED: [u8; 6] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55]; // push r15; push r14; push r13
static SITE: AtomicUsize = AtomicUsize::new(0);
static SEEN: Mutex<Vec<(usize, u32)>> = Mutex::new(Vec::new());
static STACK_TOP: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn probe(key: u64, ret: u64, _ctx: u64, entry_rsp: u64) {
    STACK_TOP.store(entry_rsp as usize, Ordering::Relaxed);
    let image = crate::image_base();
    let r = ret as usize; let k = key as u32;
    let mut seen = match SEEN.try_lock() { Ok(s) => s, Err(_) => return };
    if seen.len() >= 4096 || seen.iter().any(|&(a, b)| a == r && b == k) { return; }
    seen.push((r, k));
    let n = seen.len(); drop(seen);
    let who = if r >= image && r < image + 0x10000000 { format!("image+{:#x}", r - image) } else { format!("{r:#x}") };
    // deeper frames: image addresses on the caller's stack (above our stub's pushes + the return address)
    let mut chain = String::new(); let mut found = 0;
    let sp = (&ret as *const u64 as usize) & !0xf; // somewhere in our own frame; walk up from the stub's frame instead
    let _ = sp;
    let base = STACK_TOP.load(Ordering::Relaxed);
    for i in 1..0x80 { let a = base + 8 * i; if !crate::probe::readable(a, 8) { break; }
        let v = core::ptr::read_unaligned(a as *const usize);
        if v >= image + 0x1000 && v < image + 0x6000000 { chain.push_str(&format!(" image+{:#x}", v - image)); found += 1; if found >= 10 { break; } } }
    log(&format!("textlog #{n}: key {k:#010x} from {who};{chain}"));
}

#[no_mangle]
pub unsafe extern "system" fn vi_textlog_on(_: *const u64) -> u32 {
    let image = crate::image_base(); if image == 0 { return 1; }
    if SITE.load(Ordering::SeqCst) != 0 { log("textlog: already on"); return 0; }
    SEEN.lock().unwrap().clear();
    let site = image + FN_TEXT_RESOLVE;
    let page = match hook::near_page(image) { Some(p) => p, None => { log("textlog: no near page"); return 2; } };
    hook::write_entry_stub(page, probe as *const () as usize, &DISPLACED, site);
    match hook::patch_n(site, &DISPLACED, &hook::jmp_rel32(site, page, 6)) {
        Ok(()) => { SITE.store(site, Ordering::SeqCst); log(&format!("textlog: hook at {site:#x} -> stub {page:#x}")); 0 }
        Err(cur) => { log(&format!("textlog: unexpected bytes {cur:02x?}")); 3 }
    }
}
#[no_mangle]
pub unsafe extern "system" fn vi_textlog_off(_: *const u64) -> u32 {
    let site = SITE.swap(0, Ordering::SeqCst); if site == 0 { return 0; }
    let cur = std::slice::from_raw_parts(site as *const u8, 6).to_vec();
    match hook::patch_n(site, &cur, &DISPLACED) { Ok(()) => log("textlog: hook removed"), Err(c) => log(&format!("textlog: remove failed {c:02x?}")) }
    std::thread::sleep(std::time::Duration::from_millis(50)); 0
}
