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
//! until restored, so a crash leaves it to the next start to put back.
use crate::game::*;
use crate::log;
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::*;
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
const TARGET_Q: u32 = 8640;              // ~180 ms jitter cushion at 48 kHz (absorbs 20 FPS city spikes)
const PREROLL: u32 = TARGET_Q;           // start (again) once 180 ms are queued
const HIGH: u32 = 24000;                 // > 500 ms queued: drop back to TARGET_Q (only after a long stall)
const MIN_AVAIL: u32 = 264;              // ceil(256 * 1.008) + 4 cubic interpolation guard frames
const FADE_LEN: usize = 64;              // 1.33 ms cosine fade-in / fade-out (eliminates underrun clicks/pops)
const DECLICK_LEN: usize = 96;           // 2.0 ms cosine de-click on WASAPI discontinuities / silent transitions
pub const V_LOW: f32 = 0.0001;           // player's session volume while it plays through the game (-80 dB)
const HOLD: Duration = Duration::from_millis(700); // after lowering a playing Spotify: Windows ramps it, don't feed meanwhile
const HOLD_PAUSED: Duration = Duration::from_millis(150); // lowered while paused: nothing to ramp
const PEAK_MAX: f32 = 2.0;               // a compensated packet louder than this = the volume is not where we think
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
static QUEUED: AtomicU32 = AtomicU32::new(0); // frames queued at the last block
static QAVG: AtomicU32 = AtomicU32::new(0);   // its average (f32 bits; ~1 s), for the dance delay
static RESAMPLE_RATE: AtomicU32 = AtomicU32::new(0x3f80_0000); // adaptive drift step (f32 bits)

struct MixerState {
    frac: f64,          // fractional sample offset in [0.0, 1.0) past integer R
    q_ema: f64,         // smoothed queue fill (frames) for drift compensation
    was_ok: bool,       // produced audio on the previous tick
    fade_in: usize,     // remaining cosine fade-in samples
    fade_from: [f32; 2], // starting level for skip/prime crossfade
    last_out: [f32; 2], // last stereo sample written (for soft underrun/stop decay)
    dsp: crate::dsp::CarDsp,
}
struct MixerCell(UnsafeCell<MixerState>); // the tick builder's only (ordered by CLOCK)
unsafe impl Sync for MixerCell {}
static MIXER: MixerCell = MixerCell(UnsafeCell::new(MixerState {
    frac: 0.0,
    q_ema: TARGET_Q as f64,
    was_ok: false,
    fade_in: 0,
    fade_from: [0.0, 0.0],
    last_out: [0.0, 0.0],
    dsp: crate::dsp::CarDsp::bypassed(),
}));

struct DeclickState {
    last_pushed: [f32; 2],
    was_silent: bool,
}

impl DeclickState {
    const fn new() -> Self {
        Self { last_pushed: [0.0, 0.0], was_silent: true }
    }

    fn reset(&mut self) {
        self.last_pushed = [0.0, 0.0];
        self.was_silent = true;
    }

    fn write_packet(
        &mut self,
        data: Option<&[f32]>,
        frames: usize,
        comp: f32,
        discontinuity: bool,
        mut emit: impl FnMut(f32, f32),
    ) {
        let declick = DECLICK_LEN.min(frames);
        match data {
            None => {
                if !self.was_silent
                    && (self.last_pushed[0].abs() > 1e-6 || self.last_pushed[1].abs() > 1e-6)
                    && declick > 0
                {
                    for i in 0..declick {
                        let env = 0.5 + 0.5 * (std::f32::consts::PI * (i + 1) as f32 / declick as f32).cos();
                        emit(self.last_pushed[0] * env, self.last_pushed[1] * env);
                    }
                    for _ in declick..frames {
                        emit(0.0, 0.0);
                    }
                } else {
                    for _ in 0..frames {
                        emit(0.0, 0.0);
                    }
                }
                self.last_pushed = [0.0, 0.0];
                self.was_silent = true;
            }
            Some(d) => {
                let fade = (discontinuity || self.was_silent) && declick > 0;
                let prev = self.last_pushed;
                let mut last = prev;
                for i in 0..frames {
                    let mut l = d[2 * i] * comp;
                    let mut r = d[2 * i + 1] * comp;
                    if fade && i < declick {
                        let env = 0.5 - 0.5 * (std::f32::consts::PI * i as f32 / declick as f32).cos();
                        l = prev[0] * (1.0 - env) + l * env;
                        r = prev[1] * (1.0 - env) + r * env;
                    }
                    emit(l, r);
                    last = [l, r];
                }
                self.last_pushed = last;
                self.was_silent = false;
            }
        }
    }
}

