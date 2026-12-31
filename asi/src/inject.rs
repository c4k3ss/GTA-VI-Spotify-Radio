//! Item 3: Spotify through the game's own audio (car speakers, distance, ducking, the game's radio volume).
//!
//! The PS5 VI-Patch method (ref/VI-Patch/src/radioinject/ri.c), found again on the Xbox build (2026-12-09):
//! - the wave player's GenerateFrame is slot 0 of its vtable (image+0x65f4e20 -> image+0x34eb0). Each mixer tick it
//!   decodes 256 frames per channel into the mixer's channel buffers: `[[image+0xa923120] + 0x28] + slot * 0x400`
//!   (256 f32), slots = u16 at wave player +0x08 (count u16 at +0x78, 0xffff = unused). It returns 0 when it produced
//!   nothing (early exits at 0x351bc).
//! - wave player +0x34 (u16) = the sound id of the station it plays for (station +0x8; our clone has its own, 0x23 on
//!   2026-12-09: no other station shares it).
//! - mixer tick: u32 at `[image+0xa924088] + 0x1548` (187.5/s = 48000 / 256).
//! Our hook runs the game's GenerateFrame, and for wave players of our station overwrites what it wrote with 256 frames
//! of Spotify from a ring (filled by the capture thread, beat.rs). All wave players of the station in one tick get the
//! same block (built once per tick), except the outgoing one while the carrier's next song starts (MUTE_WP), which gets
//! silence. With nothing queued they get silence, never the carrier's song. Each wave player's
//! copy is raised by its song's headroom (+0xec, see WP_HEADROOM), which the game takes off again later.
//!
//! The carrier: our station needs a real music stream for the game to run wave players for it, so the music guard
//! (silence.rs) lets the clone's stream creates through while the hook is in (it plays a song we overwrite).
//!
//! Spotify's own output: muting it or setting its volume to 0 in the Windows mixer also silences the process-loopback
//! capture (the tap is after the per-app volume; measured 2026-12-09, tools/mute_probe). At 0.0001 (-80 dB) the capture
//! still carries the full signal in float (x 10000 gives the original level, no zeros), so while our station plays we
//! set Spotify's session volume to V_LOW and capture x 1/V_LOW. The original volume is saved to a file next to the DLL
//! until restored (see saved_line for its format). It is put back when the station stops playing, when the game window
//! is closed (close.rs: in this process, on its own thread, before the runtime ends the process), and at the next game
//! start if the file is still there. There is no helper process: a game that ends any other way (a crash, a kill, the
//! title ending itself) leaves the file, and Spotify lowered, to the next start or to whoever reads the file.
use crate::game::*;
use crate::log;
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows_sys::Win32::System::Memory::{VirtualProtect, PAGE_READWRITE};

pub const VT_WAVE_PLAYER: usize = 0x65f4e20;
pub const FN_GENERATE: usize = 0x34eb0;
pub const G_OUT: usize = 0xa923120;      // [g] + 0x28 = mixer channel buffers
pub const G_AUDIO: usize = 0xa924088;    // [g] + 0x1548 = mixer tick
pub(crate) const OUT_BUFS: usize = 0x28;
pub(crate) const AUDIO_TICK: usize = 0x1548;
pub(crate) const WP_SLOTS: usize = 0x08;
pub(crate) const WP_SOUND_ID: usize = 0x34;
pub(crate) const WP_CHANNELS: usize = 0x78;
pub(crate) const ST_SOUND_ID: usize = 0x08;
const AS_EFFECT: usize = 0x2c;           // station asset: stereo submix effect, 0xffffffff = none (139 of 141 stations)
pub(crate) const FRAMES: usize = 256;
/// Wave player +0xec (f32): the wave's headroom in dB, from its AWC channel header (s16 in 1/100 dB). The game plays a
/// wave at -headroom, after the wave player (measured 2026-12-10: radio songs reach the speakers at -8.22 dB - headroom
/// at 1 kHz, 9 identified songs within +-0.1 dB; the wave player's own output is the file's decode at 0.0 dB). Its music
/// is mastered so that file loudness - headroom = -14 LUFS (median of 1052 songs, 637 within +-0.25 dB). Our audio
/// inherits the carrier song's headroom, so each block we write is raised by it: Spotify, normalized to -14 LUFS, then
/// plays as loud as the game's own songs, whatever song carries it.
pub(crate) const WP_HEADROOM: usize = 0xec;
const HEADROOM_MAX: f32 = 24.0;          // dB; anything else read there = not a headroom, leave the block as it is

const SR: f64 = 48000.0;
const NFR: usize = 1 << 16;              // ring frames (1.37 s), stereo f32
const PREROLL: u32 = 2880;               // start (again) once 60 ms are queued
const HIGH: u32 = 14400;                 // more than 300 ms queued: drop back to PREROLL (only after a stall)
pub const V_LOW: f32 = 0.0001;           // Spotify's session volume while it plays through the game (-80 dB)
const HOLD: Duration = Duration::from_millis(700); // after lowering a playing Spotify: Windows ramps it, don't feed meanwhile
const HOLD_PAUSED: Duration = Duration::from_millis(150); // lowered while paused: nothing to ramp
/// A compensated packet louder than this (+18 dB over full scale) = Spotify's volume is not where we think: Windows still
/// ramping it, or someone raised it in the volume mixer (its lowest step, 1%, is already +40 dB). Not lower: a song can
/// peak well over full scale (normalization off, the equalizer up), and since the 7.1 capture (#11/#19) such peaks come
/// at their real level; at the old 2.0 they tripped the hold again and again, the music cutting out (#32).
const PEAK_MAX: f32 = 8.0;
const OUT_LATENCY: f64 = 0.03;           // the game's mix -> speakers (guess), for the dance clock

/// The hook is in (vtable slot points at us).
static INSTALLED: AtomicBool = AtomicBool::new(false);
static IMAGE: AtomicUsize = AtomicUsize::new(0);
static SLOT: AtomicUsize = AtomicUsize::new(0);
/// Our station (the clone); its wave players get our audio (0 = none). Its sound id (+0x8) is read live: the game
/// gives the station one the first time it plays (0xffff until then, the value unused wave players carry too, so a
/// copy taken at start-up matched thousands of other wave players and never ours; 2026-12-10).
static CLONE: AtomicUsize = AtomicUsize::new(0);
/// The capture thread writes into the ring (our station is on, Spotify is lowered).
static FEED: AtomicBool = AtomicBool::new(false);
/// Capture gain: 1/V_LOW while Spotify is lowered, else 1 (f32 bits). Every sample is multiplied by it, times
/// beat::session_gain (capture_gain).
static COMP: AtomicU32 = AtomicU32::new(0x3f80_0000);
/// No feeding before this QPC time (f64 bits): the volume ramp after lowering.
static HOLD_UNTIL: AtomicU64 = AtomicU64::new(0);
/// Output gain (f32 bits), vi_inject_gain.
static GAIN: AtomicU32 = AtomicU32::new(0x3f80_0000);
/// A local file's loudness gain as applied now (dB, f32 bits), ramping to loud::target_db().
static NORM_DB: AtomicU32 = AtomicU32::new(0);
/// Headroom of the carrier song last written over (f32 bits, NaN = none yet), for the log.
static CARRIER_DB: AtomicU32 = AtomicU32::new(0x7fc0_0000);
static INFLIGHT: AtomicU32 = AtomicU32::new(0);
/// Issue #11's diagnostics (diag.rs): 1 = Spotify was just lowered, 2 = its volume was just put back. Link thread only.
static VOL_EVENT: AtomicU8 = AtomicU8::new(0);
/// +1 at each of those changes, for beat.rs's level either side of it (a re-lowering keeps the same capture gain).
static VOL_GEN: AtomicU32 = AtomicU32::new(0);

/// Interleaved stereo f32 bits. Relaxed atomics (plain moves on x86): if the capture ever laps a stalled reader,
/// that block is torn audio, never a data race.
static RING: [AtomicU32; NFR * 2] = [const { AtomicU32::new(0) }; NFR * 2];
static W: AtomicU32 = AtomicU32::new(0);     // frames written (capture thread)
static R: AtomicU32 = AtomicU32::new(0);     // frames played (mixer)
static PRIMED: AtomicBool = AtomicBool::new(false);
/// +1 at each switch of app (switch_player); build() drops what was queued before it, even if no block was built while
/// the feed was off. FLUSH_SEEN: the count build() last acted on (build() only).
static FLUSH: AtomicU32 = AtomicU32::new(0);
static FLUSH_SEEN: AtomicU32 = AtomicU32::new(0);
/// Held around push()'s last check and its publish of W, and around switch_player's FLUSH step: a packet is published
/// wholly before a switch (then build() drops it with the flush) or not at all. Taken for a few instructions each.
static PUBLISH: AtomicBool = AtomicBool::new(false);
struct Publish;
impl Publish {
    fn take() -> Publish {
        while PUBLISH.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() { std::hint::spin_loop(); }
        Publish
    }
}
impl Drop for Publish { fn drop(&mut self) { PUBLISH.store(false, Ordering::Release); } }
static QUEUED: AtomicU32 = AtomicU32::new(0); // frames queued at the last block
static QAVG: AtomicU32 = AtomicU32::new(0);   // its average (f32 bits; ~1 s), for the dance delay

struct Blocks(UnsafeCell<[[f32; FRAMES * 3]; 2]>); // per tick parity: L, R, mono
unsafe impl Sync for Blocks {}
static BLK: Blocks = Blocks(UnsafeCell::new([[0.0; FRAMES * 3]; 2]));
static SILENT: [f32; FRAMES * 3] = [0.0; FRAMES * 3];
static CLOCK: AtomicU32 = AtomicU32::new(u32::MAX); // tick being built / built
static READY: AtomicU32 = AtomicU32::new(u32::MAX); // tick whose block is complete

pub static CALLS: AtomicU64 = AtomicU64::new(0);
pub static HITS: AtomicU64 = AtomicU64::new(0);
pub static BLOCKS: AtomicU64 = AtomicU64::new(0);
pub static UNDERRUNS: AtomicU64 = AtomicU64::new(0);
pub static SKIPS: AtomicU64 = AtomicU64::new(0);
pub static SPINS_LOST: AtomicU64 = AtomicU64::new(0);
pub static GATED: AtomicU64 = AtomicU64::new(0);

/// Diagnostics for "louder for half a second, mid-song" (2026-12-12): more than one wave player of our station in one
/// mixer tick. Each gets the same block, so the copies add up (in step: +6 dB for two at one level); vi_radio.log had
/// 0.05-0.43 s of such ticks every minute or two. Logged per episode (a run of such ticks, see take_overlap): its length,
/// the players' song headroom (different = the carrier's song changing, the same = another radio of the station) and
/// the game's own peak in each before our block went in. Counted per tick by the tick's builder (close_tick).
/// The cause (VODKA session 2026-12-13, 10 of 11 episodes, the user heard one as it was logged): the carrier's next song
/// starts 0.09-0.18 s before the last one stops, and both got our audio. Since then the outgoing one gets silence (MUTE).
pub static OVERLAP_TICKS: AtomicU64 = AtomicU64::new(0);
/// The outgoing wave player of a carrier song change: it gets silence instead of our block until it stops. Set by the
/// tick's builder (close_tick) from the tick before: exactly two wave players of ours with different songs (headroom),
/// one of them the one that played alone before. Two of the same song (another radio of the station) both keep ours.
static MUTE_WP: AtomicUsize = AtomicUsize::new(0);
/// The wave player of the last tick that had exactly one of ours (0 after a tick with none of ours in between).
static SOLO_WP: AtomicUsize = AtomicUsize::new(0);
/// Blocks of silence given to an outgoing wave player (MUTE_WP), for the stats line.
pub static MUTED: AtomicU64 = AtomicU64::new(0);
static TICK_N: AtomicU32 = AtomicU32::new(0);   // our wave players in the tick being counted
static TICK_AT: AtomicU32 = AtomicU32::new(0);  // that tick
static TICK_WP: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2]; // its first two: wave player,
static TICK_H: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];      // headroom (f32 bits),
static TICK_PK: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];     // the game's own peak (f32 bits)
struct Episode { len: u32, max_n: u32, muted: u32, wp: [usize; 2], h: [u32; 2], pk: [f32; 2] }
struct EpCell(UnsafeCell<Episode>); // the builders' only (one per tick, ordered by CLOCK)
unsafe impl Sync for EpCell {}
static EPISODE: EpCell = EpCell(UnsafeCell::new(Episode { len: 0, max_n: 0, muted: 0, wp: [0; 2], h: [0; 2], pk: [0.0; 2] }));
static EP_LOCK: AtomicBool = AtomicBool::new(false); // close_tick: EPISODE and TICK_AT/TICK_N's reset
/// Ticks seen out of order: a builder that found EP_LOCK taken, or a wave player registering after a newer tick's builder
/// closed its tick (including a tick change during registration). Not expected: if it isn't 0, the counts can be off.
pub static OUT_OF_ORDER: AtomicU64 = AtomicU64::new(0);
/// The last finished episode, for the link thread: a seqlock (DONE_SEQ odd while finish() writes, +2 per episode).
static DONE_SEQ: AtomicU32 = AtomicU32::new(0);
static DONE_LEN: AtomicU32 = AtomicU32::new(0);
static DONE_N: AtomicU32 = AtomicU32::new(0);
static DONE_H: AtomicU64 = AtomicU64::new(0);   // h0 << 32 | h1
static DONE_PK: AtomicU64 = AtomicU64::new(0);  // pk0 << 32 | pk1
static DONE_HOW: AtomicU32 = AtomicU32::new(0); // after it: 0 none of ours, 1/2 the first/second played on, 3 another, 4 the same twice
static DONE_MUTED: AtomicU32 = AtomicU32::new(0); // its ticks with the outgoing one silenced (MUTE_WP)
static TAKEN: AtomicU32 = AtomicU32::new(0);    // link thread: the last DONE_SEQ logged

#[inline] fn f(bits: &AtomicU32) -> f32 { f32::from_bits(bits.load(Ordering::Relaxed)) }

/// The tick's builder, before its block: count the tick before (TICK_*) into the episode, and finish the episode when
/// that tick had one wave player of ours or less, or nothing of ours ran since. EP_LOCK: a builder still in here when
/// the next tick's starts (not expected: the mixer finishes a tick first) makes that one skip, its count goes on.
unsafe fn close_tick(tick: u32) {
    if EP_LOCK.swap(true, Ordering::Acquire) { OUT_OF_ORDER.fetch_add(1, Ordering::Relaxed); return; }
    close_locked(tick);
    EP_LOCK.store(false, Ordering::Release);
}
unsafe fn close_locked(tick: u32) {
    let at = TICK_AT.swap(tick, Ordering::Relaxed);
    let n = TICK_N.swap(0, Ordering::Relaxed);
    let gap = tick.wrapping_sub(at) > 1;
    let ep = &mut *EPISODE.0.get();
    let wp = [TICK_WP[0].load(Ordering::Relaxed), TICK_WP[1].load(Ordering::Relaxed)];
    let h = [TICK_H[0].load(Ordering::Relaxed), TICK_H[1].load(Ordering::Relaxed)];
    // the closed tick's outgoing wave player, if any; then the one for this tick (from the closed tick: it is the one
    // just before this one unless nothing of ours ran in between)
    let was = MUTE_WP.load(Ordering::Relaxed);
    MUTE_WP.store(outgoing(n, wp, h, SOLO_WP.load(Ordering::Relaxed), gap), Ordering::Relaxed);
    if gap { SOLO_WP.store(0, Ordering::Relaxed); } else if n == 1 { SOLO_WP.store(wp[0], Ordering::Relaxed); }
    if n >= 2 {
        OVERLAP_TICKS.fetch_add(1, Ordering::Relaxed);
        let pk = [f(&TICK_PK[0]), f(&TICK_PK[1])];
        if ep.len == 0 {
            *ep = Episode { len: 0, max_n: n, muted: 0, wp, h, pk };
        } else {
            ep.max_n = ep.max_n.max(n);
            for i in 0..2 { for j in 0..2 { if wp[i] == ep.wp[j] { ep.pk[j] = ep.pk[j].max(pk[i]); } } }
        }
        if was != 0 && (wp[0] == was || wp[1] == was) { ep.muted += 1; }
        ep.len += 1;
        if gap { finish(ep, 0); }
    } else if ep.len > 0 {
        // the tick after the episode (what came later, a gap, does not change who played on in it)
        let how = if n == 0 { 0 } else if wp[0] == ep.wp[0] { 1 } else if wp[0] == ep.wp[1] { 2 } else { 3 };
        finish(ep, how);
    }
}
/// Publish the episode: DONE_SEQ is odd while the fields are being written (a seqlock; take_overlap reads again).
fn finish(ep: &mut Episode, how: u32) {
    DONE_SEQ.fetch_add(1, Ordering::Relaxed);
    std::sync::atomic::fence(Ordering::Release);
    DONE_LEN.store(ep.len, Ordering::Relaxed);
    DONE_N.store(ep.max_n, Ordering::Relaxed);
    DONE_H.store((ep.h[0] as u64) << 32 | ep.h[1] as u64, Ordering::Relaxed);
    DONE_PK.store((ep.pk[0].to_bits() as u64) << 32 | ep.pk[1].to_bits() as u64, Ordering::Relaxed);
    DONE_HOW.store(if ep.wp[0] == ep.wp[1] { 4 } else { how }, Ordering::Relaxed);
    DONE_MUTED.store(ep.muted, Ordering::Relaxed);
    DONE_SEQ.fetch_add(1, Ordering::Release);
    ep.len = 0;
}

