// The license and the notices, kept as plain text inside every copy of the DLL. The zip carries them as files, but the
// bare vi_radio.asi / vi_radio.dll downloads and the copies the updater fetches (update.rs) carry nothing else, and the
// MIT License of the Rust libraries built in here asks for its notice in every copy. Nothing reads it at run time; the
// export below is what keeps the linker from dropping it (#[used] alone did not). Search the DLL for
// "vi_radio.asi: license and notices" to find it.
static NOTICES: &str = concat!(
    "vi_radio.asi: license and notices\n\n",
    "==== LICENSE ====\n\n", include_str!("../../LICENSE"), "\n\n",
    "==== NOTICE.md ====\n\n", include_str!("../../NOTICE.md"), "\n\n",
    "==== LICENSE-MIT (earlier releases and MIT contributions) ====\n\n", include_str!("../../LICENSE-MIT"), "\n\n",
    "==== THIRD-PARTY-NOTICES.txt ====\n\n", include_str!("../../THIRD-PARTY-NOTICES.txt"), "\0",
);

/// The license and notices as one NUL-terminated UTF-8 string.
#[no_mangle]
pub extern "system" fn vi_radio_notices() -> *const u8 {
    NOTICES.as_ptr()
}