static PUSH_STATE: std::sync::Mutex<DeclickState> = std::sync::Mutex::new(DeclickState::new());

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
pub static DISCONTINUITIES: AtomicU64 = AtomicU64::new(0);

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
pub fn push(data: Option<&[f32]>, frames: usize, now: f64, discontinuity: bool) {
    if frames == 0 { return; }
    if !FEED.load(Ordering::Relaxed) || now < f64::from_bits(HOLD_UNTIL.load(Ordering::Relaxed)) {
        if let Ok(mut st) = PUSH_STATE.lock() { st.reset(); }
        return;
    }
    let comp = capture_gain();
    if let Some(d) = data {
        let peak = d.iter().fold(0f32, |m, x| m.max(x.abs())) * comp;
        if peak > PEAK_MAX {
            // the volume is ramping (or someone raised Spotify): this would be painfully loud; hold a bit
            GATED.fetch_add(1, Ordering::Relaxed);
            HOLD_UNTIL.store((now + 0.3).to_bits(), Ordering::Relaxed);
            if let Ok(mut st) = PUSH_STATE.lock() { st.reset(); }
            return;
        }
    }
    if discontinuity {
        DISCONTINUITIES.fetch_add(1, Ordering::Relaxed);
    }
    crate::loud::measure(data, frames, comp);
    let mut w = W.load(Ordering::Relaxed);
    if let Ok(mut st) = PUSH_STATE.lock() {
        st.write_packet(data, frames, comp, discontinuity, |l, r| {
            let at = (w as usize & (NFR - 1)) * 2;
            RING[at].store(l.to_bits(), Ordering::Relaxed);
            RING[at + 1].store(r.to_bits(), Ordering::Relaxed);
            w = w.wrapping_add(1);
        });
    }
    W.store(w, Ordering::Release);
}

#[inline]
fn ring_lr(idx: u32) -> (f32, f32) {
    let at = (idx as usize & (NFR - 1)) * 2;
    (
        f32::from_bits(RING[at].load(Ordering::Relaxed)),
        f32::from_bits(RING[at + 1].load(Ordering::Relaxed)),
    )
}

