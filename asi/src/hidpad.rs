//! A DualSense (or Edge) or DualShock 4 read straight from its HID device, for the controller skip (pad.rs). Vodka reads
//! these pads itself over HID and never lists them through XInput (a DualSense is not an XInput device), so XInput
//! sees no controller there and the skip never fired. The device is opened a second time here, read-only and shared
//! (vodka opens it read/write, shared, and every open handle has its own queue of input reports, so this takes no
//! report away from the game), and each input report is reduced to the three buttons the skip uses, D-pad left,
//! Circle and Square, in XInput's button layout, so pad.rs treats them like any pad's.
//! Report layout (Linux hid-playstation's dualsense_input_report; vodka's parser agrees): the first button byte holds
//! the D-pad hat in its low nibble (0 up, clockwise, 8 centred) and Square 0x10, Cross 0x20, Circle 0x40, Triangle
//! 0x80. It sits at byte 8 of the USB report 0x01 (64 bytes) and at byte 9 of the Bluetooth report 0x31 (78 bytes), at
//! byte 5 of the short Bluetooth 0x01 a pad sends until it is asked for full reports. The unit tests are built from that
//! documented layout; checking it against a real pad is what the ignored live_dualsense test is for (it opens the
//! pad and prints what the three buttons do), and the Bluetooth layouts have not been tried on a pad at all.
//! A DualShock 4 has the same button byte at other places (Linux hid-playstation's dualshock4_input_report_*): byte 5
//! of the USB report 0x01 (64 bytes) and of the short Bluetooth 0x01 (10 bytes), byte 7 of the full Bluetooth report
//! 0x11 (78 bytes), which it sends once something (the game's runtime, Steam) has asked for it; byte 1 of
//! that one has bit 0x80 set when the report carries pad data (SDL's PS4 driver checks it too), and one without is
//! skipped. Tried in-game on a real pad over Bluetooth and USB; `live_dualsense` works for it too. Sony's USB wireless
//! adaptor (0ba0) is left out: it is listed and sends reports with no pad paired, and would hide a pad in use.
use crate::log;
use crate::pad::{B, DPAD_LEFT, LT, RT, X, Y};
use std::mem::ManuallyDrop;
use windows_sys::Win32::Devices::HumanInterfaceDevice::{HidD_FreePreparsedData, HidD_GetPreparsedData, HidP_GetCaps, HIDP_CAPS};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, GENERIC_READ, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, ReadFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::UI::Input::{GetRawInputDeviceInfoW, GetRawInputDeviceList, RAWINPUTDEVICELIST, RIDI_DEVICENAME, RIM_TYPEHID};

const HIDP_STATUS_SUCCESS: i32 = 0x0011_0000;
/// HID usage page 1 (generic desktop), usage 5 (game pad): the pad's own top-level collection.
const PAGE_GENERIC_DESKTOP: u16 = 1;
const USAGE_GAMEPAD: u16 = 5;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Model { DualSense, DualShock4 }
impl Model {
    pub fn name(self) -> &'static str { match self { Model::DualSense => "DualSense", Model::DualShock4 => "DualShock 4" } }
}

/// The pad a device path names, and whether it is on Bluetooth: `vid_054c&pid_0ce6` on USB, `vid&0002054c_pid&0ce6` on
/// Bluetooth. 0ce6 is the DualSense, 0df2 the Edge; 05c4 and 09cc the two DualShock 4s.
fn classify(path: &str) -> Option<(Model, bool)> {
    let p = path.to_ascii_lowercase();
    let (bluetooth, rest) = if let Some(i) = p.find("vid_054c") { (false, &p[i + 8..]) }
        else if let Some(i) = p.find("vid&0002054c") { (true, &p[i + 12..]) }
        else { return None };
    let j = rest.find("pid_").or_else(|| rest.find("pid&"))?;
    let model = match rest.get(j + 4..j + 8)? {
        "0ce6" | "0df2" => Model::DualSense,
        "05c4" | "09cc" => Model::DualShock4,
        _ => return None,
    };
    Some((model, bluetooth))
}