/// The wave player that gets silence in the next tick, from the tick before it (`gap`: nothing of ours ran in between):
/// with exactly two of ours (`wp`, their headroom `hb` as f32 bits), of different songs, the one that had been playing
/// alone (`solo`) is the carrier's outgoing song. Anything else (the same song twice = another radio of the station, a
/// headroom that is not one, more than two, or neither of them the one from before) keeps our audio in all of them.
fn outgoing(n: u32, wp: [usize; 2], hb: [u32; 2], solo: usize, gap: bool) -> usize {
    let real = |b: u32| { let h = f32::from_bits(b); h.is_finite() && h.abs() <= HEADROOM_MAX };
    if gap || n != 2 || solo == 0 || wp[0] == wp[1] || hb[0] == hb[1] || !real(hb[0]) || !real(hb[1]) { return 0; }
    if wp[0] == solo { wp[0] } else if wp[1] == solo { wp[1] } else { 0 }
}

/// Link thread: the overlap episode finished since the last call, as a log line.
pub fn take_overlap() -> Option<String> {
    let last = TAKEN.load(Ordering::Relaxed);
    let (mut seq, mut len, mut n, mut h, mut pk, mut how, mut muted) = (0, 0, 0, 0, 0, 0, 0);
    let mut read = false;
    for _ in 0..100 {
        seq = DONE_SEQ.load(Ordering::Acquire);
        if seq == last { return None; }
        if seq & 1 != 0 { std::hint::spin_loop(); continue; }
        len = DONE_LEN.load(Ordering::Relaxed);
        n = DONE_N.load(Ordering::Relaxed);
        h = DONE_H.load(Ordering::Relaxed);
        pk = DONE_PK.load(Ordering::Relaxed);
        how = DONE_HOW.load(Ordering::Relaxed);
        muted = DONE_MUTED.load(Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Acquire);
        if DONE_SEQ.load(Ordering::Relaxed) == seq { read = true; break; }
    }
    if !read { return None; } // being written all along: the next call
    TAKEN.store(seq, Ordering::Relaxed);
    let db = |b: u64| f32::from_bits(b as u32);
    let (h0, h1, p0, p1) = (db(h >> 32), db(h), db(pk >> 32), db(pk));
    let what = if h0.to_bits() == h1.to_bits() { "the same song" } else { "different songs" };
    let after = match how {
        1 => "the first played on", 2 => "the second played on", 3 => "another one played on",
        4 => "one wave player twice in a tick", _ => "none of ours after it",
    };
    let more = (seq.wrapping_sub(last) / 2).saturating_sub(1); // two steps per episode
    Some(format!("{n} wave players of the station for {len} ticks ({:.2} s): {what}, headroom {h0:+.2} / {h1:+.2} dB, the game's own peak {p0:.3} / {p1:.3}; {after}{}{}",
        len as f64 * FRAMES as f64 / SR,
        if muted > 0 { format!("; the outgoing one got silence in {muted} of them") } else { String::new() },
        if more > 0 { format!(" ({more} more not shown)") } else { String::new() }))
}

pub fn installed() -> bool { INSTALLED.load(Ordering::SeqCst) }
pub fn feeding() -> bool { FEED.load(Ordering::Relaxed) }

/// Within the hold after lowering (HOLD): push drops what is captured then (Windows still ramps the app's volume down,
/// so that audio x the capture gain would be far too loud), and beat.rs's levels leave it out the same way.
pub fn holding(now: f64) -> bool { now < f64::from_bits(HOLD_UNTIL.load(Ordering::Relaxed)) }
/// Spotify was just lowered (Some(true)) or put back (Some(false)) since the last call; for diag.rs.
pub fn take_volume_event() -> Option<bool> {
    match VOL_EVENT.swap(0, Ordering::Relaxed) { 1 => Some(true), 2 => Some(false), _ => None }
}
/// Counts Spotify's volume changes (lowered, put back); for beat.rs.
pub fn volume_gen() -> u32 { VOL_GEN.load(Ordering::Relaxed) }

/// Multiply captured samples by this: 1/V_LOW while Spotify is lowered, times what the capture's own audio session
/// volume takes off (the game's volume in Windows' mixer, beat::session_gain).
pub fn capture_gain() -> f32 { f(&COMP) * crate::beat::session_gain() }

/// Our station's sound id as the game has it now (0xffff = none yet; 0x10000 = hook not in).
pub fn sound_id() -> u32 {
    let clone = CLONE.load(Ordering::Relaxed);
    if clone == 0 { 0x10000 } else { unsafe { core::ptr::read_unaligned((clone + ST_SOUND_ID) as *const u16) as u32 } }
}

/// Headroom (dB) of the carrier song our audio last went out on; NaN before the first block.
pub fn carrier_db() -> f32 { f(&CARRIER_DB) }

/// Extra delay of what the player hears vs the capture clock while our audio goes through the game (s).
pub fn delay_s() -> f64 {
    if !FEED.load(Ordering::Relaxed) || !PRIMED.load(Ordering::Relaxed) { return 0.0; }
    f(&QAVG) as f64 / SR + OUT_LATENCY
}

/// Capture thread: one packet, interleaved stereo f32 as captured (None = silent packet of `frames`).
pub fn push(data: Option<&[f32]>, frames: usize, now: f64) {
    let flush = FLUSH.load(Ordering::Acquire);
    if !FEED.load(Ordering::Relaxed) || frames == 0 { return; }
    if now < f64::from_bits(HOLD_UNTIL.load(Ordering::Relaxed)) { return; }
    let comp = capture_gain();
    if let Some(d) = data {
        if too_loud(d, comp) {
            // the volume is ramping (or someone raised Spotify): this would be painfully loud; hold a bit
            GATED.fetch_add(1, Ordering::Relaxed);
            HOLD_UNTIL.store((now + 0.3).to_bits(), Ordering::Relaxed);
            return;
        }
    }
    crate::loud::measure(data, frames, comp);
    let mut w = W.load(Ordering::Relaxed);
    for i in 0..frames {
        let at = (w as usize & (NFR - 1)) * 2;
        let (l, r) = match data { Some(d) => (d[2 * i] * comp, d[2 * i + 1] * comp), None => (0.0, 0.0) };
        RING[at].store(l.to_bits(), Ordering::Relaxed);
        RING[at + 1].store(r.to_bits(), Ordering::Relaxed);
        w = w.wrapping_add(1);
    }
    // a switch of app (or the feed off) while this packet was written: not published, it is the app left's
    let _p = Publish::take();
    if !FEED.load(Ordering::SeqCst) || FLUSH.load(Ordering::Acquire) != flush { return; }
    W.store(w, Ordering::Release);
}

/// A captured packet that, given `comp`, would be far too loud to be a song (PEAK_MAX).
fn too_loud(d: &[f32], comp: f32) -> bool { d.iter().fold(0f32, |m, x| m.max(x.abs())) * comp > PEAK_MAX }

/// Build the 256-frame block for one tick from the ring (or silence).
unsafe fn build(blk: &mut [f32; FRAMES * 3]) {
    // the station switched apps since the last block: nothing of the app left is played (the count read before the
    // write position, so that position covers everything published before the switch)
    let flush = FLUSH.load(Ordering::Acquire);
    let w = W.load(Ordering::Acquire);
    let mut r = R.load(Ordering::Relaxed);
    let mut avail = w.wrapping_sub(r);
    let mut ok = false;
    let flushed = flush != FLUSH_SEEN.load(Ordering::Relaxed);
    if flushed { FLUSH_SEEN.store(flush, Ordering::Relaxed); }
    if flushed || !FEED.load(Ordering::Relaxed) || avail > NFR as u32 {
        r = w; PRIMED.store(false, Ordering::Relaxed);
    } else {
        if avail > HIGH { r = w.wrapping_sub(PREROLL); avail = PREROLL; SKIPS.fetch_add(1, Ordering::Relaxed); }
        if !PRIMED.load(Ordering::Relaxed) && avail >= PREROLL { PRIMED.store(true, Ordering::Relaxed); }
        if PRIMED.load(Ordering::Relaxed) {
            if avail >= FRAMES as u32 { ok = true; } else { PRIMED.store(false, Ordering::Relaxed); UNDERRUNS.fetch_add(1, Ordering::Relaxed); }
        }
    }
    let want = crate::loud::target_db();
    if ok {
        // a local file's loudness gain (loud.rs): ramped, across the block sample by sample
        let cur = f(&NORM_DB);
        let step = crate::loud::RAMP_DB_PER_S * FRAMES as f32 / SR as f32;
        let next = if want > cur { (cur + step).min(want) } else { (cur - step).max(want) };
        NORM_DB.store(next.to_bits(), Ordering::Relaxed);
        let g = f(&GAIN);
        let g0 = g * 10f32.powf(cur / 20.0);
        let dg = (g * 10f32.powf(next / 20.0) - g0) / FRAMES as f32;
        for k in 0..FRAMES {
            let gk = g0 + dg * k as f32;
            let at = ((r as usize + k) & (NFR - 1)) * 2;
            let (l, rr) = (f32::from_bits(RING[at].load(Ordering::Relaxed)) * gk, f32::from_bits(RING[at + 1].load(Ordering::Relaxed)) * gk);
            blk[k] = l; blk[FRAMES + k] = rr; blk[2 * FRAMES + k] = (l + rr) * 0.5;
        }
        r = r.wrapping_add(FRAMES as u32);
        BLOCKS.fetch_add(1, Ordering::Relaxed);
    } else {
        blk.fill(0.0);
        NORM_DB.store(want.to_bits(), Ordering::Relaxed); // nothing playing: no ramp to hear
    }
    R.store(r, Ordering::Relaxed);
    let q = w.wrapping_sub(r).min(NFR as u32);
    QUEUED.store(q, Ordering::Relaxed);
    let a = f(&QAVG);
    QAVG.store((a + (q as f32 - a) * 0.005).to_bits(), Ordering::Relaxed);
}

unsafe fn replace(wp: usize) {
    let clone = CLONE.load(Ordering::Relaxed);
    if clone == 0 { return; }
    let target = core::ptr::read_unaligned((clone + ST_SOUND_ID) as *const u16);
    if target == 0xffff || core::ptr::read_unaligned((wp + WP_SOUND_ID) as *const u16) != target { return; }
    let image = IMAGE.load(Ordering::Relaxed);
    let g = rq(image + G_OUT); if g == 0 { return; }
    let ob = rq(g + OUT_BUFS); if ob == 0 { return; }
    let a = rq(image + G_AUDIO); if a == 0 { return; }
    let tick = rd(a + AUDIO_TICK);
    HITS.fetch_add(1, Ordering::Relaxed);
    let cell = BLK.0.get();
    let par = (tick & 1) as usize;
    let old = CLOCK.load(Ordering::Acquire);
    let mut lost = false;
    if old != tick && CLOCK.compare_exchange(old, tick, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
        close_tick(tick);
        build(&mut (*cell)[par]);
        READY.store(tick, Ordering::Release);
    } else {
        // another wave player of the station builds this tick's block: wait for it (microseconds); if that takes too
        // long this wave player gets silence (the shared block is the builder's: never written here)
        let mut n = 0;
        while READY.load(Ordering::Acquire) != tick {
            n += 1;
            if n > 20000 { SPINS_LOST.fetch_add(1, Ordering::Relaxed); lost = true; break; }
            std::hint::spin_loop();
        }
    }
    // the carrier's outgoing song (MUTE_WP, set by this tick's builder before READY): silence, so our audio is not
    // heard twice while the next song starts
    let muted = !lost && wp == MUTE_WP.load(Ordering::Relaxed);
    if muted { MUTED.fetch_add(1, Ordering::Relaxed); }
    let blk: &[f32; FRAMES * 3] = if lost || muted { &SILENT } else { &(*cell)[par] };
    // the game will play this wave player at -headroom: raise our block by it (per wave player: two of the station's
    // can overlap at a song change, each with its own song's headroom)
    let h = core::ptr::read_unaligned((wp + WP_HEADROOM) as *const f32);
    let hg = if h.is_finite() && h.abs() <= HEADROOM_MAX {
        if !muted { CARRIER_DB.store(h.to_bits(), Ordering::Relaxed); }
        10f32.powf(h / 20.0)
    } else { 1.0 };
    let ch = (core::ptr::read_unaligned((wp + WP_CHANNELS) as *const u16) as usize).min(8);
    // diagnostics (OVERLAP_TICKS): this wave player in this tick, and the game's own peak in its first channel
    let mut pk = 0f32;
    if let Some(slot) = (0..ch).map(|i| core::ptr::read_unaligned((wp + WP_SLOTS + 2 * i) as *const u16)).find(|&s| s != 0xffff) {
        let src = (ob + slot as usize * 0x400) as *const f32;
        for k in 0..FRAMES { pk = pk.max((*src.add(k)).abs()); }
    }
    // not a wave player that gave up waiting (lost): its builder may not have closed the tick before yet; nor one whose
    // tick a newer tick's builder already closed (counted, see OUT_OF_ORDER)
    let late = !lost && TICK_AT.load(Ordering::Relaxed) != tick;
    if late { OUT_OF_ORDER.fetch_add(1, Ordering::Relaxed); }
    let i = if lost || late { usize::MAX } else { TICK_N.fetch_add(1, Ordering::Relaxed) as usize };
    if i < 2 {
        TICK_WP[i].store(wp, Ordering::Relaxed);
        TICK_H[i].store(h.to_bits(), Ordering::Relaxed);
        TICK_PK[i].store(pk.to_bits(), Ordering::Relaxed);
    }
    // A newer builder can close the tick between the check above and these stores. We cannot retract the
    // registration after its reset, but must flag the session even when the builders never held EP_LOCK together.
    // CLOCK also catches an older builder resuming close_tick after a newer builder already finished it.
    if !lost && !late && (TICK_AT.load(Ordering::Relaxed) != tick || CLOCK.load(Ordering::Relaxed) != tick) {
        OUT_OF_ORDER.fetch_add(1, Ordering::Relaxed);
    }
    for i in 0..ch {
        let slot = core::ptr::read_unaligned((wp + WP_SLOTS + 2 * i) as *const u16);
        if slot == 0xffff { continue; }
        let src = if ch == 1 { &blk[2 * FRAMES..3 * FRAMES] } else { &blk[(i & 1) * FRAMES..(i & 1) * FRAMES + FRAMES] };
        let dst = (ob + slot as usize * 0x400) as *mut f32;
        for (k, v) in src.iter().enumerate() { *dst.add(k) = v * hg; }
    }
}