/// Build the 256-frame block for one tick from the ring with adaptive cubic-Hermite drift resampling,
/// car-audio EQ/limiter DSP, and soft zero-crossing fade-in/out on underruns or stops.
unsafe fn build(blk: &mut [f32; FRAMES * 3]) {
    let m = &mut *MIXER.0.get();
    let w = W.load(Ordering::Acquire);
    let mut r = R.load(Ordering::Relaxed);
    let mut avail = w.wrapping_sub(r);
    let mut ok = false;
    if !FEED.load(Ordering::Relaxed) || avail > NFR as u32 {
        r = w;
        m.frac = 0.0;
        PRIMED.store(false, Ordering::Relaxed);
    } else {
        if avail > HIGH {
            r = w.wrapping_sub(TARGET_Q);
            m.frac = 0.0;
            avail = TARGET_Q;
            m.q_ema = TARGET_Q as f64;
            m.fade_from = m.last_out;
            m.fade_in = FADE_LEN;
            SKIPS.fetch_add(1, Ordering::Relaxed);
        }
        if !PRIMED.load(Ordering::Relaxed) && avail >= PREROLL {
            PRIMED.store(true, Ordering::Relaxed);
            m.frac = 0.0;
            m.q_ema = avail as f64;
            m.fade_from = [0.0, 0.0];
            m.fade_in = FADE_LEN;
            m.dsp.reset();
        }
        if PRIMED.load(Ordering::Relaxed) {
            if avail >= MIN_AVAIL {
                ok = true;
            } else {
                PRIMED.store(false, Ordering::Relaxed);
                UNDERRUNS.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    let want = crate::loud::target_db();
    if ok {
        // Gentle proportional clock-drift resampling keeps queue centered near ~180 ms without pitch artifacts.
        m.q_ema += (avail as f64 - m.q_ema) * 0.0008;
        let step = crate::dsp::drift_step_for(SR, SR, m.q_ema, TARGET_Q as f64);
        RESAMPLE_RATE.store((step as f32).to_bits(), Ordering::Relaxed);

        // Loudness gain (loud.rs): ramped smoothly across the block sample by sample.
        let cur = f(&NORM_DB);
        let norm_step = crate::loud::RAMP_DB_PER_S * FRAMES as f32 / SR as f32;
        let next = if want > cur { (cur + norm_step).min(want) } else { (cur - norm_step).max(want) };
        NORM_DB.store(next.to_bits(), Ordering::Relaxed);
        let g = f(&GAIN);
        let g0 = g * 10f32.powf(cur / 20.0);
        let dg = (g * 10f32.powf(next / 20.0) - g0) / FRAMES as f32;

        let base_r = r;
        let mut pos = m.frac;
        for k in 0..FRAMES {
            let gk = g0 + dg * k as f32;
            let whole = pos.floor() as u32;
            let t = (pos - whole as f64) as f32;
            let i1 = base_r.wrapping_add(whole);
            let i0 = if k == 0 && !m.was_ok && whole == 0 { i1 } else { i1.wrapping_sub(1) };
            let i2 = i1.wrapping_add(1);
            let i3 = i1.wrapping_add(2);
            let (l0, r0) = ring_lr(i0);
            let (l1, r1) = ring_lr(i1);
            let (l2, r2) = ring_lr(i2);
            let (l3, r3) = ring_lr(i3);
            let l_in = crate::dsp::cubic_hermite(l0, l1, l2, l3, t) * gk;
            let r_in = crate::dsp::cubic_hermite(r0, r1, r2, r3, t) * gk;
            let (mut l, mut rr) = m.dsp.process(l_in, r_in);
            if m.fade_in > 0 {
                let done = FADE_LEN - m.fade_in;
                let env = 0.5 - 0.5 * (std::f32::consts::PI * done as f32 / FADE_LEN as f32).cos();
                l = m.fade_from[0] * (1.0 - env) + l * env;
                rr = m.fade_from[1] * (1.0 - env) + rr * env;
                m.fade_in -= 1;
            }
            blk[k] = l;
            blk[FRAMES + k] = rr;
            blk[2 * FRAMES + k] = (l + rr) * 0.5;
            m.last_out = [l, rr];
            pos += step;
        }
        m.dsp.flush_denormals();
        let adv = pos.floor() as u32;
        r = base_r.wrapping_add(adv);
        m.frac = pos - adv as f64;
        m.was_ok = true;
        BLOCKS.fetch_add(1, Ordering::Relaxed);
    } else {
        blk.fill(0.0);
        // Soft cosine fade-out from the last sample on underrun/stop so there is never an audible click or pop.
        if m.was_ok && (m.last_out[0].abs() > 1e-6 || m.last_out[1].abs() > 1e-6) {
            for k in 0..FADE_LEN {
                let env = 0.5 + 0.5 * (std::f32::consts::PI * (k + 1) as f32 / FADE_LEN as f32).cos();
                let l = m.last_out[0] * env;
                let rr = m.last_out[1] * env;
                blk[k] = l;
                blk[FRAMES + k] = rr;
                blk[2 * FRAMES + k] = (l + rr) * 0.5;
            }
        }
        m.last_out = [0.0, 0.0];
        m.was_ok = false;
        m.dsp.reset();
        RESAMPLE_RATE.store(1.0f32.to_bits(), Ordering::Relaxed);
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
    // Initialize car-audio DSP from vi_radio.toml [audio] BEFORE installing the vtable hook (zero audio-thread locks).
    let toml = std::fs::read_to_string(crate::our_dir().join("vi_radio.toml")).unwrap_or_default();
    let audio_cfg = crate::dsp::AudioConfig::parse(&toml);
    (*MIXER.0.get()).dsp = crate::dsp::CarDsp::from_config(audio_cfg, SR);
    log(&format!(
        "inject: car DSP bass {:+.1} dB @ {:.0} Hz, treble {:+.1} dB @ {:.0} Hz, headroom {:.1} dB, width {:.2}, limiter {}; jitter cushion {:.0} ms",
        audio_cfg.bass_boost_db, crate::dsp::BASS_FREQ_HZ, audio_cfg.treble_boost_db, crate::dsp::TREBLE_FREQ_HZ,
        crate::dsp::PRE_EQ_HEADROOM_DB, audio_cfg.stereo_width, if audio_cfg.limiter { "on" } else { "off" }, TARGET_Q as f64 * 1000.0 / SR
    ));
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
    format!("calls {} hits {} blocks {} underruns {} skips {} lost {} gated {} discont {} queued {:.0} ms rate {:.4}x local-file gain {:+.1} dB overlap {} ticks ({} out of order) muted {}",
        CALLS.load(Ordering::Relaxed), HITS.load(Ordering::Relaxed), BLOCKS.load(Ordering::Relaxed), UNDERRUNS.load(Ordering::Relaxed),
        SKIPS.load(Ordering::Relaxed), SPINS_LOST.load(Ordering::Relaxed), GATED.load(Ordering::Relaxed),
        DISCONTINUITIES.load(Ordering::Relaxed),
        QUEUED.load(Ordering::Relaxed) as f64 * 1000.0 / SR, f(&RESAMPLE_RATE), f(&NORM_DB), OVERLAP_TICKS.load(Ordering::Relaxed),
        OUT_OF_ORDER.load(Ordering::Relaxed), MUTED.load(Ordering::Relaxed))
}

// ---- player's own output (runs on the link thread; COM initialized there) ----

fn vol_file() -> std::path::PathBuf { crate::our_dir().join("vi_radio_spotify_volume.txt") }

pub(crate) fn spotify_pids() -> Vec<u32> {
    crate::player::pids_for(crate::player::Player::Spotify)
}

/// Every Core Audio session belonging to `player` across all active output devices (matched via `IAudioSessionManager2`
/// / `IAudioSessionEnumerator` by UWP session identifier, process exe, or Volume Mixer grouping param).
unsafe fn player_sessions(player: crate::player::Player) -> Vec<crate::player::AudioSession> {
    crate::player::audio_sessions(player)
}

/// Spotify's sessions, for beat.rs's live tests.
#[cfg(test)]
pub(crate) unsafe fn spotify_sessions() -> Vec<ISimpleAudioVolume> {
    player_sessions(crate::player::Player::Spotify).into_iter().map(|s| s.volume).collect()
}

/// The active player's volume while it plays through the game. Owned by the link thread.
pub struct SpotifyVolume {
    /// the player, volume and mute state to put back, saved when we first lowered it; None = we have not lowered it
    saved: Option<(crate::player::Player, f32, bool)>,
    restore_due: Option<Instant>,
    last_check: Option<Instant>,
    last_playing: bool,
    /// a volume left low by a crash for a player that is not running (and not the one playing now): put back when it shows
    stale: Option<(crate::player::Player, f32, bool)>,
    stale_at: Instant,
    /// the player goes on playing on the PC when the game exits (link.rs: it was playing before the station took it and
    /// pause_on_start = false), else the exit guard pauses it first; `written`: what the volume file says now.
    hand_back: bool,
    written: bool,
}

impl SpotifyVolume {
    /// Start of the link thread: a volume left low by a crash is put back.
    pub fn new() -> Self {
        let mut s = SpotifyVolume { saved: None, restore_due: None, last_check: None, last_playing: false, stale: None, stale_at: Instant::now(),
                                    hand_back: false, written: false };
        let lock = FileLock::take();
        // no lock: an older guard is restoring right now; the file stays its job
        if let (Some(_), Ok(t)) = (&lock, std::fs::read_to_string(vol_file())) {
            let (v, m, player) = parse_saved_with_player(&t);
            s.saved = Some((player, v, m));
            log(&format!("inject: {} volume was left lowered (crash?); putting back {v:.2}", player.display_name()));
            // take the file over: an older guard still waiting for the player then leaves it alone. Our guard first, so
            // a crash in between still has one (the old guard until the write, ours after it)
            spawn_guard();
            let _ = std::fs::write(vol_file(), saved_line_for(v, m, player, false));
        }
        drop(lock);
        if s.saved.is_some() { s.restore_now(); }
        s
    }

    /// Called every link tick: `player` = active player; `on` = our station plays and the hook/capture for `player` is
    /// ready; `grace` = the player just left it and the app keeps playing (link.rs GRACE): stay lowered and keep the
    /// ring filled, so coming back is instant; `playing` = app was playing at the last look (decides how long the
    /// volume ramp is waited out); `hand_back` = if the game exits now, the player goes on playing on the PC (else the
    /// exit guard pauses it first).
    pub fn tick(&mut self, player: Option<crate::player::Player>, on: bool, grace: bool, playing: bool, hand_back: bool) {
        self.hand_back = hand_back;
        if let Some((p, v, m)) = self.saved {
            if self.written != hand_back {
                if let Some(_lock) = FileLock::take() {
                    if std::fs::write(vol_file(), saved_line_for(v, m, p, hand_back)).is_ok() { self.written = hand_back; }
                }
            }
        }
        let started_playing = playing && !self.last_playing;
        self.last_playing = playing;
        // if another player is currently lowered (e.g. auto switched from Spotify to Apple Music), restore it first
        if let Some((saved_player, _, _)) = self.saved {
            if player.is_some_and(|p| p != saved_player) {
                if FEED.swap(false, Ordering::SeqCst) { log("inject: feeding off (player switched)"); }
                self.restore_now();
                if let Some(old) = self.saved.take() {
                    // not running, so nothing to put back yet: it must not keep the player that plays now from being
                    // lowered (the file is rewritten for that one); tried again below until the old one shows
                    log(&format!("inject: {} is not running: its volume (was {:.2}) is put back when it starts", old.0.display_name(), old.1));
                    self.stale = Some(old);
                    self.restore_due = None;
                }
            }
        }
        if let Some((p, v, m)) = self.stale {
            if Instant::now() >= self.stale_at {
                self.stale_at = Instant::now() + Duration::from_secs(5);
                let vols: Vec<ISimpleAudioVolume> = unsafe { player_sessions(p) }.into_iter().map(|s| s.volume).collect();
                if !vols.is_empty() && unsafe { put_back(&vols, v, m) } {
                    self.stale = None;
                    log(&format!("inject: {} volume back to {v:.2} (late)", p.display_name()));
                    // its record in the file goes with it (the file may belong to another player by now)
                    if let Some(_lock) = FileLock::take() {
                        if std::fs::read_to_string(vol_file()).is_ok_and(|t| parse_saved_with_player(&t).2 == p) { let _ = std::fs::remove_file(vol_file()); }
                    }
                }
            }
        }
        if on {
            let Some(player) = player else { return };
            self.restore_due = None;
            // (re)lower right when playback begins and every 0.5 s: UWP apps (Apple Music) may spawn a new playback
            // session on another PID only after Play starts, and a user may raise the mixer slider
            if !started_playing && self.last_check.map(|t| t.elapsed() < Duration::from_millis(500)).unwrap_or(false) && FEED.load(Ordering::Relaxed) { return; }
            self.last_check = Some(Instant::now());
            unsafe { self.lower(player, playing); }
        } else if grace && self.saved.is_some_and(|(p, _, _)| Some(p) == player) {
            self.restore_due = None; // no wave player of ours runs, the ring just keeps the latest audio
            // still lowered every 2 s at most, as while ours plays: with continuous_playback this lasts as long as the
            // player is away, and a new session (another device) or a raised mixer slider would be heard
            if let Some(p) = player.filter(|_| self.last_check.map_or(true, |t| t.elapsed() >= Duration::from_secs(2))) {
                self.last_check = Some(Instant::now());
                unsafe { self.lower(p, playing); }
            }
        } else {
            if FEED.swap(false, Ordering::SeqCst) { log("inject: feeding off"); }
            if self.saved.is_some() {
                // after the link paused the player, so its full-volume tail is not heard
                let due = *self.restore_due.get_or_insert_with(|| Instant::now() + Duration::from_millis(600));
                if Instant::now() >= due { self.restore_now(); }
            }
        }
    }

    unsafe fn lower(&mut self, player: crate::player::Player, playing: bool) {
        let sess = player_sessions(player);
        if sess.is_empty() { return; }
        let mut changed = 0usize;
        for s in &sess {
            let v = &s.volume;
            let Ok(cur) = v.GetMasterVolume() else { continue };
            // muted (in the volume mixer) silences the capture too: unmute while we play, mute again after
            let Ok(muted) = v.GetMute().map(|b| b.as_bool()) else { continue };
            if cur > V_LOW * 1.5 || muted {
                if self.saved.is_none() {
                    // never lower without the recovery file: no lock now, try again at the next tick
                    let Some(_lock) = FileLock::take() else { return };
                    let keep = cur;
                    // no file = nothing could put the volume back after the game exits: then do not lower at all
                    if let Err(e) = std::fs::write(vol_file(), saved_line_for(keep, muted, player, self.hand_back)) {
                        if !WRITE_WARNED.swap(true, Ordering::Relaxed) { log(&format!("inject: cannot write the volume file ({e}); {} is not lowered", player.display_name())); }
                        return;
                    }
                    self.written = self.hand_back;
                    self.saved = Some((player, keep, muted));
                    spawn_guard();
                }
            }
            let mut this_changed = false;
            if cur > V_LOW * 1.5 || muted {
                if v.SetMasterVolume(V_LOW, std::ptr::null()).is_err() { continue; }
                this_changed = true;
            }
            if muted && v.SetMute(false, std::ptr::null()).is_ok() { this_changed = true; }
            if this_changed { changed += 1; }
        }
        if changed > 0 {
            let hold = if playing { HOLD } else { HOLD_PAUSED };
            HOLD_UNTIL.store((crate::beat::now_s() + hold.as_secs_f64()).to_bits(), Ordering::SeqCst);
            let desc: Vec<String> = sess.iter().map(|s| {
                let exe = if s.exe.is_empty() { "?" } else { s.exe.as_str() };
                format!("{}:{exe}({})", s.pid, if s.active { "active" } else { "idle" })
            }).collect();
            log(&format!("inject: {} lowered to {V_LOW} (was {:.2}; {changed}/{} sessions [{}]); its audio goes through the game",
                player.display_name(), self.saved.map_or(1.0, |s| s.1), sess.len(), desc.join(", ")));
            VOL_EVENT.store(1, Ordering::Relaxed);
            VOL_GEN.fetch_add(1, Ordering::Relaxed);
        }
        COMP.store((1.0 / V_LOW).to_bits(), Ordering::SeqCst);
        if !FEED.swap(true, Ordering::SeqCst) { log("inject: feeding on"); }
    }

    fn restore_now(&mut self) {
        FEED.store(false, Ordering::SeqCst);
        COMP.store(1f32.to_bits(), Ordering::SeqCst);
        let (player, v, muted) = self.saved.unwrap_or((crate::player::Player::Spotify, 1.0, false));
        let sess = unsafe { player_sessions(player) };
        let vols: Vec<ISimpleAudioVolume> = sess.into_iter().map(|s| s.volume).collect();
        let lock = FileLock::take();
        // Player closed (or no session yet): Windows keeps the low volume for it. Or a call failed, or no lock. Either
        // way: keep the file and try again in 5 s
        if lock.is_none() || vols.is_empty() || !unsafe { put_back(&vols, v, muted) } {
            self.restore_due = Some(Instant::now() + Duration::from_secs(5));
            return;
        }
        self.saved = None;
        let _ = std::fs::remove_file(vol_file());
        drop(lock);
        self.restore_due = None;
        log(&format!("inject: {} volume back to {v:.2}{} ({} sessions)", player.display_name(), if muted { ", muted" } else { "" }, vols.len()));
        VOL_EVENT.store(2, Ordering::Relaxed);
        VOL_GEN.fetch_add(1, Ordering::Relaxed);
    }

    /// Link thread exit (unload): put the volume back now.
    pub fn shutdown(&mut self) {
        FEED.store(false, Ordering::SeqCst);
        if self.saved.is_some() { self.restore_now(); }
    }
}

impl Drop for SpotifyVolume {
    /// A panic in the link thread (lib.rs log_panics) unwinds past link.rs's shutdown(): put the volume back here, or
    /// Spotify stays at -80 dB until the game exits and the exit guard does it. COM is still up on the thread then.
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
        if self.saved.is_some() { log("inject: Spotify volume not put back; the exit guard does it when the game exits"); }
    }
}

/// A named mutex shared by the game and every guard, held around each read, write and delete of the volume file
/// (and a guard's restore), so no one sees a half-written file or restores between another's check and write.
/// None after 3 s or on an error: the caller skips the file step and tries again later (a timeout is no ownership).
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

/// The volume file: "<volume>[ muted] pid=<game pid> player=<id>[ handback]" ("muted": the app was muted in the volume
/// mixer before we unmuted it; pid: the game that owns the file, so the guard of an older game leaves a newer game's
/// file alone; player: which app's volume was lowered, defaulting to Spotify for older files; "handback": the player
/// goes on playing when the game exits, else the guard pauses it before the volume comes back).
fn saved_line_for(v: f32, muted: bool, player: crate::player::Player, hand_back: bool) -> String {
    format!("{v}{} pid={} player={}{}", if muted { " muted" } else { "" }, std::process::id(), player.id(), if hand_back { " handback" } else { "" })
}
fn saved_hand_back(t: &str) -> bool { t.split_whitespace().any(|x| x == "handback") }
fn saved_owner(t: &str) -> Option<u32> {
    t.split_whitespace().find_map(|x| x.strip_prefix("pid=")).and_then(|x| x.parse().ok())
}
fn parse_saved(t: &str) -> (f32, bool) {
    let mut it = t.split_whitespace();
    let v = it.next().and_then(|x| x.parse::<f32>().ok()).filter(|v| *v >= 0.0 && *v <= 1.0).unwrap_or(1.0);
    (v, it.next() == Some("muted"))
}
fn parse_saved_with_player(t: &str) -> (f32, bool, crate::player::Player) {
    let (v, muted) = parse_saved(t);
    let player = t
        .split_whitespace()
        .find_map(|x| x.strip_prefix("player="))
        .and_then(crate::player::Player::from_id)
        .unwrap_or(crate::player::Player::Spotify);
    (v, muted, player)
}

#[cfg(test)]
mod tests {
    use super::{parse_saved, saved_hand_back, saved_owner};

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
        assert_eq!(
            super::parse_saved_with_player("0.75 muted pid=99 player=apple_music"),
            (0.75, true, crate::player::Player::AppleMusic)
        );
        assert_eq!(
            super::parse_saved_with_player("0.5 pid=99 player=spotify"),
            (0.5, false, crate::player::Player::Spotify)
        );
        assert_eq!(
            super::parse_saved_with_player("0.42 pid=99"),
            (0.42, false, crate::player::Player::Spotify)
        );
    }

    #[test]
    fn soft_fade_on_prime_and_underrun() {
        use super::*;
        unsafe {
            FEED.store(true, Ordering::SeqCst);
            COMP.store(1.0f32.to_bits(), Ordering::SeqCst);
            HOLD_UNTIL.store(0, Ordering::SeqCst);
            GAIN.store(1.0f32.to_bits(), Ordering::SeqCst);
            NORM_DB.store(0, Ordering::SeqCst);
            PRIMED.store(false, Ordering::SeqCst);
            W.store(0, Ordering::SeqCst);
            R.store(0, Ordering::SeqCst);
            (*MIXER.0.get()).dsp = crate::dsp::CarDsp::bypassed();
            (*MIXER.0.get()).was_ok = false;
            (*MIXER.0.get()).fade_from = [0.0, 0.0];
            {
                let mut st = PUSH_STATE.lock().unwrap();
                st.was_silent = false;
                st.last_pushed = [0.5, 0.5];
            }

            // Fill exactly PREROLL (180 ms) with DC 0.5 so any pop/step discontinuity is immediately visible.
            let chunk = vec![0.5f32; 512 * 2];
            let mut pushed = 0u32;
            while pushed < PREROLL {
                push(Some(&chunk), 512, 100.0, false);
                pushed += 512;
            }
            let mut blk = [0.0f32; FRAMES * 3];
            build(&mut blk);
            // Starts smoothly from 0.0 (cosine fade-in over FADE_LEN = 64 samples) and reaches 0.5 afterward.
            assert!(blk[0].abs() < 1e-5, "fade-in must start at zero, got {}", blk[0]);
            assert!(blk[FADE_LEN / 2] > 0.2 && blk[FADE_LEN / 2] < 0.35);
            assert!((blk[FADE_LEN + 4] - 0.5).abs() < 0.02, "steady sample should be ~0.5, got {}", blk[FADE_LEN + 4]);

            // Drain until underrun occurs; the underrun block must smoothly fade down from ~0.5 to 0.0.
            let mut underrun_blk = None;
            for _ in 0..80 {
                let before = UNDERRUNS.load(Ordering::Relaxed);
                build(&mut blk);
                if UNDERRUNS.load(Ordering::Relaxed) > before {
                    underrun_blk = Some(blk);
                    break;
                }
            }
            let ub = underrun_blk.expect("expected underrun after draining ring");
            assert!(ub[0] > 0.45, "fade-out should start near last output (~0.5), got {}", ub[0]);
            assert!(ub[FADE_LEN / 2] > 0.15 && ub[FADE_LEN / 2] < 0.35);
            assert!(ub[FADE_LEN - 1].abs() < 1e-4, "fade-out must end at zero, got {}", ub[FADE_LEN - 1]);
            assert_eq!(ub[FADE_LEN], 0.0);
            FEED.store(false, Ordering::SeqCst);
        }
    }

    #[test]
    fn declick_smooths_discontinuity_and_silent_packets() {
        let mut st = super::DeclickState::new();
        st.was_silent = false;
        st.last_pushed = [0.6, -0.6];

        // Discontinuous jump from +0.6 to -0.6 must crossfade smoothly over DECLICK_LEN samples.
        let neg = vec![-0.6f32; 256 * 2];
        let mut out = Vec::with_capacity(256);
        st.write_packet(Some(&neg), 256, 1.0, true, |l, _| out.push(l));
        assert!((out[0] - 0.6).abs() < 1e-6, "discontinuity fade must start from previous sample, got {}", out[0]);
        let max_step = out.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
        assert!(max_step < 0.04, "discontinuity step too sharp: {max_step}");
        assert!((out[255] + 0.6).abs() < 1e-6);

        // Silent packet after non-zero audio must cosine-fade smoothly down to 0.0.
        out.clear();
        st.write_packet(None, 256, 1.0, false, |l, _| out.push(l));
        assert!(out[0] < -0.55, "silent fade-out should start near -0.6, got {}", out[0]);
        let max_step_sil = out.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
        assert!(max_step_sil < 0.04, "silent transition step too sharp: {max_step_sil}");
        assert!(out[super::DECLICK_LEN - 1].abs() < 1e-5);
        assert_eq!(out[super::DECLICK_LEN], 0.0);

        // Resuming audio (+0.5) after silence must cosine-fade smoothly up from 0.0.
        out.clear();
        let pos = vec![0.5f32; 256 * 2];
        st.write_packet(Some(&pos), 256, 1.0, false, |l, _| out.push(l));
        assert_eq!(out[0], 0.0);
        let max_step_res = out.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
        assert!(max_step_res < 0.04, "resume from silence step too sharp: {max_step_res}");
        assert!((out[255] - 0.5).abs() < 1e-6);
    }
}

/// Put Spotify's sessions back: volume `v` on those still at our low level, and the mute it had. False if a call
/// failed (then the caller keeps the volume file and tries again).
unsafe fn put_back(sess: &[ISimpleAudioVolume], v: f32, muted: bool) -> bool {
    let mut ok = true;
    for s in sess {
        if muted && s.SetMute(true, std::ptr::null()).is_err() { ok = false; continue; }
        match s.GetMasterVolume() {
            Ok(cur) => { if cur <= V_LOW * 1.5 && s.SetMasterVolume(v, std::ptr::null()).is_err() { ok = false; } }
            Err(_) => { ok = false; }
        }
    }
    ok
}

// ---- the exit guard: Spotify's volume back after the game exits ----
//
// A normal game exit ends our threads without running any of our code (ExitProcess), and Windows keeps the per-app
// volume, so Spotify would stay at -80 dB until the next game start. The first time we lower it we start
// `rundll32 <this dll>,vi_guard <game pid>`: it waits for the game process to end and, if the volume file is still
// there (we never put it back), restores it. One guard per game process (named mutex).

static WRITE_WARNED: AtomicBool = AtomicBool::new(false);
static GUARD_SPAWNED: AtomicBool = AtomicBool::new(false);

fn spawn_guard() {
    if GUARD_SPAWNED.swap(true, Ordering::SeqCst) { return; }
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let dll = crate::our_path();
    let rundll = std::path::PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())).join("System32").join("rundll32.exe");
    let args = format!("\"{}\",vi_guard {}", dll.display(), std::process::id());
    let spawn = |flags: u32| std::process::Command::new(&rundll).raw_arg(&args).creation_flags(flags)
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
    // out of the game's job object if it has one (a kill-on-close job would end the guard with the game)
    match spawn(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB).or_else(|_| spawn(CREATE_NO_WINDOW)) {
        Ok(c) => log(&format!("inject: exit guard started (pid {})", c.id())),
        Err(e) => { log(&format!("inject: exit guard could not start: {e}")); GUARD_SPAWNED.store(false, Ordering::SeqCst); }
    }
}

