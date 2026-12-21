//! Observe only game-owned pads in an already loaded SDL3.dll. No SDL initialization, opening/closing
//! pads, updates, event pumping, hints or shutdown: the runtime remains the sole input owner.
//! ABI checked against installed SDL3/{SDL_gamepad,SDL_joystick,SDL_stdinc,SDL_begin_code}.h:
//! SDL_JoystickID = Uint32, button enum = int, bool = C bool, SDLCALL = __cdecl.
use std::ffi::c_void;
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleExW, GetProcAddress};

type GetPads = unsafe extern "C" fn(*mut i32) -> *mut u32;
type FromId = unsafe extern "C" fn(u32) -> *mut c_void;
type Button = unsafe extern "C" fn(*mut c_void, i32) -> bool;
type Free = unsafe extern "C" fn(*mut c_void);
type Lock = unsafe extern "C" fn();
const MAX_PADS: usize = 32;

struct JoystickLock(Lock);
impl Drop for JoystickLock {
    fn drop(&mut self) { unsafe { (self.0)(); } }
}

pub struct Sdl {
    module: HMODULE,
    pads: GetPads,
    from_id: FromId,
    button: Button,
    free: Free,
    lock: Lock,
    unlock: Lock,
    ids: Vec<u32>,
    last_error: Option<&'static str>,
    inventory: Option<Vec<(u32, bool)>>,
}

impl Sdl {
    /// Increment the reference count only if SDL3 is already loaded; never LoadLibrary it ourselves.
    pub fn loaded() -> Result<Option<Self>, &'static str> {
        let name: Vec<u16> = "SDL3.dll".encode_utf16().chain(Some(0)).collect();
        unsafe {
            let mut module = std::ptr::null_mut();
            if GetModuleHandleExW(0, name.as_ptr(), &mut module) == 0 { return Ok(None); }
            macro_rules! symbol {
                ($name:literal, $ty:ty) => {
                    match GetProcAddress(module, concat!($name, "\0").as_ptr()) {
                        Some(f) => std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(f),
                        None => { FreeLibrary(module); return Err(concat!("SDL3 missing ", $name)); }
                    }
                };
            }
            Ok(Some(Self {
                module,
                pads: symbol!("SDL_GetGamepads", GetPads),
                from_id: symbol!("SDL_GetGamepadFromID", FromId),
                button: symbol!("SDL_GetGamepadButton", Button),
                free: symbol!("SDL_free", Free),
                lock: symbol!("SDL_LockJoysticks", Lock),
                unlock: symbol!("SDL_UnlockJoysticks", Lock),
                ids: Vec::new(), last_error: None, inventory: None,
            }))
        }
    }

    /// Handles are borrowed only under SDL's joystick lock; the game may close one at any time otherwise.
    /// Return None for a connected pad the game hasn't opened (or has just closed), resetting its baseline.
    pub fn poll(&mut self, scan: bool) -> Vec<(u32, Option<u16>)> {
        let mut out = Vec::new();
        let mut error = None;
        unsafe {
            (self.lock)();
            let _guard = JoystickLock(self.unlock);
            if scan {
                let mut count = 0;
                let ids = (self.pads)(&mut count);
                if ids.is_null() || !(0..=MAX_PADS as i32).contains(&count) {
                    self.ids.clear();
                    error = Some("SDL3 gamepad enumeration failed or exceeded 32 pads");
                } else {
                    self.ids = std::slice::from_raw_parts(ids, count as usize).iter().copied()
                        .filter(|&id| id != 0).collect();
                    self.ids.sort_unstable();
                    self.ids.dedup();
                }
                if !ids.is_null() { (self.free)(ids.cast()); }
            }
            for &id in &self.ids {
                let pad = (self.from_id)(id);
                let buttons = if pad.is_null() { None } else {
                    let mut bits = 0;
                    // Physical positions: east = Xbox B / PS Circle, west = Xbox X / PS Square.
                    for (button, bit) in [(1, crate::pad::B), (2, crate::pad::X), (13, crate::pad::DPAD_LEFT)] {
                        if (self.button)(pad, button) { bits |= bit; }
                    }
                    Some(bits)
                };
                out.push((id, buttons));
            }
        }
        if scan && error != self.last_error {
            if let Some(e) = error { crate::log(&format!("pad: {e}")); }
            self.last_error = error;
        }
        let inventory: Vec<_> = out.iter().map(|(id, bits)| (*id, bits.is_some())).collect();
        if self.inventory.as_ref() != Some(&inventory) {
            crate::log(&format!("pad: SDL3 inventory (id, opened by game) = {inventory:?}"));
            self.inventory = Some(inventory);
        }
        out
    }
}

impl Drop for Sdl {
    fn drop(&mut self) {
        unsafe { FreeLibrary(self.module); }
    }
}