/// Slot 0 of the wave player vtable. rax of the game's function is passed through as it is.
unsafe extern "system" fn generate_hook(wp: usize) -> usize {
    INFLIGHT.fetch_add(1, Ordering::SeqCst);
    let orig: unsafe extern "system" fn(usize) -> usize = std::mem::transmute(IMAGE.load(Ordering::Relaxed) + FN_GENERATE);
    let r = orig(wp);
    CALLS.fetch_add(1, Ordering::Relaxed);
    if r & 0xff != 0 {
        replace(wp);
        #[cfg(feature = "dev")] crate::rec::on_block(IMAGE.load(Ordering::Relaxed), wp);
    }
    INFLIGHT.fetch_sub(1, Ordering::SeqCst);
    r
}

unsafe fn write_slot(slot: usize, v: usize) -> bool {
    let mut old = 0u32;
    if VirtualProtect(slot as *const _, 8, PAGE_READWRITE, &mut old) == 0 { return false; }
    core::ptr::write_volatile(slot as *mut usize, v);
    let mut tmp = 0u32;
    VirtualProtect(slot as *const _, 8, old, &mut tmp);
    true
}

pub unsafe fn install(image: usize, clone: usize) -> Result<(), String> {
    if INSTALLED.load(Ordering::SeqCst) { return Ok(()); }
    if clone == 0 { return Err("no clone".into()); }
    let slot = image + VT_WAVE_PLAYER;
    let cur = rq(slot);
    if cur != image + FN_GENERATE {
        return Err(format!("wave player vtable slot 0 reads image+{:#x} (want image+{FN_GENERATE:#x}): other game build or another hook; not installed",
            cur.wrapping_sub(image)));
    }
    let sid = rd(clone + ST_SOUND_ID) & 0xffff;
    // the clone's asset must name no submix effect (VI-Patch: the known effect plays the left channel on both sides);
    // setup.rs zeroes the asset's +0x18..+0x40, and 0 is not "none"
    let asset = rq(clone + ST_ASSET);
    if asset != 0 && rd(asset + AS_EFFECT) != 0xffff_ffff {
        log(&format!("inject: clone asset effect {:#x} -> none", rd(asset + AS_EFFECT)));
        core::ptr::write_unaligned((asset + AS_EFFECT) as *mut u32, 0xffff_ffff);
    }
    IMAGE.store(image, Ordering::SeqCst);
    SLOT.store(slot, Ordering::SeqCst);
    CLONE.store(clone, Ordering::SeqCst);
    if !write_slot(slot, generate_hook as *const () as usize) { return Err("VirtualProtect on the vtable failed".into()); }
    INSTALLED.store(true, Ordering::SeqCst);
    // the carrier: let our station's music stream be created (we overwrite everything it plays)
    crate::silence::set_pass(true);
    let when = if sid == 0xffff { " (none yet: the game gives one when the station first plays)" } else { "" };
    log(&format!("inject: wave player hook in (vtable image+{VT_WAVE_PLAYER:#x}), station sound id {sid:#x}{when}, guard passes the clone's streams"));
    Ok(())
}

/// DLL detach: guard blocks again, vtable slot back, wait for calls still in our code.
pub unsafe fn teardown() {
    if !INSTALLED.swap(false, Ordering::SeqCst) { return; }
    FEED.store(false, Ordering::SeqCst);
    crate::silence::set_pass(false);
    let image = IMAGE.load(Ordering::SeqCst);
    write_slot(SLOT.load(Ordering::SeqCst), image + FN_GENERATE);
    CLONE.store(0, Ordering::SeqCst);
    let t0 = Instant::now();
    while INFLIGHT.load(Ordering::SeqCst) != 0 && t0.elapsed() < Duration::from_millis(500) { std::thread::sleep(Duration::from_millis(1)); }
    std::thread::sleep(Duration::from_millis(20)); // a call that read the slot just before the write
    log(&format!("inject: hook removed (calls {}, hits {}, blocks {}, underruns {}, skips {})", CALLS.load(Ordering::Relaxed),
        HITS.load(Ordering::Relaxed), BLOCKS.load(Ordering::Relaxed), UNDERRUNS.load(Ordering::Relaxed), SKIPS.load(Ordering::Relaxed)));
}

/// vi_radio.toml volume_db (link.rs): the output gain, in dB. Only what the game plays (build) changes; the capture, its
/// loudness measurements and the peak gate stay before it.
pub fn set_volume_db(db: f32) { GAIN.store(10f32.powf(db / 20.0).to_bits(), Ordering::SeqCst); }

/// inject.py call vi_inject_gain <hex>: output gain in 1/1000 (0x3e8 = 1.0).
#[no_mangle]
pub unsafe extern "system" fn vi_inject_gain(p: *const u64) -> u32 {
    if p.is_null() { return 1; }
    let g = (*p as f32 / 1000.0).clamp(0.0, 8.0);
    GAIN.store(g.to_bits(), Ordering::SeqCst);
    log(&format!("inject: gain {g:.3}"));
    0
}

pub fn stats() -> String {
    format!("calls {} hits {} blocks {} underruns {} skips {} lost {} gated {} queued {:.0} ms local-file gain {:+.1} dB overlap {} ticks ({} out of order) muted {}",
        CALLS.load(Ordering::Relaxed), HITS.load(Ordering::Relaxed), BLOCKS.load(Ordering::Relaxed), UNDERRUNS.load(Ordering::Relaxed),
        SKIPS.load(Ordering::Relaxed), SPINS_LOST.load(Ordering::Relaxed), GATED.load(Ordering::Relaxed),
        QUEUED.load(Ordering::Relaxed) as f64 * 1000.0 / SR, f(&NORM_DB), OVERLAP_TICKS.load(Ordering::Relaxed),
        OUT_OF_ORDER.load(Ordering::Relaxed), MUTED.load(Ordering::Relaxed))
}

// ---- Spotify's own output (runs on the link thread; COM initialized there) ----

fn vol_file() -> std::path::PathBuf { vol_file_of(crate::player::active()) }
fn vol_file_of(p: &crate::player::Player) -> std::path::PathBuf { crate::our_dir().join(p.volume_file) }

/// Tests: the process that is "Spotify" (0 = the real one), with silent streams, so the real one is left alone.
#[cfg(test)]
static STAND_IN: AtomicU32 = AtomicU32::new(0);

/// The processes of the app the station follows whose audio sessions are lowered (player.rs: its sound rule).
pub(crate) fn player_pids() -> Vec<u32> { pids_of(crate::player::active()) }
/// Spotify's own processes, for the Spotify-only extras (artists.rs: its window).
pub(crate) fn spotify_pids() -> Vec<u32> { pids_of(&crate::player::SPOTIFY) }
fn pids_of(p: &crate::player::Player) -> Vec<u32> {
    #[cfg(test)]
    if STAND_IN.load(Ordering::SeqCst) != 0 { return vec![STAND_IN.load(Ordering::SeqCst)]; }
    p.pids()
}

/// A Spotify audio session: its output device (Windows' endpoint id), whether it plays there now, its volume control.
pub(crate) struct Sess { dev: String, active: bool, v: ISimpleAudioVolume }

#[cfg(test)]
pub(crate) unsafe fn spotify_sessions() -> Vec<ISimpleAudioVolume> { spotify_outputs().into_iter().map(|s| s.v).collect() }

/// Every audio session of the followed app's processes (player_pids: Spotify's are every Spotify.exe) on every active
/// output device.
unsafe fn spotify_outputs() -> Vec<Sess> { outputs_of(crate::player::active()) }
/// The same for app `p` (also one the station followed in an earlier game, restore_left).
unsafe fn outputs_of(p: &crate::player::Player) -> Vec<Sess> {
    let pids = pids_of(p);
    let mut out = Vec::new();
    if pids.is_empty() { return out; }
    let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return out };
    let Ok(col) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return out };
    for i in 0..col.GetCount().unwrap_or(0) {
        let Ok(dev) = col.Item(i) else { continue };
        let Ok(id) = dev.GetId() else { continue };
        let name = id.to_string().unwrap_or_default();
        windows::Win32::System::Com::CoTaskMemFree(Some(id.0 as *const _));
        let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
        let Ok(se) = mgr.GetSessionEnumerator() else { continue };
        for j in 0..se.GetCount().unwrap_or(0) {
            let Ok(c) = se.GetSession(j) else { continue };
            let Ok(c2) = c.cast::<IAudioSessionControl2>() else { continue };
            if !pids.contains(&c2.GetProcessId().unwrap_or(0)) { continue; }
            let active = c.GetState().map_or(false, |s| s == AudioSessionStateActive);
            if let Ok(v) = c.cast::<ISimpleAudioVolume>() { out.push(Sess { dev: name.clone(), active, v }); }
        }
    }
    out
}

/// The loudest of app `p`'s audio sessions now, on any active output device, as Windows' meter reads it (after the
/// session's volume: lowered, an app still reads far above SOUNDING_PEAK while its music plays; paused, 0). 0 if it has
/// none. player.rs Picker: is another app heard; link.rs switch_to: is the app left heard on this PC (a remote of
/// another device is not). With it, whether any of those sessions has a stream running now (Windows' Active state; a
/// session playing silence, or a lowered app between songs, is active with next to no peak).
pub(crate) unsafe fn level_of(p: &crate::player::Player) -> (f32, bool) {
    use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
    let pids = pids_of(p);
    let (mut peak, mut active) = (0f32, false);
    if pids.is_empty() { return (peak, active); }
    let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return (peak, active) };
    let Ok(col) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return (peak, active) };
    for i in 0..col.GetCount().unwrap_or(0) {
        let Ok(dev) = col.Item(i) else { continue };
        let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
        let Ok(se) = mgr.GetSessionEnumerator() else { continue };
        for j in 0..se.GetCount().unwrap_or(0) {
            let Ok(c) = se.GetSession(j) else { continue };
            let Ok(c2) = c.cast::<IAudioSessionControl2>() else { continue };
            if !pids.contains(&c2.GetProcessId().unwrap_or(0)) { continue; }
            active |= c.GetState().map_or(false, |s| s == AudioSessionStateActive);
            if let Ok(m) = c.cast::<IAudioMeterInformation>() { peak = peak.max(m.GetPeakValue().unwrap_or(0.0)); }
        }
    }
    (peak, active)
}
/// An app's sessions above this peak are heard (-140 dBFS).
pub(crate) const SOUNDING_PEAK: f32 = 1e-7;

/// The first step of a switch of app (link.rs switch_to): nothing more goes into the game, and nothing captured is raised.
pub(crate) fn feed_off() {
    if FEED.swap(false, Ordering::SeqCst) { log("inject: feeding off"); }
    COMP.store(1f32.to_bits(), Ordering::SeqCst);
}

/// The station follows another app (link.rs switch_to, after SpotifyVolume::leave): the feed off and the capture gain 1
/// (nothing captured from the app left is played, nothing from the new one raised before it is lowered), the volume
/// controls kept for the app left dropped (put_back_gone must never set them from the new app's device file), then the
/// new app. With the volume lock held, so a lowering or a close's restore runs wholly before or after the switch.
pub(crate) fn switch_player(new: usize) {
    let _ops = vol_ops();
    FEED.store(false, Ordering::SeqCst);
    COMP.store(1f32.to_bits(), Ordering::SeqCst);
    { let _p = Publish::take(); FLUSH.fetch_add(1, Ordering::Release); }
    kept().clear();
    crate::player::set_active(new);
}

/// Spotify's volume while it plays through the game. Owned by the link thread.
pub struct SpotifyVolume {
    /// the volume (and Spotify's own mute) to put back, saved when we first lowered it; None = we have not lowered it
    saved: Option<(f32, bool)>,
    restore_due: Option<Instant>,
    last_check: Option<Instant>,
    /// when the devices still owed their volume (dev_file) were last looked for
    last_settle: Option<Instant>,
    /// Spotify goes on playing on the PC when the game exits (link.rs: it was playing before the station took it and
    /// pause_on_start = false), else it is paused when the game window closes (close.rs); `written`: what the volume
    /// file says now.
    hand_back: bool,
    written: bool,
    /// when apps the station followed earlier in this game were last looked at (tidy_others)
    last_tidy: Option<Instant>,
}

impl SpotifyVolume {
    fn blank() -> Self {
        SpotifyVolume { saved: None, restore_due: None, last_check: None, last_settle: None, hand_back: false, written: false, last_tidy: None }
    }

    /// Start of the link thread: a volume left low by a crash is put back.
    pub fn new() -> Self {
        let mut s = SpotifyVolume::blank();
        let lock = FileLock::take();
        // a fork's record for another app in the file of an app not followed now (forks write them into Spotify's): moved
        // to that app's own file first (move_other), so the followed app's record is read below whichever file it was in,
        // and restore_left finds each app's own record in its file
        if lock.is_some() {
            for p in crate::player::PLAYERS.iter().filter(|p| p.key != crate::player::active().key) {
                let Ok(t) = std::fs::read_to_string(vol_file_of(p)) else { continue };
                if let Some(other) = saved_player(&t).filter(|k| *k != p.key) { move_other(&crate::our_dir(), p, &t, other); }
            }
        }
        // no lock: another game process is at the file right now; it stays its job
        if let (Some(_), Ok(t)) = (&lock, std::fs::read_to_string(vol_file())) {
            if let Some(other) = saved_player(&t).filter(|k| *k != crate::player::active().key) {
                // written by a build that plays other apps (renzz00's fork, PR #17): that app was lowered, not this one,
                // whose volume is left alone (putting the record back here would only delete it); the record is moved
                if !move_other(&crate::our_dir(), crate::player::active(), &t, other) {
                    log(&format!("inject: {} says {other} was lowered by a build that plays other apps, and \
                                  vi_radio_{other}_volume.txt could not be written; {app} is not lowered until it can be (if \
                                  {other} plays silently, raise it in Windows' volume mixer)", crate::player::active().volume_file,
                                 app = crate::player::name()));
                }
            } else {
                let (v, m) = parse_saved(&t);
                s.saved = Some((v, m));
                log(&format!("inject: {app} volume was left lowered (the game ended without putting it back); putting back {v:.2}",
                             app = crate::player::name()));
                // take the file over (our pid): it stays until the volume is back
                let _ = std::fs::write(vol_file(), saved_line(v, m, false));
            }
        }
        // the other apps: one the station followed in an earlier game may have been left lowered then (restore_left)
        if lock.is_some() {
            for p in crate::player::PLAYERS.iter().filter(|p| p.key != crate::player::active().key) { unsafe { restore_left(p, false); } }
        }
        drop(lock);
        if s.saved.is_some() { s.restore_now(); }
        s
    }

    /// Lowered by us now.
    pub fn lowered(&self) -> bool { self.saved.is_some() }

    /// The station is about to follow another app (link.rs switch_to): the feed off and this app's volume back now; the
    /// state is then new, for the next app. Not put back (the app closed while lowered, a call failed, no lock): its
    /// record stays in its file and restore_parked tries again every 5 s while this game runs.
    pub fn leave(&mut self) {
        FEED.store(false, Ordering::SeqCst);
        COMP.store(1f32.to_bits(), Ordering::SeqCst);
        if self.saved.is_some() { self.restore_now(); }
        if self.saved.is_some() {
            PARKED.store(true, Ordering::SeqCst);
            log(&format!("inject: {app}'s volume could not be put back now; {} keeps it, tried again every 5 s",
                         crate::player::active().volume_file, app = crate::player::name()));
        }
        *self = SpotifyVolume::blank();
    }

