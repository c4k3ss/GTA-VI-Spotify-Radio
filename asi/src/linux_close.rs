//! The native helper owns Linux pause/volume recovery. Do not install Windows
//! window-message or console hooks, or restore Windows audio sessions on Proton.
pub fn start() {}
pub fn stop() -> bool { true }
pub fn closing() -> bool { false }
