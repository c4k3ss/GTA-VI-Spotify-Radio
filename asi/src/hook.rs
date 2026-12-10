//! Code patching helpers: a trampoline page within +-2 GB of the game image (rel32 reach) and a guarded 5-byte call
//! rewrite with the original bytes verified first.
use windows_sys::Win32::System::Memory::{VirtualAlloc, VirtualProtect, VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, MEM_FREE,
    MEM_RESERVE, PAGE_EXECUTE_READWRITE};
use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// One RWX page allocated in the first free region after the image (same trick as tools/silence.py).
pub fn near_page(image: usize) -> Option<usize> {
    unsafe {
        let mut a = image;
        let mut mbi: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
        while a < image + 0x7000_0000 {
            if VirtualQuery(a as *const _, &mut mbi, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) == 0 { return None; }
            let b = mbi.BaseAddress as usize;
            if mbi.State == MEM_FREE && mbi.RegionSize >= 0x20000 {
                let want = (b + 0xffff) & !0xffff;
                let p = VirtualAlloc(want as *const _, 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
                if !p.is_null() { return Some(p as usize); }
            }
            a = b + mbi.RegionSize;
        }
        None
    }
}

pub fn rel32_call(site: usize, target: usize) -> [u8; 5] {
    let rel = (target as i64 - (site as i64 + 5)) as i32;
    let mut b = [0xe8u8; 5]; b[1..].copy_from_slice(&rel.to_le_bytes()); b
}

/// Replace 5 bytes at `site` if they equal `expect`. Returns Ok(()) or Err(current bytes).
pub fn patch5(site: usize, expect: [u8; 5], new: [u8; 5]) -> Result<(), [u8; 5]> {
    unsafe {
        let cur = *(site as *const [u8; 5]);
        if cur == new { return Ok(()); }
        if cur != expect { return Err(cur); }
        let mut old = 0u32;
        if VirtualProtect(site as *const _, 5, PAGE_EXECUTE_READWRITE, &mut old) == 0 { return Err(cur); }
        std::ptr::copy_nonoverlapping(new.as_ptr(), site as *mut u8, 5);
        let mut tmp = 0u32;
        VirtualProtect(site as *const _, 5, old, &mut tmp);
        FlushInstructionCache(GetCurrentProcess(), site as *const _, 5);
        Ok(())
    }
}

/// Replace `new.len()` bytes at `site` if they equal `expect` (same length). Ok(()) or Err(current bytes).
pub fn patch_n(site: usize, expect: &[u8], new: &[u8]) -> Result<(), Vec<u8>> {
    unsafe {
        let n = new.len();
        let cur = std::slice::from_raw_parts(site as *const u8, n).to_vec();
        if cur == new { return Ok(()); }
        if cur != expect { return Err(cur); }
        let mut old = 0u32;
        if VirtualProtect(site as *const _, n, PAGE_EXECUTE_READWRITE, &mut old) == 0 { return Err(cur); }
        std::ptr::copy_nonoverlapping(new.as_ptr(), site as *mut u8, n);
        let mut tmp = 0u32;
        VirtualProtect(site as *const _, n, old, &mut tmp);
        FlushInstructionCache(GetCurrentProcess(), site as *const _, n);
        Ok(())
    }
}

/// `jmp rel32` + nops to `len` bytes.
pub fn jmp_rel32(site: usize, target: usize, len: usize) -> Vec<u8> {
    let rel = (target as i64 - (site as i64 + 5)) as i32;
    let mut b = vec![0xe9u8]; b.extend_from_slice(&rel.to_le_bytes()); while b.len() < len { b.push(0x90); } b
}

/// An entry stub for a function whose first `displaced` bytes are whole instructions that touch no register our
/// probe needs: saves the volatile registers, calls `probe(rcx = arg2 (rdx), rdx = return address, r8 = rcx, r9 = entry rsp)`,
/// restores them, executes the displaced bytes, and jumps to `orig + displaced.len()`. Returns the stub's length.
#[cfg(feature = "dev")]
pub fn write_entry_stub(at: usize, probe: usize, displaced: &[u8], orig: usize) -> usize {
    let mut c: Vec<u8> = vec![];
    c.extend_from_slice(&[0x50, 0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x41, 0x52, 0x41, 0x53]); // push rax rcx rdx r8 r9 r10 r11
    c.extend_from_slice(&[0x4c, 0x8d, 0x4c, 0x24, 0x38]);       // lea r9, [rsp+0x38] (the hooked function's entry rsp)
    c.extend_from_slice(&[0x49, 0x89, 0xc8]);                   // mov r8, rcx
    c.extend_from_slice(&[0x48, 0x89, 0xd1]);                   // mov rcx, rdx
    c.extend_from_slice(&[0x48, 0x8b, 0x54, 0x24, 0x38]);       // mov rdx, [rsp+0x38] (return address above the 7 pushes)
    c.extend_from_slice(&[0x48, 0x83, 0xec, 0x20]);             // sub rsp, 0x20
    c.extend_from_slice(&[0x48, 0xb8]); c.extend_from_slice(&(probe as u64).to_le_bytes()); // mov rax, probe
    c.extend_from_slice(&[0xff, 0xd0]);                         // call rax
    c.extend_from_slice(&[0x48, 0x83, 0xc4, 0x20]);             // add rsp, 0x20
    c.extend_from_slice(&[0x41, 0x5b, 0x41, 0x5a, 0x41, 0x59, 0x41, 0x58, 0x5a, 0x59, 0x58]); // pop r11 r10 r9 r8 rdx rcx rax
    c.extend_from_slice(displaced);
    c.extend_from_slice(&[0xff, 0x25, 0x00, 0x00, 0x00, 0x00]); // jmp [rip+0]
    c.extend_from_slice(&((orig + displaced.len()) as u64).to_le_bytes());
    unsafe { std::ptr::copy_nonoverlapping(c.as_ptr(), at as *mut u8, c.len()); }
    c.len()
}

/// Detour `site` (whose first `prologue.len()` bytes are whole, position-independent instructions) into `hook_fn`,
/// using code space at `*at` on a page within rel32 reach: writes a trampoline (displaced prologue + jmp back, returned)
/// and an entry thunk (`mov r8, [rsp]` when `pass_ret`, so the hook sees its caller's return address as a 3rd argument;
/// then `mov rax, hook_fn; jmp rax`), and patches the site with a jmp to the thunk. No stack frame of ours is ever
/// live while game code runs, so stack walks and exceptions see only real frames. Records the patch in `patches`.
pub unsafe fn detour(at: &mut usize, site: usize, prologue: &[u8], hook_fn: usize, pass_ret: bool,
                     orig: &std::sync::atomic::AtomicUsize,
                     patches: &std::sync::Mutex<Vec<(usize, Vec<u8>)>>) -> Result<usize, String> {
    let tramp = *at;
    let mut c = prologue.to_vec();
    c.extend_from_slice(&[0xff, 0x25, 0, 0, 0, 0]); c.extend_from_slice(&((site + prologue.len()) as u64).to_le_bytes());
    std::ptr::copy_nonoverlapping(c.as_ptr(), tramp as *mut u8, c.len());
    let thunk = tramp + ((c.len() + 15) & !15);
    let mut t: Vec<u8> = vec![];
    if pass_ret { t.extend_from_slice(&[0x4c, 0x8b, 0x04, 0x24]); } // mov r8, [rsp]
    t.extend_from_slice(&[0x48, 0xb8]); t.extend_from_slice(&(hook_fn as u64).to_le_bytes()); t.extend_from_slice(&[0xff, 0xe0]);
    std::ptr::copy_nonoverlapping(t.as_ptr(), thunk as *mut u8, t.len());
    *at = thunk + ((t.len() + 15) & !15);
    // the hook calls the original through `orig`: it must be set before the jump goes in (a game thread can enter the
    // hook the moment the prologue is patched)
    orig.store(tramp, std::sync::atomic::Ordering::SeqCst);
    patch_n(site, prologue, &jmp_rel32(site, thunk, prologue.len()))
        .map_err(|cur| format!("site {site:#x} has unexpected bytes {cur:02x?}"))?;
    patches.lock().unwrap().push((site, prologue.to_vec()));
    Ok(tramp)
}

/// Undo detours recorded by `detour` (last first), then give in-flight calls time to leave our code.
pub unsafe fn undo_detours(patches: &std::sync::Mutex<Vec<(usize, Vec<u8>)>>) -> usize {
    let mut p = patches.lock().unwrap(); let mut n = 0;
    while let Some((site, orig)) = p.pop() {
        let cur = std::slice::from_raw_parts(site as *const u8, orig.len()).to_vec();
        if patch_n(site, &cur, &orig).is_ok() { n += 1; } else { crate::log(&format!("detour restore at {site:#x} FAILED")); }
    }
    drop(p);
    std::thread::sleep(std::time::Duration::from_millis(100));
    n
}