    /// The station follows this app now (after switch_player): a record in its file is taken over, so the volume in it
    /// goes back when the station leaves the app (at once, if the station is not playing). Either this game's, from when
    /// the station last left it (restore_parked had not put it back yet), or one an ended game left (the app did not
    /// run at this game's start, restore_left); as new() does with the followed app's at start. Not another running
    /// game's, nor another app's (a fork's, moved by other_moved before anything is lowered).
    pub fn arrive(&mut self) {
        let _ops = vol_ops();
        // lowered early (lower_early): its record is this game's like a parked one, and from now on the followed app's
        let early = EARLY.swap(0, Ordering::SeqCst) == crate::player::index() + 1;
        // with the lock busy (another game process at the files) only an early record is read: it is this game's own, which
        // no other game writes, and without its volume kept nothing would put this app back (tidy_others skips the
        // followed app)
        let lock = FileLock::take();
        if lock.is_none() && !early { return; }
        let Ok(t) = std::fs::read_to_string(vol_file()) else { return };
        if saved_player(&t).is_some_and(|k| k != crate::player::active().key) { return; }
        let mine = saved_owner(&t) == Some(std::process::id());
        if !mine && (lock.is_none() || writer_running(&t, &vol_file())) { return; }
        let (v, m) = parse_saved(&t);
        self.saved = Some((v, m));
        if mine && early {
            self.written = saved_hand_back(&t);
            // the new capture is not live yet (lower() then feeds it): kept low meanwhile, not raised after tick()'s
            // usual 600 ms and lowered again; the station off for longer than this puts it back
            self.restore_due = Some(Instant::now() + EARLY_SETTLE);
            log(&format!("inject: {app} was lowered as soon as it was heard; its volume {v:.2} is kept to put back", app = crate::player::name()));
        } else if mine {
            self.written = saved_hand_back(&t);
            log(&format!("inject: {app} was still lowered from when the station last followed it; its volume {v:.2} is kept to put back",
                         app = crate::player::name()));
        } else {
            // ours from now on (our pid), until the volume is back
            self.written = false;
            let _ = std::fs::write(vol_file(), saved_line(v, m, false));
            log(&format!("inject: {app} volume was left lowered by an earlier game; {v:.2} is kept to put back", app = crate::player::name()));
        }
        // the app is low already, so lower() logs no change: tell diag.rs it is lowered (else its next line names this app
        // with the put-back of the one left)
        VOL_EVENT.store(1, Ordering::Relaxed);
    }

    /// Apps the station followed earlier in this game and could not put back when it left them (restore_parked), apps an
    /// ended game left lowered that had no audio session at this game's start, and devices other apps are still owed their
    /// volume on (restore_left): looked at every 5 s (restore_other).
    fn tidy_others(&mut self) {
        if crate::close::closing() || self.last_tidy.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) { return; }
        self.last_tidy = Some(Instant::now());
        let cur = crate::player::active().key;
        // the app lowered early is held low on purpose (lower_early): early_back or arrive decides
        let held = early().map(|i| crate::player::PLAYERS[i].key);
        let others: Vec<&crate::player::Player> = crate::player::PLAYERS.iter().copied()
            .filter(|p| p.key != cur && Some(p.key) != held && (vol_file_of(p).exists() || dev_file_of(p).exists())).collect();
        if others.is_empty() { PARKED.store(false, Ordering::SeqCst); return; }
        let _ops = vol_ops();
        let Some(_lock) = FileLock::take() else { return };
        for p in others { unsafe { restore_other(p); } }
        PARKED.store(still_parked(), Ordering::SeqCst);
    }

    /// Called every link tick: `on` = our station plays and the hook is in; `grace` = the player just left it and
    /// Spotify keeps playing (link.rs GRACE): stay lowered and keep the ring filled, so coming back is instant;
    /// `playing` = Spotify was playing at the last look (decides how long the volume ramp is waited out);
    /// `hand_back` = if the game exits now, Spotify goes on playing on the PC (else it is paused first, close.rs).
    pub fn tick(&mut self, on: bool, grace: bool, playing: bool, hand_back: bool) {
        self.hand_back = hand_back;
        self.tidy_others();
        let closing = crate::close::closing();
        if let Some((v, m)) = self.saved {
            // not while the game closes: close.rs may just have put the volume back and removed the file
            if self.written != hand_back && !closing {
                if let Some(_lock) = FileLock::take() {
                    if std::fs::write(vol_file(), saved_line(v, m, hand_back)).is_ok() { self.written = hand_back; }
                }
            }
        }
        if on {
            self.restore_due = None;
            // (re)lower every 2 s at most: Spotify makes its session when it starts playing, and a user may raise it
            if self.last_check.map(|t| t.elapsed() < Duration::from_secs(2)).unwrap_or(false) && FEED.load(Ordering::Relaxed) { return; }
            self.last_check = Some(Instant::now());
            unsafe { self.lower(playing); }
        } else if grace && self.saved.is_some() {
            self.restore_due = None; // no wave player of ours runs, the ring just keeps the latest audio
            // still lowered every 2 s at most, as while ours plays: with continuous_playback this lasts as long as the
            // player is away, and a new Spotify session (another device) or a raised mixer slider would be heard
            if self.last_check.map_or(true, |t| t.elapsed() >= Duration::from_secs(2)) {
                self.last_check = Some(Instant::now());
                unsafe { self.lower(playing); }
            }
        } else {
            if FEED.swap(false, Ordering::SeqCst) { log("inject: feeding off"); }
            if self.saved.is_some() {
                // after the link paused Spotify, so its full-volume tail is not heard (while the game closes, close.rs
                // has done it by then: this only finds it done and forgets the saved volume)
                let due = *self.restore_due.get_or_insert_with(|| Instant::now() + Duration::from_millis(600));
                if Instant::now() >= due { self.restore_now(); }
            } else if !closing && self.last_settle.map_or(true, |t| t.elapsed() >= Duration::from_secs(3)) {
                // a device Spotify was lowered on and that was gone when the volume went back may be there again
                self.last_settle = Some(Instant::now());
                if dev_file().exists() { unsafe { settle(); } }
            }
        }
    }

    unsafe fn lower(&mut self, playing: bool) {
        // one volume change at a time, and none down once the game is closing (close.rs puts it back on its own thread)
        let _ops = vol_ops();
        // LOWERING before the closing() check, and close.rs's hold() notes the close before it reads LOWERING: either
        // this sees the close and lowers nothing, or the close is held until close.rs's thread (waiting for VOL_OPS)
        // has put back what this lowers
        LOWERING.store(true, Ordering::SeqCst);
        struct Lowering;
        impl Drop for Lowering { fn drop(&mut self) { LOWERING.store(false, Ordering::SeqCst); } }
        let _lowering = Lowering;
        if crate::close::closing() { return; }
        let sess = spotify_outputs();
        if sess.is_empty() { return; }
        let seen: Vec<Seen> = sess.iter().map(|s| {
            let muted = s.v.GetMute().map(|b| b.as_bool()).ok();
            Seen { dev: &s.dev, active: s.active,
                vol: muted.and_then(|_| s.v.GetMasterVolume().ok()), muted: muted.unwrap_or(false) }
        }).collect();
        let todo = plan(&seen);
        keep(&sess, &todo);
        let mut changed = false;
        for ((s, now), act) in sess.iter().zip(&seen).zip(&todo) {
            let Some(cur) = now.vol else { continue };
            let muted = now.muted;
            if *act != Act::Lower { continue; }
            let needs = cur > V_LOW * 1.5 || muted; // muted (in the volume mixer) silences the capture too: unmute while we play
            // already low though we have not lowered it: left so on this device by an earlier game (or an older build)
            // (0 is the user's own setting, not ours)
            let stale = !needs && cur > 0.0 && self.saved.is_none();
            if !needs && !stale { continue; }
            // never lower without the recovery files: no lock now, try again at the next tick
            let Some(_lock) = FileLock::take() else { return };
            // nor over another app's record still in the volume file (it could not be moved at the start): moved now, or
            // not lowered
            if self.saved.is_none() && !other_moved(&crate::our_dir()) {
                if !WRITE_WARNED.swap(true, Ordering::Relaxed) {
                    log(&format!("inject: {} still holds another app's volume record, which could not be moved; {app} is \
                                  not lowered", crate::player::active().volume_file, app = crate::player::name()));
                }
                return;
            }
            let note = read_devices().and_then(|mut owed| {
                if note_device(&mut owed, &s.dev, cur, muted, self.saved.is_none()) { write_devices(&owed)?; }
                Ok(owed)
            });
            let owed = match note {
                Ok(o) => o,
                Err(e) => {
                    if !WRITE_WARNED.swap(true, Ordering::Relaxed) { log(&format!("inject: cannot write the device file ({e}); {app} is not lowered", app = crate::player::name())); }
                    return;
                }
            };
            if self.saved.is_none() {
                let (keep, m) = owed.iter().find(|o| o.dev == s.dev).map_or((cur, muted), |o| (o.vol, o.muted));
                // no file = nothing could put the volume back after the game exits: then do not lower at all
                if let Err(e) = std::fs::write(vol_file(), saved_line(keep, m, self.hand_back)) {
                    if !WRITE_WARNED.swap(true, Ordering::Relaxed) { log(&format!("inject: cannot write the volume file ({e}); {app} is not lowered", app = crate::player::name())); }
                    return;
                }
                self.written = self.hand_back;
                self.saved = Some((keep, m));
            } else if let Some((v, m)) = self.saved.filter(|_| !vol_file().exists()) {
                // the file is gone but the volume is up again (close.rs put it back at a close the game got
                // through, before this thread could): the same rule, never lowered without the file
                if std::fs::write(vol_file(), saved_line(v, m, self.hand_back)).is_err() { return; }
                self.written = self.hand_back;
            }
            if needs {
                if s.v.SetMasterVolume(V_LOW, std::ptr::null()).is_err() { continue; }
                changed = true;
                if muted { let _ = s.v.SetMute(false, std::ptr::null()); }
            }
        }
        // Spotify's sound has moved to another device: the one it left gets its volume back now (Windows keeps a volume
        // per device)
        let left: Vec<&Sess> = sess.iter().zip(&todo).filter(|(_, a)| **a == Act::Raise).map(|(s, _)| s).collect();
        if !left.is_empty() && self.saved.is_some() {
            if let Some(_lock) = FileLock::take() {
                let n = left.len();
                if put_back(left, self.saved.unwrap_or((1.0, false))) {
                    log(&format!("inject: {app} plays on another device now; volume back on the one it left ({n} sessions)", app = crate::player::name()));
                }
            }
        }
        if changed {
            let hold = if playing { HOLD } else { HOLD_PAUSED };
            HOLD_UNTIL.store((crate::beat::now_s() + hold.as_secs_f64()).to_bits(), Ordering::SeqCst);
            log(&format!("inject: {app} lowered to {V_LOW} (was {:.2}); its audio goes through the game", self.saved.map_or(1.0, |s| s.0),
                         app = crate::player::name()));
            VOL_EVENT.store(1, Ordering::Relaxed);
            VOL_GEN.fetch_add(1, Ordering::Relaxed);
        }
        COMP.store((1.0 / V_LOW).to_bits(), Ordering::SeqCst);
        if !FEED.swap(true, Ordering::SeqCst) { log("inject: feeding on"); }
    }

    fn restore_now(&mut self) {
        let _ops = vol_ops();
        FEED.store(false, Ordering::SeqCst);
        COMP.store(1f32.to_bits(), Ordering::SeqCst);
        let (v, muted) = self.saved.unwrap_or((1.0, false));
        let sess = unsafe { spotify_outputs() };
        let lock = FileLock::take();
        if lock.is_some() { unsafe { put_back_gone(&sess); } }
        // Spotify closed (or no session yet): Windows keeps the low volume for it. Or a call failed, or no lock. Either
        // way: keep the file and try again in 5 s
        if lock.is_none() || sess.is_empty() || !unsafe { put_back(&sess, (v, muted)) } {
            self.restore_due = Some(Instant::now() + Duration::from_secs(5));
            return;
        }
        self.saved = None;
        let _ = std::fs::remove_file(vol_file());
        let owed = read_devices().map_or(0, |o| o.len());
        drop(lock);
        self.restore_due = None;
        if owed > 0 { log(&format!("inject: {owed} device(s) {app} was lowered on are not there now; looked at again when {app} is on them",
                                     app = crate::player::name())); }
        log(&format!("inject: {app} volume back to {v:.2}{} ({} sessions)", if muted { ", muted" } else { "" }, sess.len(),
                     app = crate::player::name()));
        VOL_EVENT.store(2, Ordering::Relaxed);
        VOL_GEN.fetch_add(1, Ordering::Relaxed);
    }

    /// Link thread exit (unload): put the volume back now.
    pub fn shutdown(&mut self) {
        FEED.store(false, Ordering::SeqCst);
        if self.saved.is_some() { self.restore_now(); }
        unsafe { early_back(); }
    }
}

impl Drop for SpotifyVolume {
    /// A panic in the link thread (lib.rs log_panics) unwinds past link.rs's shutdown(): put the volume back here, or
    /// Spotify stays at -80 dB until the game window closes (close.rs) or the next game start. COM is still up on the
    /// thread then.
    /// A failed put-back (Spotify between sessions, an audio device change, the file lock busy) is normally tried
    /// again by the next link tick; none comes now, so it is tried here a few more times first.
    fn drop(&mut self) {
        if !std::thread::panicking() { return; }
        self.shutdown();
        for _ in 0..4 {
            if self.saved.is_none() { return; }
            std::thread::sleep(Duration::from_secs(1));
            self.restore_now();
        }
        if self.saved.is_some() { log(&format!("inject: {app} volume not put back; closing the game window or the next game start does it ({} has it)",
                                                crate::player::active().volume_file, app = crate::player::name())); }
    }
}

/// A named mutex (`Local\vi_radio_volume_file`) shared by every game process with this DLL, held around each read,
/// write and delete of the volume file (and the restore that goes with a delete), so no one sees a half-written file
/// or restores between another's check and write. Anything outside the game that handles the file (a launch script)
/// can take it too. None after 3 s or on an error: the caller skips the file step and tries again later (a timeout is
/// no ownership).
struct FileLock(windows_sys::Win32::Foundation::HANDLE);
impl FileLock {
    fn take() -> Option<FileLock> {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
        let name: Vec<u16> = "Local\\vi_radio_volume_file".encode_utf16().chain(Some(0)).collect();
        unsafe {
            let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if h.is_null() { return None; }
            match WaitForSingleObject(h, 3000) {
                WAIT_OBJECT_0 | WAIT_ABANDONED => Some(FileLock(h)),
                _ => { CloseHandle(h); None }
            }
        }
    }
}
impl Drop for FileLock {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::System::Threading::ReleaseMutex(self.0); windows_sys::Win32::Foundation::CloseHandle(self.0); }
    }
}