/// rundll32 entry (runs in the guard process, not in the game): wait for the game, then put Spotify's volume back.
#[no_mangle]
pub unsafe extern "system" fn vi_guard(_hwnd: usize, _hinst: usize, cmd: *const u8, _show: i32) {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_INVALID_PARAMETER};
    use windows_sys::Win32::System::Threading::{CreateMutexW, OpenProcess, WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE};
    if cmd.is_null() { return; }
    let line = std::ffi::CStr::from_ptr(cmd as *const std::ffi::c_char).to_string_lossy().into_owned();
    let Ok(pid) = line.trim().parse::<u32>() else { return };
    let name: Vec<u16> = format!("Local\\vi_radio_guard_{pid}").encode_utf16().chain(Some(0)).collect();
    let m = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
    if m.is_null() || GetLastError() == ERROR_ALREADY_EXISTS { return; }
    let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
    if h.is_null() {
        // the game already ended before we got here (it crashed right after starting us): restore now
        if GetLastError() != ERROR_INVALID_PARAMETER { CloseHandle(m); return; }
    } else {
        WaitForSingleObject(h, INFINITE);
        CloseHandle(h);
    }
    let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    let mut paused = false;
    // Spotify may be closed right now: keep trying for a while (it gets its session back when it plays again)
    for _ in 0..2400 {
        let done = match FileLock::take() {
            None => false, // busy: try again after the sleep
            Some(lock) => match std::fs::read_to_string(vol_file()) {
                Err(_) => true,
                // a newer game took the file over (it lowered Spotify itself, or adopted this one): its guard handles it
                Ok(t) if saved_owner(&t).is_some_and(|o| o != pid) => {
                    log(&format!("guard: game {pid} exited; the volume file belongs to another game now"));
                    true
                }
                // still playing for the station (lowered) when the game ended: paused first, or it would come back
                // at full volume on the PC (out of the lock: Spotify can take a moment to answer)
                Ok(t) if !paused && !saved_hand_back(&t) => {
                    drop(lock);
                    paused = true;
                    if pause_playing(parse_saved_with_player(&t).2) { std::thread::sleep(Duration::from_millis(700)); } // its tail, lowered
                    continue;
                }
                Ok(t) => {
                    let (v, muted, player) = parse_saved_with_player(&t);
                    let vols: Vec<ISimpleAudioVolume> = player_sessions(player).into_iter().map(|s| s.volume).collect();
                    let ok = !vols.is_empty() && put_back(&vols, v, muted);
                    if ok {
                        let _ = std::fs::remove_file(vol_file());
                        log(&format!("guard: game {pid} exited with {} lowered; volume back to {v:.2} ({} sessions){}", player.display_name(), vols.len(),
                            if saved_hand_back(&t) { " (left playing: it was playing before the station took it)" } else { "" }));
                    }
                    ok
                }
            }
        };
        if done { break; }
        std::thread::sleep(Duration::from_secs(3));
    }
    CloseHandle(m);
}