/// D-pad left, Circle (Next), Square (Previous), Triangle (Play/Pause) and L2 (Shuffle) / R2 (Repeat) of one input report, in XInput's layout; None for a report of another kind, or one
/// without pad data (read as buttons, it would look like everything was let go, and a held press would count twice).
fn buttons(model: Model, bluetooth: bool, report: &[u8]) -> Option<u16> {
    let at = match (model, *report.first()?, bluetooth) {
        (Model::DualSense, 0x01, false) => 8,
        (Model::DualSense, 0x31, true) => 9,
        (Model::DualShock4, 0x01, false) => 5,
        (Model::DualShock4, 0x11, true) if report.get(1)? & 0x80 != 0 => 7, // the flag: pad data present
        (_, 0x01, true) => 5, // the short Bluetooth report is the same on both
        _ => return None,
    };
    let b0 = *report.get(at)?;
    let b1 = report.get(at + 1).copied().unwrap_or(0);
    let mut x = 0u16;
    if matches!(b0 & 0x0f, 5..=7) { x |= DPAD_LEFT; } // left, with either diagonal (as XInput sets it)
    if b0 & 0x40 != 0 { x |= B; }                     // Circle -> Next
    if b0 & 0x10 != 0 { x |= X; }                     // Square -> Previous
    if b0 & 0x80 != 0 { x |= Y; }                     // Triangle -> Play/Pause
    if b1 & 0x04 != 0 { x |= LT; }                    // L2 -> Toggle Shuffle
    if b1 & 0x08 != 0 { x |= RT; }                    // R2 -> Cycle Repeat
    Some(x)
}

pub struct Hid {
    handle: HANDLE,
    event: HANDLE,
    model: Model,
    bluetooth: bool,
    // the driver writes into these while a read is pending: they are only freed once it is known to be over
    ov: ManuallyDrop<Box<OVERLAPPED>>,
    buf: ManuallyDrop<Vec<u8>>,
    pending: bool,
    reports: u64,
    /// the first bytes of the latest report, for the live test (the buffer itself is the driver's while a read is pending)
    #[cfg(test)]
    last: [u8; 16],
}

impl Hid {
    /// `Ok(None)`: no DualSense or DualShock 4 is connected. `Err`: one is, and could not be opened.
    pub fn open() -> Result<Option<Hid>, String> {
        let mut found = Ok(None);
        for path in device_paths() {
            let Some((model, bluetooth)) = classify(&path) else { continue };
            match unsafe { Hid::open_path(&path, model, bluetooth) } {
                Ok(Some(h)) => return Ok(Some(h)),
                Ok(None) => {}
                Err(e) => found = Err(e),
            }
        }
        found
    }