/// The volume file, vi_radio_spotify_volume.txt next to the DLL: one line, no line end,
/// "<volume>[ muted] pid=<game pid>[ handback]", fields separated by one space.
/// - It is there only while Spotify is lowered by us: written (the whole file, over any old one) just before Spotify's
///   audio sessions are first set to V_LOW, deleted right after they are put back. A file with no game running means
///   the game ended without putting the volume back.
/// - `<volume>`: what Spotify's session volume was (ISimpleAudioVolume master volume, 0 to 1), as Rust prints an f32:
///   the shortest decimal that reads back the same ("1", "0.42", "0.00016"), no exponent in this range. A reader takes
///   anything that is not a number from 0 to 1 as 1 (parse_saved).
/// - `muted`: Spotify was muted in the volume mixer before we unmuted it (the mute silences the capture): mute it again.
/// - `pid`: the game process that owns the file (decimal). A game leaves a file alone that another pid owns while it
///   closes; at its start it takes any file over (rewrites it with its own pid) and puts the volume back.
/// - `handback`: Spotify was playing before the station took it and pause_on_start = false: leave it playing. Without
///   it, Spotify is still playing for the station: pause it, or it is heard on the PC at its full volume.
/// To put the volume back (put_back): on every audio session of a Spotify.exe process, on every active output device,
/// where the master volume is still at most V_LOW * 1.5 set it to `<volume>`, and the mute if `muted` (a session the user
/// raised meanwhile is left alone); then delete the file. With no such session (Spotify closed)
/// nothing can be set: Windows keeps the low volume for Spotify's next session, so the file stays until then.
/// Files without a pid (older builds) are read too.
///
/// The device file, vi_radio_spotify_devices.txt beside it (dev_file): the output devices Spotify is lowered on, one per
/// line, "<volume>[ muted]<tab><Windows' endpoint id>". Windows keeps an app's volume per device, so one that is gone
/// when the volume goes back (a headset switched off, the sound moved to the TV) would stay at V_LOW for good. A device is
/// written down before it is lowered and struck off only once a Spotify session on it was set back (or found raised by
/// the user); the file is deleted with its last line. One that is gone gets its volume as well (put_back_gone), but stays
/// listed until it is seen there. Unlike the volume file it does not say that Spotify is lowered now.
/// Where a device has no line (a volume file of an older version), the volume file's values count for the sessions at V_LOW.
fn saved_line(v: f32, muted: bool, hand_back: bool) -> String {
    format!("{v}{} pid={}{}", if muted { " muted" } else { "" }, std::process::id(), if hand_back { " handback" } else { "" })
}
fn saved_hand_back(t: &str) -> bool { t.split_whitespace().any(|x| x == "handback") }
/// `player=<key>`: written by builds that play other apps (renzz00's fork, PR #17), never by this one; a file without it
/// is the file's own app's. Only a plain key counts (it names a file).
fn saved_player(t: &str) -> Option<&str> {
    t.split_whitespace().find_map(|x| x.strip_prefix("player="))
        .filter(|k| !k.is_empty() && k.len() <= 32 && k.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
}
/// Another app's record (saved_player) still in this app's volume file in `dir`: moved now (move_other). false = it is
/// still there.
fn other_moved(dir: &std::path::Path) -> bool {
    let Ok(t) = std::fs::read_to_string(dir.join(crate::player::active().volume_file)) else { return true };
    match saved_player(&t).filter(|k| *k != crate::player::active().key) {
        Some(other) => move_other(dir, crate::player::active(), &t, other),
        None => true,
    }
}
/// Another app's record `t`, found in app `from`'s volume file in `dir`, moved to the file of that app's own name
/// (vi_radio_<key>_volume.txt), which later versions put it back from. A record already there is older and stays: this
/// one may be a guess or the lowered volume itself (a build that finds the app still lowered cannot tell what it was).
/// false = it could not be written, and the record stays where it is.
fn move_other(dir: &std::path::Path, from: &crate::player::Player, t: &str, other: &str) -> bool {
    let file = from.volume_file;
    let name = format!("vi_radio_{other}_volume.txt");
    let had = dir.join(&name).is_file();
    if !had {
        // whole or not at all (as the device file): a part left by a full disk would pass for an earlier record next time
        let tmp = dir.join(format!("{name}.tmp"));
        // with the time it was last written (writer_running tells a reused pid by it), not the time of the move
        let when = std::fs::metadata(dir.join(file)).and_then(|m| m.modified()).ok();
        let written = std::fs::write(&tmp, t).map(|_| {
            if let Some(w) = when { let _ = std::fs::File::options().write(true).open(&tmp).and_then(|f| f.set_modified(w)); }
        });
        if written.and_then(|_| std::fs::rename(&tmp, dir.join(&name))).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return false;
        }
    }
    let _ = std::fs::remove_file(dir.join(file));
    log(&if had {
        format!("inject: {file} was written by a build that plays other apps and says it lowered {other}; {name} already \
                 holds an earlier record of {other}'s volume, which is kept; if {other} plays silently, raise it in Windows' \
                 volume mixer")
    } else {
        format!("inject: {file} was written by a build that plays other apps and says it lowered {other}: kept as {name}; \
                 if {other} plays silently, raise it in Windows' volume mixer")
    });
    true
}

/// The game process that wrote record `t` in `file` (saved_line's pid) still runs: its record, not one an ended game left.
/// A process that has the pid now but started after the record was last written is not its writer (the pid was reused).
fn writer_running(t: &str, file: &std::path::Path) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{GetProcessTimes, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE};
    let Some(pid) = saved_owner(t).filter(|&p| p != std::process::id()) else { return false };
    let Ok(written) = std::fs::metadata(file).and_then(|m| m.modified()) else { return false };
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() { return false; }
        let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut created, mut exited, mut kernel, mut user) = (z, z, z, z);
        let alive = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
        let times = GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user) != 0;
        CloseHandle(h);
        if !alive || !times { return false; }
        // FILETIME: 100 ns steps since 1601
        let t100 = ((created.dwHighDateTime as u64) << 32 | created.dwLowDateTime as u64).saturating_sub(116_444_736_000_000_000);
        std::time::UNIX_EPOCH + std::time::Duration::from_nanos(t100.saturating_mul(100)) <= written
    }
}

/// FileLock held; app `p`, not the one followed now (put_back_of leaves the followed app's kept controls alone), was left
/// lowered by an earlier game that followed it (`player` changed since, or a fork's record was moved to its file,
/// move_other). Its volume goes back if it has an audio session; else its files stay. Tried at the start of the link
/// thread (`retry` false: a failure is logged), then every 5 s while this game runs and once at its close (`retry` true,
/// restore_other: quiet until it works), so an app that did not run at the start gets its volume back once it plays.
unsafe fn restore_left(p: &crate::player::Player, retry: bool) {
    let lowered = vol_file_of(p).exists();
    if !lowered && !dev_file_of(p).exists() { return; }
    if lowered {
        let Ok(t) = std::fs::read_to_string(vol_file_of(p)) else { return };
        // another app's record that could not be moved (move_other): not this app's to put back
        if saved_player(&t).is_some_and(|k| k != p.key) { return; }
        // a game that runs now follows this app and has it lowered: its record, its job
        if writer_running(&t, &vol_file_of(p)) { return; }
        let sess = outputs_of(p);
        let (v, m) = parse_saved(&t);
        if !sess.is_empty() && put_back_of(p, &sess, (v, m)) {
            let _ = std::fs::remove_file(vol_file_of(p));
            log(&format!("inject: {} was left lowered by an earlier game; volume back to {v:.2}{} ({} sessions)", p.name,
                         if m { ", muted" } else { "" }, sess.len()));
        } else if !retry {
            log(&format!("inject: {} was left lowered by an earlier game and {}; tried again every 5 s while the game runs, \
                          and at the next game start (or raise it in Windows' volume mixer)", p.name,
                         if sess.is_empty() { "has no audio session now" } else { "a call failed" }));
        }
    } else {
        // only devices still owed (gone when its volume went back): those it is on now get their volume. (A game lowering
        // it now would have its volume file too: both are written under the FileLock held here)
        let Ok(owed) = read_devices_of(p) else { return };
        let sess = outputs_of(p);
        let back: Vec<&Sess> = sess.iter().filter(|s| owed.iter().any(|o| o.dev == s.dev)).collect();
        if !back.is_empty() && put_back_of(p, back, (1.0, false)) {
            log(&format!("inject: {} is on a device again that it was left lowered on; volume back there", p.name));
        }
    }
}
/// App `p`, not the one followed now, has a volume or device file (FileLock and VOL_OPS held; tidy_others,
/// restore_on_close): a record of this game (restore_parked), one an ended game left (restore_left; one that a game
/// running now is writing it skips), or only devices it is owed its volume on (restore_left).
unsafe fn restore_other(p: &crate::player::Player) {
    match std::fs::read_to_string(vol_file_of(p)) {
        Ok(t) if saved_owner(&t) == Some(std::process::id()) => restore_parked(p),
        Ok(_) => restore_left(p, true),
        // unreadable now: tried again in 5 s
        Err(_) if vol_file_of(p).exists() => {}
        Err(_) => restore_left(p, true),
    }
}
/// App `p`, which the station followed earlier in this game and left (link.rs switch_to) without its volume back (it had
/// closed while lowered, a call failed): its record is this game's. The volume goes back once it has an audio session
/// again (FileLock and VOL_OPS held; tidy_others, restore_on_close). Records of other games are restore_left's.
unsafe fn restore_parked(p: &crate::player::Player) {
    let Ok(t) = std::fs::read_to_string(vol_file_of(p)) else { return };
    if saved_owner(&t) != Some(std::process::id()) || saved_player(&t).is_some_and(|k| k != p.key) { return; }
    let sess = outputs_of(p);
    if sess.is_empty() { return; }
    let (v, m) = parse_saved(&t);
    if put_back_of(p, &sess, (v, m)) {
        let _ = std::fs::remove_file(vol_file_of(p));
        log(&format!("inject: {} volume back to {v:.2}{} ({} sessions; the station follows {} now)", p.name,
                     if m { ", muted" } else { "" }, sess.len(), crate::player::name()));
    }
}
fn saved_owner(t: &str) -> Option<u32> {
    t.split_whitespace().find_map(|x| x.strip_prefix("pid=")).and_then(|x| x.parse().ok())
}
fn parse_saved(t: &str) -> (f32, bool) {
    let mut it = t.split_whitespace();
    let v = it.next().and_then(|x| x.parse::<f32>().ok()).filter(|v| *v >= 0.0 && *v <= 1.0).unwrap_or(1.0);
    (v, it.next() == Some("muted"))
}

#[cfg(test)]
mod tests {
    use super::{parse_saved, saved_hand_back, saved_owner, saved_player};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use windows::Win32::Media::Audio::{ISimpleAudioVolume, ISimpleAudioVolume_Impl};

    #[test]
    fn overlap_episodes_are_logged() {
        use super::*;
        let reg = |wp: usize, h: f32, pk: f32| {
            let i = TICK_N.fetch_add(1, Ordering::Relaxed) as usize;
            if i < 2 { TICK_WP[i].store(wp, Ordering::Relaxed); TICK_H[i].store(h.to_bits(), Ordering::Relaxed); TICK_PK[i].store(pk.to_bits(), Ordering::Relaxed); }
        };
        unsafe {
            close_tick(100); reg(1, 2.67, 0.5);                    // one wave player
            close_tick(101); reg(1, 2.67, 0.01); reg(2, 2.16, 0.6); // the carrier's next song starts
            close_tick(102); reg(1, 2.67, 0.0); reg(2, 2.16, 0.7);
            close_tick(103); reg(2, 2.16, 0.7);                    // the new song alone
            close_tick(104); reg(2, 2.16, 0.7);
            let s = take_overlap().unwrap();
            assert!(s.starts_with("2 wave players of the station for 2 ticks (0.01 s): different songs, headroom +2.67 / +2.16 dB, the game's own peak 0.010 / 0.700; the second played on"), "{s}");
            // the outgoing song (1) got silence from the episode's second tick on (the first is only known after it)
            assert!(s.ends_with("; the outgoing one got silence in 1 of them"), "{s}");
            assert_eq!(MUTE_WP.load(Ordering::Relaxed), 0, "the new song alone: nobody silenced");
            assert_eq!(SOLO_WP.load(Ordering::Relaxed), 2);
            assert!(take_overlap().is_none());
            // the same song twice (another radio), then nothing of ours for a while
            close_tick(105); reg(2, 2.16, 0.7); reg(3, 2.16, 0.2);
            close_tick(106);
            close_tick(300);
            let s = take_overlap().unwrap();
            assert!(s.contains("for 1 ticks") && s.contains("the same song") && s.ends_with("none of ours after it"), "{s}");
            assert_eq!(SOLO_WP.load(Ordering::Relaxed), 0, "nothing of ours in between: no wave player from before");
            // the new song alone for one tick, then nothing of ours for a while: it still played on
            close_tick(400); reg(4, 1.0, 0.1); reg(5, -1.0, 0.3);
            close_tick(401); reg(5, -1.0, 0.3);
            close_tick(600);
            let s = take_overlap().unwrap();
            assert!(s.ends_with("the second played on"), "{s}");
            assert!(take_overlap().is_none());
        }
    }

    #[test]
    fn peak_gate_lets_loud_songs_through_and_holds_a_wrong_volume() {
        use super::{too_loud, V_LOW};
        let comp = 1.0 / V_LOW;
        // what the capture sees of a song peaking at `peak` (full scale = 1) while Spotify's session is at `vol`
        let packet = |peak: f32, vol: f32| vec![0.1 * vol, -peak * vol, 0.3 * vol, 0.2 * vol];
        assert!(!too_loud(&packet(1.0, V_LOW), comp), "a song at full scale");
        assert!(!too_loud(&packet(3.0, V_LOW), comp), "normalization off, equalizer up (#32): +9.5 dB peaks");
        assert!(!too_loud(&packet(7.9, V_LOW), comp), "up to +18 dB");
        assert!(too_loud(&packet(0.5, 0.01), comp), "Spotify raised to 1% in the mixer: +40 dB, even a quiet song");
        assert!(too_loud(&packet(1.0, 0.002), comp), "Windows still ramping down from full volume");
        assert!(too_loud(&packet(0.3, 1.0), comp), "Spotify back at full volume under the x10000 gain");
        assert!(!too_loud(&[0.0; 8], comp), "silence");
    }

    #[test]
    fn only_the_carriers_outgoing_song_is_silenced() {
        use super::outgoing;
        let (a, b) = (2.67f32.to_bits(), 2.16f32.to_bits());
        assert_eq!(outgoing(2, [1, 2], [a, b], 1, false), 1, "the next song started: the one from before goes quiet");
        assert_eq!(outgoing(2, [2, 1], [b, a], 1, false), 1, "whatever order they ran in");
        assert_eq!(outgoing(2, [1, 2], [a, a], 1, false), 0, "the same song: another radio of the station keeps ours");
        assert_eq!(outgoing(2, [1, 2], [a, b], 3, false), 0, "neither was playing before (tuned in to two at once)");
        assert_eq!(outgoing(2, [1, 2], [a, b], 0, false), 0, "nothing known from before");
        assert_eq!(outgoing(2, [1, 2], [a, b], 1, true), 0, "nothing of ours in between: not the tick before");
        assert_eq!(outgoing(3, [1, 2], [a, b], 1, false), 0, "three of ours: keep all");
        assert_eq!(outgoing(1, [1, 0], [a, 0], 1, false), 0, "one alone");
        assert_eq!(outgoing(2, [1, 1], [a, b], 1, false), 0, "one wave player twice");
        assert_eq!(outgoing(2, [1, 2], [f32::NAN.to_bits(), b], 1, false), 0, "not a headroom");
        assert_eq!(outgoing(2, [1, 2], [a, 99f32.to_bits()], 1, false), 0, "not a headroom");
    }

    #[test]
    fn only_the_device_spotify_plays_on_stays_low() {
        use super::{plan, Act::*, Seen, V_LOW};
        let s = |dev, active, vol| Seen { dev, active, vol: Some(vol), muted: false };
        // 2026-12-19: lowered on the headset, then the sound moved to the TV; the headset was left low for good
        assert_eq!(plan(&[s("headset", false, V_LOW), s("tv", true, 1.0)]), [Raise, Lower]);
        assert_eq!(plan(&[s("headset", false, 1.0), s("tv", true, V_LOW)]), [Leave, Lower], "and it stays up");
        assert_eq!(plan(&[s("headset", true, 1.0), s("tv", false, V_LOW)]), [Lower, Raise], "moved back");
        assert_eq!(plan(&[s("headset", true, 1.0)]), [Lower]);
        // paused: nothing says which device is next
        assert_eq!(plan(&[s("headset", false, 1.0), s("tv", false, V_LOW)]), [Leave, Lower]);
        assert_eq!(plan(&[s("headset", false, 1.0), s("tv", false, 0.6)]), [Lower, Lower]);
        // two sessions on one device: both go with the device
        assert_eq!(plan(&[s("tv", false, V_LOW), s("tv", true, 1.0)]), [Lower, Lower]);
        // muted on a low device: the mute silences the capture, so it still counts as not lowered
        let m = Seen { dev: "tv", active: false, vol: Some(V_LOW), muted: true };
        assert_eq!(plan(&[m]), [Lower]);
        assert_eq!(plan(&[]), []);
    }