/// The exit guard: pause Spotify if it is playing (the media session, as link.rs does). Each step waits 2 s at most: a
/// Spotify that never answers must not keep its volume down. True = paused.
fn pause_playing(player: crate::player::Player) -> bool {
    use windows::Media::Control::{GlobalSystemMediaTransportControlsSessionManager as Manager,
                                  GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status};
    // the operation's status: 0 = still running (Started)
    fn done(status: impl Fn() -> windows::core::Result<i32>) -> bool {
        let t0 = Instant::now();
        while status().map_or(false, |s| s == 0) {
            if t0.elapsed() > Duration::from_secs(2) { return false; }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }
    let r = (|| -> windows::core::Result<Option<bool>> {
        let op = Manager::RequestAsync()?;
        if !done(|| op.Status().map(|s| s.0)) { return Ok(None); }
        let sessions = op.GetResults()?.GetSessions()?;
        for i in 0..sessions.Size()? {
            let s = sessions.GetAt(i)?;
            if !s.SourceAppUserModelId().map(|id| player.matches_aumid(&id.to_string())).unwrap_or(false) { continue; }
            if s.GetPlaybackInfo()?.PlaybackStatus()? != Status::Playing { return Ok(Some(false)); }
            let op = s.TryPauseAsync()?;
            if !done(|| op.Status().map(|s| s.0)) { return Ok(None); }
            return op.GetResults().map(Some);
        }
        Ok(Some(false))
    })();
    match r {
        Ok(Some(true)) => { log(&format!("guard: {} was still playing for the station; paused before its volume comes back", player.display_name())); true }
        Ok(Some(false)) => false,
        Ok(None) => { log(&format!("guard: {} did not answer within 2 s; not paused", player.display_name())); false }
        Err(e) => { log(&format!("guard: pausing {} failed: {e}", player.display_name())); false }
    }
}
