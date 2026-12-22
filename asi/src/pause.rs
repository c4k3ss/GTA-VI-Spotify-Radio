// SPDX-License-Identifier: MIT
//! Fault-contained reads for the build-specific UI pause snapshot.

#[path = "pause_snapshot.rs"]
mod snapshot;

fn copy_game_bytes(address: usize, destination: &mut [u8]) -> bool {
    use windows_sys::Win32::System::{Diagnostics::Debug::ReadProcessMemory, Threading::GetCurrentProcess};

    if address <= 0x10000 || address.checked_add(destination.len()).is_none() { return false; }
    let mut copied = 0;
    // VirtualQuery followed by a pointer copy races with game heap replacement.
    // Let the OS handle inaccessible pages, and never accept a partial snapshot.
    unsafe {
        ReadProcessMemory(GetCurrentProcess(), address as *const _, destination.as_mut_ptr() as *mut _,
                          destination.len(), &mut copied) != 0 && copied == destination.len()
    }
}

/// Called before enabling this build-specific detector; report the failing check.
pub fn supported() -> bool {
    if !crate::build_ok() {
        crate::log("pause: build gate is not enabled");
        return false;
    }
    let Some((base, size)) = crate::find_image() else {
        crate::log("pause: game image not found");
        return false;
    };
    match snapshot::image_matches(base, size, unsafe { crate::pe_timestamp(base) }, &copy_game_bytes) {
        Ok(()) => true,
        Err(error) => {
            crate::log(&format!("pause: {error}"));
            false
        }
    }
}

/// None means the game didn't provide a coherent readable snapshot.
pub fn sample() -> Option<bool> {
    let base = crate::image_base();
    if base == 0 { return None; }
    snapshot::observe(base, &copy_game_bytes)
}