    /// 2026-12-19 played again on two real output devices, with silent streams of this process standing in for Spotify.
    /// `cargo test --release --lib sound_moves_between_devices -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn sound_moves_between_devices() {
        use super::*;
        use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
        struct Stream(IAudioClient, IAudioRenderClient);
        impl Stream {
            unsafe fn open(dev: &IMMDevice) -> windows::core::Result<Stream> {
                let c: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
                let f = c.GetMixFormat()?;
                let r = c.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 10_000_000, 0, f, None);
                CoTaskMemFree(Some(f as *const _));
                r?;
                let rc = c.GetService()?;
                Ok(Stream(c, rc))
            }
            unsafe fn play(&self) {
                let n = self.0.GetBufferSize().unwrap() - self.0.GetCurrentPadding().unwrap();
                if n > 0 && self.1.GetBuffer(n).is_ok() { self.1.ReleaseBuffer(n, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32).unwrap(); }
                self.0.Start().unwrap();
            }
            unsafe fn stop(&self) { self.0.Stop().unwrap(); }
        }
        struct Back;
        impl Drop for Back {
            fn drop(&mut self) {
                unsafe { for s in spotify_outputs() { let _ = s.v.SetMasterVolume(1.0, std::ptr::null()); } }
                let _ = std::fs::remove_file(vol_file());
                let _ = std::fs::remove_file(dev_file()).or_else(|_| std::fs::remove_dir(dev_file()));
            }
        }
        let wait = |ms| std::thread::sleep(Duration::from_millis(ms));
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).unwrap();
            STAND_IN.store(std::process::id(), Ordering::SeqCst);
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let col = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE).unwrap();
            let mut got = Vec::new();
            for i in 0..col.GetCount().unwrap() {
                let d = col.Item(i).unwrap();
                if let Ok(s) = Stream::open(&d) { got.push((d.GetId().unwrap().to_string().unwrap(), s)); }
                if got.len() == 2 { break; }
            }
            assert_eq!(got.len(), 2, "needs two output devices");
            let _back = Back;
            let (a, b) = (got[0].0.clone(), got[1].0.clone());
            let vol = |d: &str| spotify_outputs().iter().find(|s| s.dev == d).map(|s| s.v.GetMasterVolume().unwrap());
            for s in spotify_outputs() { s.v.SetMasterVolume(1.0, std::ptr::null()).unwrap(); }
            let mut sv = SpotifyVolume::new();
            let low = Some(V_LOW);
            let owed = || read_devices().unwrap().into_iter().map(|o| o.dev).collect::<Vec<_>>();

            got[0].1.play(); wait(200);
            sv.tick(true, false, true, false);
            println!("a plays:        a {:?} b {:?} owed {}", vol(&a), vol(&b), owed().len());
            assert_eq!((vol(&a), vol(&b)), (low, Some(1.0)));
            assert_eq!(owed(), [a.clone()]);

            got[0].1.stop(); got[1].1.play(); wait(2100);
            sv.tick(true, false, true, false);
            println!("moved to b:     a {:?} b {:?} owed {}", vol(&a), vol(&b), owed().len());
            assert_eq!((vol(&a), vol(&b)), (Some(1.0), low), "the device it left is back at once");
            assert_eq!(owed(), [b.clone()]);

            // a goes while lowered (a headset switched off): an endpoint with no session of ours stands in for it
            let mut o = read_devices().unwrap();
            o.push(Owed { dev: "{gone}".into(), vol: 0.5, muted: false });
            write_devices(&o).unwrap();
            got[1].1.stop(); wait(200);
            sv.tick(false, false, false, false); wait(700); sv.tick(false, false, false, false);
            println!("station off:    a {:?} b {:?} owed {:?}", vol(&a), vol(&b), owed());
            assert_eq!((vol(&a), vol(&b)), (Some(1.0), Some(1.0)));
            assert!(!vol_file().exists(), "not lowered any more");
            assert_eq!(owed(), ["{gone}"], "still owed");
            sv.tick(false, false, false, false);
            assert_eq!(owed(), ["{gone}"], "still owed after looking for it");

            // it is there again, at the volume Windows kept for it (a's session plays its part)
            spotify_outputs().iter().find(|s| s.dev == a).unwrap().v.SetMasterVolume(V_LOW, std::ptr::null()).unwrap();
            write_devices(&[Owed { dev: a.clone(), vol: 0.5, muted: false }]).unwrap();
            wait(3100); sv.tick(false, false, false, false);
            println!("a is back:      a {:?} b {:?} owed {}", vol(&a), vol(&b), owed().len());
            assert_eq!(vol(&a), Some(0.5), "at the volume it had");
            assert!(!dev_file().exists());

            // left low with no note at all (an older build): lowered as usual, and up again after the station
            spotify_outputs().iter().find(|s| s.dev == a).unwrap().v.SetMasterVolume(V_LOW, std::ptr::null()).unwrap();
            got[0].1.play(); wait(200);
            sv.tick(true, false, true, false);
            assert!(vol_file().exists());
            got[0].1.stop(); sv.tick(false, false, false, false); wait(700); sv.tick(false, false, false, false);
            println!("stale, no note: a {:?}", vol(&a));
            assert_eq!(vol(&a), Some(1.0));

            // closed with the sound on b
            got[1].1.play(); wait(2100);
            sv.tick(true, false, true, true);
            assert_eq!(vol(&b), low);
            restore_on_close(true);
            println!("closed on b:    b {:?} owed {}", vol(&b), owed().len());
            assert_eq!(vol(&b), Some(1.0));
            assert!(!vol_file().exists() && !dev_file().exists());

            // closed with the station off and a device still owed: back too; one that is gone stays on the list
            let set = |d: &str, v| spotify_outputs().iter().find(|s| s.dev == d).unwrap().v.SetMasterVolume(v, std::ptr::null()).unwrap();
            set(&a, V_LOW);
            write_devices(&[Owed { dev: a.clone(), vol: 0.5, muted: false }, Owed { dev: "{gone}".into(), vol: 1.0, muted: false }]).unwrap();
            assert!(lowered(), "the close waits for it");
            restore_on_close(true);
            println!("closed, a owed: a {:?} owed {:?}", vol(&a), owed());
            assert_eq!((vol(&a), owed()), (Some(0.5), vec!["{gone}".to_string()]));
            write_devices(&[]).unwrap();

            // an older version's volume file and no device file: put back at the next start, everywhere it is low
            set(&a, V_LOW); set(&b, V_LOW);
            std::fs::write(vol_file(), "0.42").unwrap();
            let _next = SpotifyVolume::new();
            println!("older file:     a {:?} b {:?}", vol(&a), vol(&b));
            assert_eq!((vol(&a), vol(&b)), (Some(0.42), Some(0.42)));
            assert!(!vol_file().exists() && !dev_file().exists());

            // lowered on b, then b is gone when the volume goes back (no session listed): set all the same, still listed
            let mut sv = SpotifyVolume::new();
            sv.tick(true, false, true, true); // b still plays
            assert_eq!(vol(&b), low);
            put_back_gone(&[]);
            println!("b is gone:      b {:?} owed {}", vol(&b), owed().len());
            assert_eq!((vol(&b), owed()), (Some(0.42), vec![b.clone()]));
            restore_on_close(true);
            assert!(!vol_file().exists() && !dev_file().exists());

            // no list, no lowering: with the device file impossible to write, nothing is turned down
            set(&a, 1.0); set(&b, 1.0);
            std::fs::create_dir(dev_file()).unwrap();
            let mut sv = SpotifyVolume::new();
            sv.tick(true, false, true, false); // b still plays
            let v = (vol(&a), vol(&b));
            std::fs::remove_dir(dev_file()).unwrap();
            println!("no list:        a {:?} b {:?}", v.0, v.1);
            assert_eq!(v, (Some(1.0), Some(1.0)));
            assert!(!vol_file().exists());
        }
        STAND_IN.store(0, Ordering::SeqCst);
    }

    /// The process a_headset_switched_off starts to stand in for Spotify: silence on the device VI_DEVICE, opened again
    /// whenever it is there.
    #[test]
    #[ignore]
    fn silent_player() {
        use super::*;
        use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
        let Ok(id) = std::env::var("VI_DEVICE") else { return };
        let id = windows::core::HSTRING::from(id);
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).unwrap();
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let play = || -> windows::core::Result<()> {
                let c: IAudioClient = en.GetDevice(&id)?.Activate(CLSCTX_ALL, None)?;
                let f = c.GetMixFormat()?;
                let r = c.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 10_000_000, 0, f, None);
                CoTaskMemFree(Some(f as *const _));
                r?;
                let rc: IAudioRenderClient = c.GetService()?;
                c.Start()?;
                loop {
                    let n = c.GetBufferSize()? - c.GetCurrentPadding()?;
                    if n > 0 { rc.GetBuffer(n)?; rc.ReleaseBuffer(n, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?; }
                    std::thread::sleep(Duration::from_millis(100));
                }
            };
            loop { let _ = play(); std::thread::sleep(Duration::from_millis(300)); }
        }
    }

    /// By hand, with a headset to switch off and on again when it says so (VI_DEVICE = its endpoint id): lowered, the
    /// headset goes, the game closes, and only then the headset comes back.
    /// `cargo test --release --lib a_headset_switched_off -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn a_headset_switched_off_until_the_game_is_closed() {
        use super::*;
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        let Ok(id) = std::env::var("VI_DEVICE") else { println!("no VI_DEVICE; skipped"); return };
        struct Player(std::process::Child);
        impl Drop for Player { fn drop(&mut self) { let _ = self.0.kill(); STAND_IN.store(0, Ordering::SeqCst); } }
        let p = Player(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "inject::tests::silent_player"]).stdout(std::process::Stdio::null()).spawn().unwrap());
        STAND_IN.store(p.0.id(), Ordering::SeqCst);
        let t0 = Instant::now();
        let vol = || unsafe { spotify_outputs().iter().find(|s| s.dev == id && s.active).map(|s| s.v.GetMasterVolume().unwrap()) };
        let until = |there: bool, secs| { let t = Instant::now();
            while vol().is_some() != there { assert!(t.elapsed().as_secs() < secs, "timed out"); std::thread::sleep(Duration::from_millis(100)); } };
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).unwrap(); }
        until(true, 10);
        let _ = std::fs::remove_file(vol_file());
        let _ = std::fs::remove_file(dev_file());
        for s in unsafe { spotify_outputs() } { unsafe { s.v.SetMasterVolume(0.8, std::ptr::null()).unwrap(); } }
        let mut sv = SpotifyVolume::new();
        sv.tick(true, false, true, true);
        assert_eq!(vol(), Some(V_LOW));
        println!("{:5.1} s  lowered: switch the headset OFF", t0.elapsed().as_secs_f32());
        until(false, 1500);
        std::thread::sleep(Duration::from_millis(2100));
        sv.tick(true, false, true, true); // the station goes on
        restore_on_close(true);
        kept().clear();
        println!("{:5.1} s  gone, the game is closed: switch it ON", t0.elapsed().as_secs_f32());
        until(true, 300);
        println!("{:5.1} s  back: volume {:?}", t0.elapsed().as_secs_f32(), vol());
        let v = vol();
        let _ = std::fs::remove_file(vol_file());
        let _ = std::fs::remove_file(dev_file());
        assert_eq!(v, Some(0.8));
    }

    #[test]
    fn a_device_is_noted_with_the_volume_the_user_had() {
        use super::{note_device, Owed, V_LOW};
        let o = |vol, muted| vec![Owed { dev: "tv".into(), vol, muted }];
        let note = |mut owed: Vec<Owed>, cur, muted, first| { let c = note_device(&mut owed, "tv", cur, muted, first); (c, owed) };
        assert_eq!(note(vec![], 0.6, false, true), (true, o(0.6, false)));
        assert_eq!(note(vec![], V_LOW, false, true), (true, o(1.0, false)), "left low by an earlier game: nothing says what it was");
        assert_eq!(note(vec![], V_LOW, true, true), (true, o(1.0, true)));
        assert_eq!(note(vec![], 0.0, true, true), (true, o(0.0, true)), "a muted zero is the user's own volume");
        assert_eq!(note(o(0.5, false), 0.0, true, true), (true, o(0.0, true)));
        assert_eq!(note(o(0.5, false), 0.8, false, true), (true, o(0.8, false)), "raised by the user since");
        assert_eq!(note(o(0.5, false), V_LOW, false, true), (false, o(0.5, false)), "still low: the line knows");
        assert_eq!(note(o(0.5, false), 0.8, false, false), (false, o(0.5, false)), "raised while the station plays: lowered again");
    }

    #[test]
    fn a_device_that_is_gone_stays_owed() {
        use super::{device_lines, parse_devices, still_owed, Owed};
        let o = |d: &str, vol, muted| Owed { dev: d.into(), vol, muted };
        let owed = vec![o("{0.0.0.00000000}.{aa}", 1.0, false), o("{0.0.0.00000000}.{bb}", 0.42, true)];
        assert_eq!(device_lines(&owed), "1\t{0.0.0.00000000}.{aa}\n0.42 muted\t{0.0.0.00000000}.{bb}\n");
        assert_eq!(parse_devices(&device_lines(&owed)), owed);
        assert_eq!(parse_devices(&device_lines(&owed).replace('\n', "\r\n")), owed);
        assert_eq!(parse_devices("junk\n\n1\t\n"), []);
        // only the TV (bb) is there when the volume goes back: the headset (aa) is still owed
        assert_eq!(still_owed(&owed, &["{0.0.0.00000000}.{bb}"], &[]), owed[..1]);
        assert_eq!(still_owed(&owed, &[], &[]), owed);
        assert_eq!(still_owed(&owed, &["{0.0.0.00000000}.{bb}"], &["{0.0.0.00000000}.{bb}"]), owed, "one of its sessions failed");
        assert_eq!(still_owed(&owed[..1], &["{0.0.0.00000000}.{aa}"], &[]), []);
    }

    #[windows::core::implement(ISimpleAudioVolume)]
    struct TestVolume { vol: AtomicU32, muted: AtomicBool, fail: AtomicBool }
    impl ISimpleAudioVolume_Impl for TestVolume_Impl {
        fn SetMasterVolume(&self, v: f32, _: *const windows::core::GUID) -> windows::core::Result<()> {
            if self.fail.load(Ordering::SeqCst) { return Err(windows::core::Error::from_hresult(windows::core::HRESULT(0x80004005u32 as i32))); }
            self.vol.store(v.to_bits(), Ordering::SeqCst); Ok(())
        }
        fn GetMasterVolume(&self) -> windows::core::Result<f32> { Ok(f32::from_bits(self.vol.load(Ordering::SeqCst))) }
        fn SetMute(&self, m: windows::core::BOOL, _: *const windows::core::GUID) -> windows::core::Result<()> {
            self.muted.store(m.as_bool(), Ordering::SeqCst); Ok(())
        }
        fn GetMute(&self) -> windows::core::Result<windows::core::BOOL> { Ok(self.muted.load(Ordering::SeqCst).into()) }
    }

    #[test]
    fn recovery_failures_keep_the_journal_and_volume_control() {
        use super::*;
        let _ops = vol_ops();
        let _lock = FileLock::take().expect("volume file lock");
        let tmp = dev_file().with_extension("tmp");
        assert!(!dev_file().exists() && !tmp.exists(), "test output directory must have no recovery journal");
        struct Cleanup;
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(dev_file()).or_else(|_| std::fs::remove_dir(dev_file()));
                let _ = std::fs::remove_dir(dev_file().with_extension("tmp"));
                kept().clear();
            }
        }
        let _cleanup = Cleanup;
        let fake = windows::core::ComObject::new(TestVolume { vol: AtomicU32::new(V_LOW.to_bits()),
            muted: AtomicBool::new(false), fail: AtomicBool::new(true) });
        let sess = [Sess { dev: "headset".into(), active: false, v: fake.to_interface() }];
        let owed = vec![Owed { dev: "headset".into(), vol: 0.4, muted: true },
            Owed { dev: "speakers".into(), vol: 0.7, muted: false }];
        write_devices(&owed).unwrap();
        keep(&sess, &[Act::Lower]);
        keep(&sess, &[Act::Raise]);
        unsafe {
            assert!(!put_back(&sess, (0.9, false)));
            assert_eq!(kept().len(), 1, "failed restore must retain the headset control");
            fake.fail.store(false, Ordering::SeqCst);
            put_back_gone(&[]);
            assert_eq!(sess[0].v.GetMasterVolume().unwrap(), 0.4);
            assert!(sess[0].v.GetMute().unwrap().as_bool());
            assert!(kept().is_empty());

            // An unreadable journal: a device that is gone keeps its control for a later try (no volume is known for
            // it), one that is there gets the saved volume (never left at -80 dB), and the journal stays as it is.
            sess[0].v.SetMasterVolume(V_LOW, std::ptr::null()).unwrap();
            keep(&sess, &[Act::Lower]);
            std::fs::remove_file(dev_file()).unwrap();
            std::fs::create_dir(dev_file()).unwrap();
            put_back_gone(&[]);
            assert_eq!(sess[0].v.GetMasterVolume().unwrap(), V_LOW);
            assert_eq!(kept().len(), 1);
            assert!(put_back(&sess, (0.9, false)));
            assert_eq!(sess[0].v.GetMasterVolume().unwrap(), 0.9);
            assert!(kept().is_empty());
            assert!(dev_file().is_dir());
            std::fs::remove_dir(dev_file()).unwrap();
            write_devices(&owed).unwrap();

            // A failed journal replacement keeps both lines, including the absent speakers (the restore itself counts).
            sess[0].v.SetMasterVolume(V_LOW, std::ptr::null()).unwrap();
            std::fs::create_dir(&tmp).unwrap();
            assert!(put_back(&sess, (0.9, false)));
            assert_eq!(sess[0].v.GetMasterVolume().unwrap(), 0.4);
            assert_eq!(read_devices().unwrap(), owed);
            std::fs::remove_dir(&tmp).unwrap();
            assert!(put_back(&sess, (0.9, false)));
            assert_eq!(read_devices().unwrap(), owed[1..]);

            fake.vol.store(0.0f32.to_bits(), Ordering::SeqCst);
            assert!(put_back(&sess, (0.9, false)));
            assert_eq!(sess[0].v.GetMasterVolume().unwrap(), 0.0, "an unlisted zero must stay silent");
        }
    }

    #[test]
    fn saved_volume_legacy_and_muted() {
        assert_eq!(parse_saved("0.42\r\n"), (0.42, false));
        assert_eq!(parse_saved("0.00016"), (0.00016, false));
        assert_eq!(parse_saved("0 muted"), (0.0, true));
        assert_eq!(parse_saved("0.0001 muted"), (0.0001, true));
        assert_eq!(parse_saved("0.42 muted"), (0.42, true));
        for invalid in ["NaN", "inf", "-0.1", "1.1", ""] {
            assert_eq!(parse_saved(invalid), (1.0, false));
        }
        assert_eq!(parse_saved("0.42 pid=1234"), (0.42, false));
        assert_eq!(parse_saved("0 muted pid=1234\r\n"), (0.0, true));
        assert_eq!(saved_owner("0 muted pid=1234\r\n"), Some(1234));
        assert_eq!(saved_owner("0.42 pid=77"), Some(77));
        assert_eq!(saved_owner("0.42 muted"), None);
        assert_eq!(saved_owner("0.42 pid=x"), None);
        assert_eq!(parse_saved("0.42 muted pid=77 handback"), (0.42, true));
        assert_eq!(saved_owner("0.42 muted pid=77 handback"), Some(77));
        assert!(saved_hand_back("0.42 pid=77 handback\r\n"));
        assert!(!saved_hand_back("0.42 muted pid=77"));
        assert!(!saved_hand_back("0.42"));
    }
    #[test]
    fn saved_volume_of_another_app() {
        // this version never writes player=; renzz00's fork and PR #17 do, in Spotify's own file
        assert_eq!(saved_player("0.42 muted pid=77 handback"), None);
        assert_eq!(saved_player("1 pid=5 player=deezer"), Some("deezer"));
        assert_eq!(saved_player("0.5 muted pid=5 player=apple_music handback\r\n"), Some("apple_music"));
        assert_eq!(saved_player("1 pid=5 player=spotify"), Some("spotify")); // Spotify's own: read as before
        assert_eq!(parse_saved("0.5 muted pid=5 player=spotify handback"), (0.5, true));
        // only a plain key: it names a file
        for bad in ["1 player=", "1 player=../x", "1 player=Deezer", "1 player=dee.zer", "1 player=a\\b"] {
            assert_eq!(saved_player(bad), None, "{bad}");
        }
        assert_eq!(saved_player(&format!("1 player={}", "a".repeat(33))), None);
        assert_eq!(saved_player(&format!("1 player={}", "a".repeat(32))).map(str::len), Some(32));
    }
    #[test]
    fn a_record_of_a_game_still_running_is_left_to_it() {
        use super::writer_running;
        use std::process::{Command, Stdio};
        use std::time::Duration;
        let dir = std::env::temp_dir().join(format!("vi_radio_writer_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("vi_radio_deezer_volume.txt");
        let spawn = || Command::new("ping").args(["-n", "30", "127.0.0.1"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        // a game (a stand-in process) that wrote its record after it started and still runs: its record
        let mut game = spawn();
        std::thread::sleep(Duration::from_millis(50));
        let t = format!("0.5 pid={}", game.id());
        std::fs::write(&f, &t).unwrap();
        assert!(writer_running(&t, &f));
        // no pid (an older build), or our own: not another running game's
        assert!(!writer_running("0.5", &f));
        assert!(!writer_running(&format!("0.5 pid={}", std::process::id()), &f));
        // a process that started after the record was written has its pid now: not its writer
        std::thread::sleep(Duration::from_millis(50));
        let mut later = spawn();
        assert!(!writer_running(&format!("0.5 pid={}", later.id()), &f));
        // the game has ended: a record it left
        game.kill().unwrap();
        game.wait().unwrap();
        assert!(!writer_running(&t, &f));
        let _ = later.kill();
        let _ = later.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn another_apps_record_is_moved_to_its_own_file() {
        use super::{move_other, other_moved};
        let dir = std::env::temp_dir().join(format!("vi_radio_move_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let spotify = dir.join("vi_radio_spotify_volume.txt");
        let deezer = dir.join("vi_radio_deezer_volume.txt");
        let read = |p: &std::path::Path| std::fs::read_to_string(p).unwrap();
        // no file, or Spotify's own record: nothing to move
        assert!(other_moved(&dir));
        std::fs::write(&spotify, "0.5 muted pid=5 handback").unwrap();
        assert!(other_moved(&dir));
        assert_eq!(read(&spotify), "0.5 muted pid=5 handback");
        // another app's: moved to its own file, Spotify's file gone; the time it was written goes with it (writer_running)
        std::fs::write(&spotify, "0.7 pid=5 player=deezer").unwrap();
        let then = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&spotify).unwrap().set_modified(then).unwrap();
        assert!(other_moved(&dir));
        assert_eq!(read(&deezer), "0.7 pid=5 player=deezer");
        assert!(!spotify.exists());
        let moved = std::fs::metadata(&deezer).unwrap().modified().unwrap();
        assert!(moved.duration_since(then).unwrap_or_else(|e| e.duration()) < std::time::Duration::from_secs(1));
        // an earlier record there is kept
        std::fs::write(&spotify, "1 pid=6 player=deezer").unwrap();
        assert!(move_other(&dir, &crate::player::SPOTIFY, "1 pid=6 player=deezer", "deezer"));
        assert_eq!(read(&deezer), "0.7 pid=5 player=deezer");
        assert!(!spotify.exists());
        // its own file cannot be written (a folder of that name): the record stays where it is
        std::fs::create_dir(dir.join("vi_radio_apple_music_volume.txt")).unwrap();
        std::fs::write(&spotify, "0.3 pid=7 player=apple_music").unwrap();
        assert!(!other_moved(&dir));
        assert_eq!(read(&spotify), "0.3 pid=7 player=apple_music");
        assert!(!dir.join("vi_radio_apple_music_volume.txt.tmp").exists(), "no part left to pass for a record");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A session as lower() finds it (`vol` None = it could not be read), and what to do with it.
struct Seen<'a> { dev: &'a str, active: bool, vol: Option<f32>, muted: bool }
#[derive(Clone, Copy, Debug, PartialEq)]
enum Act { Lower, Raise, Leave }

/// Only the device Spotify plays on has to be low. While it plays: that one down, any other it was lowered on back up.
/// Paused, nothing says which is next: if one is low already leave all as they are, else lower all.
fn plan(seen: &[Seen]) -> Vec<Act> {
    let low = |s: &Seen| s.vol.map_or(false, |v| v <= V_LOW * 1.5) && !s.muted;
    let playing = seen.iter().any(|s| s.active);
    let any_low = seen.iter().any(low);
    seen.iter().map(|s| {
        if playing {
            if seen.iter().any(|o| o.active && o.dev == s.dev) { Act::Lower }
            else if low(s) { Act::Raise }
            else { Act::Leave }
        } else if low(s) || !any_low { Act::Lower } else { Act::Leave }
    }).collect()
}

/// A device Spotify was lowered on, and what its volume there was (a line of the device file, see saved_line).
#[derive(Clone, Debug, PartialEq)]
struct Owed { dev: String, vol: f32, muted: bool }
fn dev_file() -> std::path::PathBuf { dev_file_of(crate::player::active()) }
fn dev_file_of(p: &crate::player::Player) -> std::path::PathBuf { crate::our_dir().join(p.devices_file) }
fn parse_devices(t: &str) -> Vec<Owed> {
    t.lines().filter_map(|l| {
        let (v, dev) = l.split_once('\t')?;
        let dev = dev.trim();
        if dev.is_empty() { return None; }
        let (vol, muted) = parse_saved(v);
        Some(Owed { dev: dev.into(), vol, muted })
    }).collect()
}
fn device_lines(owed: &[Owed]) -> String {
    owed.iter().map(|o| format!("{}{}\t{}\n", o.vol, if o.muted { " muted" } else { "" }, o.dev)).collect()
}
/// Both with the FileLock held. No file = no device; one that cannot be read is an error, so its lines are not lost.
fn read_devices() -> std::io::Result<Vec<Owed>> { read_devices_of(crate::player::active()) }
fn read_devices_of(p: &crate::player::Player) -> std::io::Result<Vec<Owed>> {
    match std::fs::read(dev_file_of(p)) {
        Ok(b) => Ok(parse_devices(&String::from_utf8_lossy(&b))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}
fn write_devices(owed: &[Owed]) -> std::io::Result<()> { write_devices_of(crate::player::active(), owed) }
fn write_devices_of(p: &crate::player::Player, owed: &[Owed]) -> std::io::Result<()> {
    let file = dev_file_of(p);
    if owed.is_empty() {
        return match std::fs::remove_file(&file) { Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e), _ => Ok(()) };
    }
    // Never truncate the live journal: a failed write must not erase devices still lowered on other outputs.
    use std::io::Write;
    let tmp = file.with_extension("tmp");
    let result = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(device_lines(owed).as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &file)
    })();
    if result.is_err() { let _ = std::fs::remove_file(&tmp); }
    result
}

/// Device `dev` is about to be lowered (or is already low, left so by an earlier game): its line. One it has stays while
/// the station plays; at the `first` lowering a volume that is up is the user's newer one and replaces it. A low one says
/// nothing: without a line it counts as 1. True = `owed` changed.
fn note_device(owed: &mut Vec<Owed>, dev: &str, cur: f32, muted: bool, first: bool) -> bool {
    let up = cur == 0.0 || cur > V_LOW * 1.5;
    match owed.iter_mut().find(|o| o.dev == dev) {
        Some(o) if first && up && (o.vol, o.muted) != (cur, muted) => { o.vol = cur; o.muted = muted; true }
        Some(_) => false,
        None => { owed.push(Owed { dev: dev.into(), vol: if up { cur } else { 1.0 }, muted }); true }
    }
}

/// What is still owed once the sessions of `done` are back: only devices Spotify has a session on can be struck off.
fn still_owed(owed: &[Owed], done: &[&str], failed: &[&str]) -> Vec<Owed> {
    owed.iter().filter(|o| !done.contains(&o.dev.as_str()) || failed.contains(&o.dev.as_str())).cloned().collect()
}

/// Put Spotify's sessions back (FileLock held): on those still at our low level the volume their device had, and the mute
/// it had. A device not in the device file gets `saved`, but only while it is at our low level (an older version's file, or
/// a session we never touched). The devices done are struck off the device file. False if a call failed (then the caller
/// keeps the volume file and tries again).
unsafe fn put_back<'a>(sess: impl IntoIterator<Item = &'a Sess>, saved: (f32, bool)) -> bool {
    put_back_of(crate::player::active(), sess, saved)
}
unsafe fn put_back_of<'a>(p: &crate::player::Player, sess: impl IntoIterator<Item = &'a Sess>, saved: (f32, bool)) -> bool {
    let owed = read_devices_of(p).unwrap_or_default(); // unreadable: `saved` for all, and the file stays as it is
    let (mut done, mut failed): (Vec<&str>, Vec<&str>) = (Vec::new(), Vec::new());
    for s in sess {
        let line = owed.iter().find(|o| o.dev == s.dev);
        let (v, muted) = line.map_or(saved, |o| (o.vol, o.muted));
        let set = || -> windows::core::Result<()> {
            let cur = s.v.GetMasterVolume()?;
            // An unlisted zero is the user's silence, not a session we lowered (including legacy recovery).
            if cur == 0.0 && line.is_none() { return Ok(()); }
            let low = cur <= V_LOW * 1.5;
            if muted && (low || line.is_some()) { s.v.SetMute(true, std::ptr::null())?; }
            if low { s.v.SetMasterVolume(v, std::ptr::null())?; }
            Ok(())
        };
        if set().is_ok() { done.push(&s.dev); } else { failed.push(&s.dev); }
    }
    if !owed.is_empty() {
        let left = still_owed(&owed, &done, &failed);
        if left.len() != owed.len() { let _ = write_devices_of(p, &left); }
    }
    // the kept controls are the followed app's (another app put back mid-game must not drop them)
    if p.key == crate::player::active().key {
        kept().retain(|k| !done.contains(&k.dev.as_str()) || failed.contains(&k.dev.as_str()));
    }
    failed.is_empty()
}

/// The volume controls of the sessions lower() turned down, kept while they are down. When a device goes (a headset
/// switched off) Windows lists its sessions no more, but a control taken before still works: what is set through it is
/// what the session, or Spotify's next one there, has when the device is back (measured 2026-12-21 with a Bluetooth
/// headset, Windows 10; nothing has to run then).
struct Kept { dev: String, v: ISimpleAudioVolume }
// SAFETY: the threads that use it (link.rs, close.rs) are both in the process's multithreaded apartment.
unsafe impl Send for Kept {}
static KEPT: std::sync::Mutex<Vec<Kept>> = std::sync::Mutex::new(Vec::new());
fn kept() -> std::sync::MutexGuard<'static, Vec<Kept>> { KEPT.lock().unwrap_or_else(|p| p.into_inner()) }

/// Before lowering: the controls of the devices that are there are taken anew, those of a device that is gone stay.
fn keep(sess: &[Sess], todo: &[Act]) {
    let mut k = kept();
    // A device being raised keeps its old control until put_back actually succeeds.
    k.retain(|o| !sess.iter().zip(todo).any(|(s, a)| s.dev == o.dev && *a == Act::Lower));
    k.extend(sess.iter().zip(todo).filter(|(_, a)| **a == Act::Lower).map(|(s, _)| Kept { dev: s.dev.clone(), v: s.v.clone() }));
}

/// The listed devices Spotify has no session on now (`sess`: those it has) get their volume and mute through the kept
/// controls (FileLock held). They stay in the device file until a session there is seen with its volume back.
unsafe fn put_back_gone(sess: &[Sess]) {
    let Ok(owed) = read_devices() else { return };
    let mut n = 0;
    kept().retain(|k| {
        if sess.iter().any(|s| s.dev == k.dev) { return true; }
        let Some(o) = owed.iter().find(|o| o.dev == k.dev) else { return false };
        let set = || -> windows::core::Result<bool> {
            if k.v.GetMasterVolume()? > V_LOW * 1.5 { return Ok(false); }
            if o.muted { k.v.SetMute(true, std::ptr::null())?; }
            k.v.SetMasterVolume(o.vol, std::ptr::null())?;
            Ok(true)
        };
        match set() {
            Ok(done) => { n += done as u32; false }
            Err(e) => {
                if !GONE_WARNED.swap(true, Ordering::Relaxed) { log(&format!("inject: {app}'s volume on a device that is gone could not be set ({e}); tried again later", app = crate::player::name())); }
                true
            }
        }
    });
    if n > 0 { log(&format!("inject: volume back on a device that is gone ({n} sessions); it counts once the device is there again")); }
}

/// Spotify is not lowered now, but the device file still has devices from before: those it is on again get their volume.
unsafe fn settle() {
    let _ops = vol_ops();
    let Some(_lock) = FileLock::take() else { return };
    if vol_file().exists() { return; } // lowered (another game process): its job
    settle_locked();
}
/// The same with VOL_OPS and the FileLock held and no volume file there (settle, restore_on_close).
unsafe fn settle_locked() {
    let Ok(owed) = read_devices() else { return };
    if owed.is_empty() { return; }
    let sess = spotify_outputs();
    put_back_gone(&sess);
    let back: Vec<&Sess> = sess.iter().filter(|s| owed.iter().any(|o| o.dev == s.dev)).collect();
    if back.is_empty() { return; }
    if put_back(back, (1.0, false)) {
        log(&format!("inject: {app} is on a device again that it was left lowered on; volume back there ({} still owed)", read_devices().map_or(0, |o| o.len()),
                     app = crate::player::name()));
    }
}

// ---- player = auto: the app about to take the station, lowered as soon as it is heard (link.rs) ----
//
// The station switches to another app only once that app has played, heard on this PC, for player.rs CONFIRM (a blip
// must not take the station), and the switch then waits out the app left's last sound (PAUSE_TAIL): about two seconds in
// which the new app is heard on the PC at its full volume over the station. While the station plays, the app about to
// take it (player.rs Picker::pending) is lowered as soon as it is heard instead: its first second is then not heard,
// the two apps never together. Its record and device file are written first, as lower() does (a crash leaves them to
// restore_left), and the files are this game's like a parked app's: arrive() takes them over when the station switches
// to it, early_back puts the volume back when it does not, restore_on_close at a close meanwhile.

/// The app lowered early (index into PLAYERS, plus 1; 0 = none). Set by lower_early on the link thread, cleared by
/// early_back and arrive(); tidy_others leaves its record alone meanwhile.
static EARLY: AtomicUsize = AtomicUsize::new(0);
pub(crate) fn early() -> Option<usize> { EARLY.load(Ordering::SeqCst).checked_sub(1) }
/// How long a switched-to app lowered early stays low while the station waits for its capture (arrive).
const EARLY_SETTLE: Duration = Duration::from_secs(2);

/// Link thread, player = auto, the followed app lowered for our station: app `i`, another one, is heard and about to take
/// the station. Lowered now on the device it plays on (plan); true = lowered. Not if another app is lowered early (that
/// one goes back first: early_back), it has a record already (another game's, or an earlier one's: left to its own code),
/// nothing of it is up, no lock, a write failed, or the game is closing. FEED, COMP, the kept controls and the followed
/// app's saved volume are not touched.
pub(crate) unsafe fn lower_early(i: usize) -> bool {
    let p = crate::player::PLAYERS[i];
    if p.key == crate::player::active().key || early().is_some() { return false; }
    let _ops = vol_ops();
    // as in lower(): LOWERING before the closing() check, so a close either stops this or waits until it is put back
    LOWERING.store(true, Ordering::SeqCst);
    struct Lowering;
    impl Drop for Lowering { fn drop(&mut self) { LOWERING.store(false, Ordering::SeqCst); } }
    let _lowering = Lowering;
    if crate::close::closing() { return false; }
    let Some(_lock) = FileLock::take() else { return false };
    if vol_file_of(p).exists() || dev_file_of(p).exists() { return false; }
    let sess = outputs_of(p);
    let seen: Vec<Seen> = sess.iter().map(|s| {
        let muted = s.v.GetMute().map(|b| b.as_bool()).ok();
        Seen { dev: &s.dev, active: s.active, vol: muted.and_then(|_| s.v.GetMasterVolume().ok()), muted: muted.unwrap_or(false) }
    }).collect();
    let todo = plan(&seen);
    // up and not muted (a muted one is not heard; a low one is not ours to note): what is lowered, and its volume first
    let down: Vec<(&Sess, f32)> = sess.iter().zip(&seen).zip(&todo)
        .filter_map(|((s, now), act)| now.vol.filter(|&v| *act == Act::Lower && v > V_LOW * 1.5 && !now.muted).map(|v| (s, v)))
        .collect();
    let Some(&(_, v)) = down.first() else { return false };
    let mut owed = Vec::new();
    for (s, cur) in &down { note_device(&mut owed, &s.dev, *cur, false, true); }
    // never lowered without both files; the device file first (as lower() writes it before the volume file)
    if write_devices_of(p, &owed).is_err() { return false; }
    // handback: the player started it on the PC, so a game ending before the switch leaves it playing
    if std::fs::write(vol_file_of(p), saved_line(v, false, true)).is_err() { let _ = write_devices_of(p, &[]); return false; }
    EARLY.store(i + 1, Ordering::SeqCst);
    let n = down.iter().filter(|(s, _)| s.v.SetMasterVolume(V_LOW, std::ptr::null()).is_ok()).count();
    log(&format!("inject: {} heard starting while the station plays {}: lowered to {V_LOW} at once (was {v:.2}, {n} sessions), \
                  before the station switches to it", p.name, crate::player::name()));
    true
}

/// Link thread: the app lowered early did not take the station (it stopped, the followed app won back, another app took
/// it, our station went off): its volume back now (restore_parked). If that cannot be done now (it has no audio session,
/// a call failed, no lock), its record stays this game's like a parked app's: tidy_others tries again every 5 s, the
/// close too.
pub(crate) unsafe fn early_back() {
    let Some(i) = early() else { return };
    let p = crate::player::PLAYERS[i];
    let _ops = vol_ops();
    EARLY.store(0, Ordering::SeqCst);
    if p.key == crate::player::active().key { return; } // the station follows it now: arrive's
    if let Some(_lock) = FileLock::take() { restore_parked(p); }
    if vol_file_of(p).exists() {
        PARKED.store(true, Ordering::SeqCst);
        log(&format!("inject: {} did not take the station and its volume could not be put back now; tried again every 5 s", p.name));
    }
}

// ---- the game is closing (close.rs): Spotify's volume back before the process ends ----
//
// A game exit runs none of our code: the runtime ends the process (TerminateProcess; an ExitProcess would end our
// threads first), and Windows keeps the per-app volume, so Spotify would stay at -80 dB until the next game start.
// close.rs notices the game window being closed, before the runtime does, and calls restore_on_close on its own thread.
// What that cannot cover is left to the volume file (saved_line).

static WRITE_WARNED: AtomicBool = AtomicBool::new(false);
static GONE_WARNED: AtomicBool = AtomicBool::new(false);

/// Lowering, each put-back and the restore at a close, one at a time (the link thread and close.rs's thread).
static VOL_OPS: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn vol_ops() -> std::sync::MutexGuard<'static, ()> { VOL_OPS.lock().unwrap_or_else(|p| p.into_inner()) }

/// Spotify is lowered by us as far as the volume file says, or a device is still owed its volume (close.rs's hold: is
/// there anything to wait for).
pub(crate) fn lowered() -> bool {
    vol_file().exists() || dev_file().exists() || PARKED.load(Ordering::SeqCst) || early().is_some()
}
/// An app the station left in this game still has its record in its file (restore_parked has not put it back): a close
/// is held for it too (lowered()). Set by leave(), looked at again by tidy_others.
static PARKED: AtomicBool = AtomicBool::new(false);
/// Another app's record in its file is this game's (left without its volume back).
fn still_parked() -> bool {
    let cur = crate::player::active().key;
    crate::player::PLAYERS.iter().any(|p| p.key != cur
        && std::fs::read_to_string(vol_file_of(p)).is_ok_and(|t| saved_owner(&t) == Some(std::process::id())))
}
/// SpotifyVolume::lower is running (it may be about to write the volume file and lower Spotify).
static LOWERING: AtomicBool = AtomicBool::new(false);
pub(crate) fn lowering() -> bool { LOWERING.load(Ordering::SeqCst) }

/// How long a closing game waits for Spotify's pause before it puts the volume back anyway (it takes a few milliseconds):
/// a Spotify left at -80 dB is worse than one heard for a moment. First: the close is held back meanwhile (close.rs).
/// Second: it is not (the window went without a message), and the process may have under 0.1 s left.
const PAUSE_HELD: Duration = Duration::from_millis(500);
const PAUSE_UNHELD: Duration = Duration::from_millis(40);
/// Spotify is still heard for about 0.35 s after it was paused (measured on its audio session, 2026-12-19).
pub(crate) const PAUSE_TAIL: Duration = Duration::from_millis(450);

/// close.rs's thread (COM is up on it), the game window is being closed: if the volume file is there and ours, Spotify
/// is lowered: put it back now. Spotify still playing for the station (no "handback" in the file) is paused first and,
/// with the close held back (`held`), its last sound waited for, or it would be heard on the PC at its full volume.
/// True = that pause did not get through in time. The link thread finds the volume back (SpotifyVolume::tick) and forgets
/// the saved one; while close::closing() it lowers nothing.
pub(crate) fn restore_on_close(held: bool) -> bool {
    let _ops = vol_ops();
    let Some(lock) = FileLock::take() else { return false };
    // apps the station left earlier in this game without their volume back, ones an ended game left lowered, or ones still
    // owed it on a device (restore_other); nothing to do without files
    for p in crate::player::PLAYERS.iter().filter(|p| p.key != crate::player::active().key) {
        if vol_file_of(p).exists() || dev_file_of(p).exists() { unsafe { restore_other(p); } }
    }
    let Ok(t) = std::fs::read_to_string(vol_file()) else {
        // not lowered now: only devices still owed their volume, on those Spotify is on
        if !vol_file().exists() { unsafe { settle_locked(); } }
        return false;
    };
    if saved_owner(&t).is_some_and(|o| o != std::process::id()) { return false; } // another game's, see saved_line
    let t0 = Instant::now();
    let hand_back = saved_hand_back(&t);
    let limit = if held { PAUSE_HELD } else { PAUSE_UNHELD };
    // handed back playing: one that pause_in_menus paused for the game's pause menu plays again (link.rs MENU_PAUSED)
    let pause = if hand_back { if crate::link::menu_paused() { press_spotify(limit, true); } Some(false) } else { pause_playing_spotify(limit) };
    // also when it was not playing: the link thread, which sees closing() too, may have paused it just before
    if held && !hand_back && pause.is_some() { std::thread::sleep(PAUSE_TAIL); }
    FEED.store(false, Ordering::SeqCst);
    COMP.store(1f32.to_bits(), Ordering::SeqCst);
    let (v, muted) = parse_saved(&t);
    let sess = unsafe { spotify_outputs() };
    unsafe { put_back_gone(&sess); }
    let ok = !sess.is_empty() && unsafe { put_back(&sess, (v, muted)) };
    if ok { let _ = std::fs::remove_file(vol_file()); }
    drop(lock);
    let ms = t0.elapsed().as_millis();
    if ok {
        log(&format!("close: the game window is closing with {app} lowered; volume back to {v:.2}{} ({} sessions, {ms} ms)",
            if muted { ", muted" } else { "" }, sess.len(), app = crate::player::name()));
    } else {
        log(&format!("close: the game window is closing with {app} lowered, and its volume could not be put back ({}); \
                      {} stays for the next game start",
            if sess.is_empty() { format!("{} has no audio session", crate::player::name()) } else { "a call failed".to_string() },
            crate::player::active().volume_file, app = crate::player::name()));
    }
    pause.is_none()
}

/// The game is closing (close.rs's thread): pause Spotify if it is playing (the media session, as link.rs does), waiting
/// `limit` at most in all. Some(true) = paused, Some(false) = it was not playing (or refused), None = no answer in time,
/// or a call failed.
pub(crate) fn pause_playing_spotify(limit: Duration) -> Option<bool> { press_spotify(limit, false) }

/// pause_playing_spotify, or with `play` the other way round: play Spotify if it is paused. Some(true) = done.
fn press_spotify(limit: Duration, play: bool) -> Option<bool> {
    use windows::Media::Control::{GlobalSystemMediaTransportControlsSessionManager as Manager,
                                  GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status};
    let t0 = Instant::now();
    // the operation's status: 0 = still running (Started)
    let done = |status: &dyn Fn() -> windows::core::Result<i32>| -> bool {
        while status().map_or(false, |s| s == 0) {
            if t0.elapsed() > limit { return false; }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    };
    let r = (|| -> windows::core::Result<Option<bool>> {
        let op = Manager::RequestAsync()?;
        if !done(&|| op.Status().map(|s| s.0)) { return Ok(None); }
        let sessions = op.GetResults()?.GetSessions()?;
        for i in 0..sessions.Size()? {
            let s = sessions.GetAt(i)?;
            if !s.SourceAppUserModelId().map(|id| crate::player::active().is_session(&id.to_string())).unwrap_or(false) { continue; }
            if (s.GetPlaybackInfo()?.PlaybackStatus()? == Status::Playing) == play { return Ok(Some(false)); }
            // a browser whose media controls show another tab: pausing would pause that tab, its music plays on
            if !crate::link::control_ok() {
                log(&format!("close: {app}'s media controls may not be its music tab's; not {}", if play { "played" } else { "paused" },
                             app = crate::player::name()));
                return Ok(Some(false));
            }
            let op = if play { s.TryPlayAsync()? } else { s.TryPauseAsync()? };
            if !done(&|| op.Status().map(|s| s.0)) { return Ok(None); }
            return op.GetResults().map(Some);
        }
        Ok(Some(false))
    })();
    match r {
        Ok(Some(done)) => {
            if done && play { log(&format!("close: {app} was paused for the game's pause menu; playing again, handed back ({} ms)",
                                           t0.elapsed().as_millis(), app = crate::player::name())); }
            else if done { log(&format!("close: {app} was still playing for the station; paused ({} ms)", t0.elapsed().as_millis(),
                                        app = crate::player::name())); }
            Some(done)
        }
        Ok(None) => { log(&format!("close: {app} did not answer within {} ms; not {}", limit.as_millis(), if play { "played" } else { "paused" },
                                   app = crate::player::name())); None }
        Err(e) => { log(&format!("close: {} {app} failed: {e}", if play { "playing" } else { "pausing" }, app = crate::player::name())); None }
    }
}