    unsafe fn open_path(path: &str, model: Model, bluetooth: bool) -> Result<Option<Hid>, String> {
        let w: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        let handle = CreateFileW(w.as_ptr(), GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING,
                                 FILE_FLAG_OVERLAPPED, std::ptr::null_mut());
        if handle == INVALID_HANDLE_VALUE { return Err(format!("opening the {} at {path} failed (error {})", model.name(), GetLastError())); }
        // the pad's own collection, and the size of its input reports (a read must offer at least that much)
        let mut pre = 0isize;
        let mut caps: HIDP_CAPS = std::mem::zeroed();
        let ok = HidD_GetPreparsedData(handle, &mut pre) != 0;
        let got = ok && HidP_GetCaps(pre, &mut caps) == HIDP_STATUS_SUCCESS;
        if ok { HidD_FreePreparsedData(pre); }
        if !got || caps.UsagePage != PAGE_GENERIC_DESKTOP || caps.Usage != USAGE_GAMEPAD || caps.InputReportByteLength == 0 {
            CloseHandle(handle);
            return if got { Ok(None) } else { Err(format!("reading the capabilities of {path} failed")) };
        }
        let event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
        if event.is_null() { CloseHandle(handle); return Err("CreateEventW failed".into()); }
        let len = usize::from(caps.InputReportByteLength);
        log(&format!("pad: {} found over HID ({}, input reports of {len} bytes)", model.name(), if bluetooth { "Bluetooth" } else { "USB" }));
        Ok(Some(Hid { handle, event, model, bluetooth, ov: ManuallyDrop::new(Box::new(std::mem::zeroed())),
                      buf: ManuallyDrop::new(vec![0u8; len]), pending: false, reports: 0,
                      #[cfg(test)] last: [0; 16] }))
    }

    pub fn name(&self) -> &'static str { self.model.name() }

    /// Reads what has arrived since the last call. `Ok(Some(buttons))`: the latest reading; `Ok(None)`: nothing new;
    /// `Err`: the pad is gone (drop it).
    pub fn poll(&mut self) -> Result<Option<u16>, ()> {
        let mut latest = None;
        for _ in 0..64 { // a pad reports every few ms: a poll takes what is queued, not more than this
            unsafe {
                if !self.pending {
                    std::ptr::write_bytes(&mut **self.ov as *mut OVERLAPPED, 0, 1);
                    self.ov.hEvent = self.event;
                    let ok = ReadFile(self.handle, self.buf.as_mut_ptr(), self.buf.len() as u32, std::ptr::null_mut(), &mut **self.ov);
                    if ok == 0 {
                        if GetLastError() != ERROR_IO_PENDING { return Err(()); }
                        self.pending = true;
                        return Ok(latest);
                    }
                    self.pending = true; // completed at once: collected below like any other
                }
                let mut n = 0u32;
                if GetOverlappedResult(self.handle, &**self.ov, &mut n, 0) == 0 {
                    if GetLastError() == ERROR_IO_INCOMPLETE { return Ok(latest); }
                    self.pending = false;
                    return Err(());
                }
                self.pending = false;
                self.reports += 1;
                let report = &self.buf[..(n as usize).min(self.buf.len())];
                #[cfg(test)]
                { let k = report.len().min(self.last.len()); self.last[..k].copy_from_slice(&report[..k]); }
                if let Some(b) = buttons(self.model, self.bluetooth, report) { latest = Some(b); }
            }
        }
        Ok(latest)
    }
}

impl Drop for Hid {
    fn drop(&mut self) {
        unsafe {
            let mut safe = true;
            if self.pending {
                CancelIoEx(self.handle, &**self.ov);
                // the cancelled read completes at once; until it has, the driver may still write into buf and ov
                safe = WaitForSingleObject(self.event, 2000) == WAIT_OBJECT_0;
            }
            CloseHandle(self.handle);
            CloseHandle(self.event);
            if safe { ManuallyDrop::drop(&mut self.ov); ManuallyDrop::drop(&mut self.buf); } // else: leaked on purpose
        }
    }
}

/// The names of the HID devices raw input lists (`\\?\HID#VID_054C&PID_0CE6&MI_03#...`).
fn device_paths() -> Vec<String> {
    unsafe {
        let size = std::mem::size_of::<RAWINPUTDEVICELIST>() as u32;
        let mut n = 0u32;
        if GetRawInputDeviceList(std::ptr::null_mut(), &mut n, size) == u32::MAX || n == 0 { return Vec::new(); }
        let mut list: Vec<RAWINPUTDEVICELIST> = vec![std::mem::zeroed(); n as usize];
        let got = GetRawInputDeviceList(list.as_mut_ptr(), &mut n, size);
        if got == u32::MAX { return Vec::new(); }
        list.iter().take(got as usize).filter(|d| d.dwType == RIM_TYPEHID).filter_map(|d| {
            let mut chars = 0u32;
            if GetRawInputDeviceInfoW(d.hDevice, RIDI_DEVICENAME, std::ptr::null_mut(), &mut chars) == u32::MAX || chars == 0 { return None; }
            let mut name = vec![0u16; chars as usize];
            let copied = GetRawInputDeviceInfoW(d.hDevice, RIDI_DEVICENAME, name.as_mut_ptr() as *mut _, &mut chars);
            if copied == u32::MAX { return None; }
            let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            Some(String::from_utf16_lossy(&name[..end]))
        }).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::Model::{DualSense, DualShock4};
    use std::time::Duration;

    #[test]
    fn classifies_device_paths() {
        let usb = r"\\?\hid#vid_054c&pid_0ce6&mi_03#8&1&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let edge = r"\\?\HID#VID_054C&PID_0DF2&MI_03#7&1&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let bt = r"\\?\hid#{00001124-0000-1000-8000-00805f9b34fb}_vid&0002054c_pid&0ce6#a&1b8aaa7&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let ds4 = r"\\?\hid#vid_054c&pid_09cc&mi_03#8&1&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let xbox = r"\\?\hid#vid_045e&pid_0b12&ig_00#8&1&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert_eq!(classify(usb), Some((DualSense, false)));
        assert_eq!(classify(edge), Some((DualSense, false)));
        assert_eq!(classify(bt), Some((DualSense, true)));
        let ds4_v1 = r"\\?\hid#vid_054c&pid_05c4#8&1&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let ds4_dongle = r"\\?\hid#vid_054c&pid_0ba0&mi_03#8&1&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let ds4_bt = r"\\?\hid#{00001124-0000-1000-8000-00805f9b34fb}_vid&0002054c_pid&09cc#a&1b8aaa7&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let ds4_v1_bt = r"\\?\HID#{00001124-0000-1000-8000-00805F9B34FB}_VID&0002054C_PID&05C4#a&1b8aaa7&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let ds3 = r"\\?\hid#vid_054c&pid_0268#8&1&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        for p in [ds4, ds4_v1] { assert_eq!(classify(p), Some((DualShock4, false)), "{p}"); }
        for p in [ds4_bt, ds4_v1_bt] { assert_eq!(classify(p), Some((DualShock4, true)), "{p}"); }
        assert_eq!(classify(ds4_dongle), None); // listed even with no pad paired
        assert_eq!(classify(ds3), None);
        assert_eq!(classify(xbox), None);
        assert_eq!(classify("vid_054c"), None);
    }

    fn usb(b8: u8) -> Vec<u8> { let mut r = vec![0u8; 64]; r[0] = 0x01; r[8] = b8; r }
    fn usb2(b8: u8, b9: u8) -> Vec<u8> { let mut r = usb(b8); r[9] = b9; r }

    #[test]
    fn reads_the_five_buttons_from_a_usb_report() {
        assert_eq!(buttons(DualSense, false, &usb(0x08)), Some(0));                       // hat centred, nothing pressed
        assert_eq!(buttons(DualSense, false, &usb(0x06)), Some(DPAD_LEFT));               // left
        assert_eq!(buttons(DualSense, false, &usb(0x05)), Some(DPAD_LEFT));               // down-left
        assert_eq!(buttons(DualSense, false, &usb(0x07)), Some(DPAD_LEFT));               // up-left
        assert_eq!(buttons(DualSense, false, &usb(0x02)), Some(0));                       // right
        assert_eq!(buttons(DualSense, false, &usb(0x06 | 0x40)), Some(DPAD_LEFT | B));    // left + Circle
        assert_eq!(buttons(DualSense, false, &usb(0x06 | 0x10)), Some(DPAD_LEFT | X));    // left + Square
        assert_eq!(buttons(DualSense, false, &usb(0x06 | 0x80)), Some(DPAD_LEFT | Y));    // left + Triangle
        assert_eq!(buttons(DualSense, false, &usb2(0x06, 0x04)), Some(DPAD_LEFT | LT));   // left + L2
        assert_eq!(buttons(DualSense, false, &usb2(0x06, 0x08)), Some(DPAD_LEFT | RT));   // left + R2
        assert_eq!(buttons(DualSense, false, &usb(0x08 | 0x20)), Some(0));                // Cross alone is not used
    }

    #[test]
    fn reads_bluetooth_reports_and_ignores_others() {
        let mut full = vec![0u8; 78]; full[0] = 0x31; full[9] = 0x06 | 0x40; full[10] = 0x08;
        assert_eq!(buttons(DualSense, true, &full), Some(DPAD_LEFT | B | RT));
        let mut short = vec![0u8; 10]; short[0] = 0x01; short[5] = 0x06 | 0x10 | 0x80;
        assert_eq!(buttons(DualSense, true, &short), Some(DPAD_LEFT | X | Y));
        assert_eq!(buttons(DualSense, true, &usb(0x06)[..4]), None);                      // too short
        assert_eq!(buttons(DualSense, false, &full), None);                               // 0x31 is not a USB report
        let mut other = usb(0x06); other[0] = 0x05;
        assert_eq!(buttons(DualSense, false, &other), None);
        assert_eq!(buttons(DualSense, false, &[]), None);
    }

    #[test]
    fn reads_dualshock_4_reports() {
        // sticks at rest are 0x80 each, so a wrong offset would read one of them, not a zero
        let report = |len: usize, id: u8, at: usize, b: u8| { let mut r = vec![0x80u8; len]; r[0] = id; r[at] = b; r };
        // (Bluetooth, length, report id, button byte): USB, full Bluetooth, full Bluetooth in Windows' read size, short
        for (bt, len, id, at) in [(false, 64, 0x01, 5), (true, 78, 0x11, 7), (true, 547, 0x11, 7), (true, 10, 0x01, 5)] {
            let read = |b: u8| buttons(DualShock4, bt, &report(len, id, at, b));
            assert_eq!(read(0x08), Some(0));                        // hat centred, nothing pressed
            for hat in [0x05, 0x06, 0x07] { assert_eq!(read(hat), Some(DPAD_LEFT)); }
            for hat in [0x00, 0x01, 0x02, 0x03, 0x04] { assert_eq!(read(hat), Some(0)); }
            assert_eq!(read(0x06 | 0x40), Some(DPAD_LEFT | B));     // left + Circle
            assert_eq!(read(0x06 | 0x10), Some(DPAD_LEFT | X));     // left + Square
            assert_eq!(read(0x06 | 0x80), Some(DPAD_LEFT | Y));     // left + Triangle
            assert_eq!(read(0x08 | 0x20), Some(0));                 // Cross alone is not used
        }
        assert_eq!(buttons(DualShock4, true, &report(78, 0x31, 9, 0x06)), None);  // a DualSense's report
        assert_eq!(buttons(DualSense, true, &report(78, 0x11, 7, 0x06)), None);   // and the other way round
        assert_eq!(buttons(DualShock4, false, &report(78, 0x11, 7, 0x06)), None); // 0x11 is not a USB report
        assert_eq!(buttons(DualShock4, true, &[0x11, 0x80, 0, 0, 0, 0, 0]), None);   // too short
    }

    #[test]
    fn skips_dualshock_4_bluetooth_reports_without_pad_data() {
        let mut r = vec![0u8; 78]; r[0] = 0x11; r[7] = 0x06 | 0x40;
        r[1] = 0xc0; assert_eq!(buttons(DualShock4, true, &r), Some(DPAD_LEFT | B));
        r[1] = 0x40; assert_eq!(buttons(DualShock4, true, &r), None);
        r[7] = 0x08; assert_eq!(buttons(DualShock4, true, &r), None); // not "everything released"
        assert_eq!(buttons(DualShock4, true, &[0x11]), None);         // too short for the flag
    }

    /// Reads the real pad for 30 s and prints each change of the three buttons (D-pad left, Circle, Square) with the
    /// raw bytes 5 to 10 of the report (the button byte is one of them in every layout), so the layout can be checked against hardware:
    /// `cargo test --release live_dualsense -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a DualSense or DualShock 4 connected and someone pressing its buttons"]
    fn live_dualsense() {
        let mut h = Hid::open().expect("open failed").expect("no DualSense or DualShock 4 connected");
        println!("opened a {} ({}), reading for 30 s: press buttons now", h.name(), if h.bluetooth { "Bluetooth" } else { "USB" });
        let t0 = std::time::Instant::now();
        let (mut last, mut last_raw) = (u16::MAX, [0xffu8; 6]);
        while t0.elapsed() < Duration::from_secs(30) {
            let r = h.poll();
            let raw = [h.last[5], h.last[6], h.last[7], h.last[8], h.last[9], h.last[10]];
            match r {
                Ok(Some(b)) if b != last || raw != last_raw => {
                    println!("{:>6} ms  dpad-left {:<5} circle {:<5} square {:<5}  bytes 5..10 = {:02x?}  (id {:02x}, {} reports)",
                             t0.elapsed().as_millis(), b & DPAD_LEFT != 0, b & B != 0, b & X != 0, raw, h.last[0], h.reports);
                    last = b; last_raw = raw;
                }
                Ok(_) => {}
                Err(()) => panic!("the pad went away"),
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        println!("done: {} reports in 30 s", h.reports);
    }
}
