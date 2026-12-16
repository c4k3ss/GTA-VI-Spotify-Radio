//! The song's album cover as the wheel icon (`album_art = true` in vi_radio.toml; off by default). The media session
//! gives Spotify's cover as a thumbnail stream; it is decoded, cropped to the middle square, scaled to 256x256 RGBA and
//! handed to icon.rs, which shows it in place of the Spotify icon. A song with no cover shows the Spotify icon.
//!
//! Spotify can update the thumbnail a moment after the title, so each song's cover is read at once and then several
//! times in its first seconds (FETCH_AT). A read only decodes when the thumbnail's bytes differ from the last decoded
//! (a few ms otherwise); a read that gives the cover already shown changes nothing.
use crate::log;
use std::time::{Duration, Instant};
use windows::Graphics::Imaging::{
    BitmapAlphaMode, BitmapBounds, BitmapDecoder, BitmapInterpolationMode, BitmapPixelFormat, BitmapTransform,
    ColorManagementMode, ExifOrientationMode,
};
use windows::Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties as Props;
use windows::Storage::Streams::{DataReader, DataWriter, InMemoryRandomAccessStream, IRandomAccessStream};
use windows_core::Interface;

/// When a song's cover is read, after the song is seen. The last read decides "no cover".
const FETCH_AT: [Duration; 9] = [Duration::ZERO, Duration::from_millis(400), Duration::from_millis(800),
    Duration::from_millis(1200), Duration::from_millis(1600), Duration::from_millis(2000), Duration::from_millis(3000),
    Duration::from_millis(4500), Duration::from_secs(6)];
/// Thumbnails bigger than this are not decoded (Spotify's are about 300x300 JPEGs, tens of KB).
const MAX_STREAM: u64 = 16 << 20;
const MAX_SIDE: u32 = 8192;
const SIDE: u32 = crate::icon::W as u32;

pub struct Art {
    on: bool,
    key: String,
    started: Option<Instant>,
    next: usize,           // the next FETCH_AT entry for this song
    last_err: String,
    decoded: Option<(u64, u64)>, // the last decoded thumbnail: hash of its bytes, hash of its pixels (badge included)
    orig: Option<Vec<u8>>,       // its pixels as decoded, without the badge
    badge: u8,                   // the badges on the corner (draw_badge)
    no_cover: bool,              // covers are on and the song's last read found none: the wheel shows the icon
}

impl Art {
    pub fn new(on: bool) -> Self {
        if on { log("art: album_art = true: the wheel icon shows the song's album cover"); }
        Art { on, key: String::new(), started: None, next: 0, last_err: String::new(), decoded: None, orig: None, badge: 0, no_cover: false }
    }

    /// A read is due now (the link loop wakes up for it). Only in the song's read window: a tick that never gets to
    /// tick() (Spotify closed) does not keep the loop awake after it.
    pub fn due(&self) -> bool {
        self.on && self.started.is_some_and(|s| self.next < FETCH_AT.len() && s.elapsed() >= FETCH_AT[self.next]
            && s.elapsed() < FETCH_AT[FETCH_AT.len() - 1] + Duration::from_secs(1))
    }

    /// The badges the wheel icon wears (draw_badge: repeat 0..=2, shuffle +4), on the cover or, with no cover or `album_art`
    /// off, on the player's icon: what is on the wheel is made again with it.
    pub fn set_badge(&mut self, badge: u8) {
        if badge == self.badge { return; }
        self.badge = badge;
        match (&self.orig, self.decoded) {
            (Some(orig), Some((raw, _))) if self.on => {
                let (h, px) = compose(orig, badge);
                self.decoded = Some((raw, h));
                if crate::icon::art_target().is_some() { crate::icon::show_art(Some((h, px))); }
            }
            _ if !self.on || self.no_cover => show_icon(badge),
            _ => {} // the cover is still being read: it gets the badge when it arrives
        }
    }

    /// Each link tick with the song's media properties (`key`: loud::key of the song).
    pub fn tick(&mut self, props: &Props, key: &str) {
        if !self.on { return; }
        if key != self.key {
            self.key = key.to_string();
            self.orig = None;
            self.no_cover = false;
            self.started = Some(Instant::now());
            self.next = 0;
        }
        let Some(start) = self.started else { return };
        if self.next >= FETCH_AT.len() || start.elapsed() < FETCH_AT[self.next] { return; }
        // skip reads that are already late (a stalled tick): one read now stands for them
        while self.next + 1 < FETCH_AT.len() && start.elapsed() >= FETCH_AT[self.next + 1] { self.next += 1; }
        let last = self.next + 1 == FETCH_AT.len();
        self.next += 1;
        // compared with what the wheel shows or is about to (icon.rs): a cover it could not make is asked for again
        let r = thumbnail(props).and_then(|t| match t {
            None => Ok(None),
            Some((raw, stream)) => {
                // the same bytes as the last decode, and that cover on the wheel: nothing to do
                if self.decoded.is_some_and(|(r, p)| r == raw && crate::icon::art_target() == Some(p)) { return Ok(Some(None)); }
                Ok(decode(&stream, true)?.map(|px| Some((raw, px))))
            }
        });
        match r {
            Ok(Some(Some((raw, px)))) => {
                let (h, shown) = compose(&px, self.badge);
                self.orig = Some(px);
                self.no_cover = false;
                self.decoded = Some((raw, h));
                if crate::icon::art_target() != Some(h) { crate::icon::show_art(Some((h, shown))); }
            }
            Ok(Some(None)) => {}
            Ok(None) => if last { self.no_cover = true; show_icon(self.badge); },
            Err(e) => {
                let s = format!("{e}");
                if s != self.last_err { log(&format!("art: cover not read: {s}")); self.last_err = s; }
                if last { self.no_cover = true; show_icon(self.badge); }
            }
        }
    }
}

/// The player's icon on the wheel, with the repeat badge when there is one (no badge: the icon as it is).
fn show_icon(badge: u8) {
    if badge == 0 {
        if crate::icon::art_target().is_some() { crate::icon::show_art(None); }
        return;
    }
    let Some(icon) = crate::icon::icon_pixels() else { return };
    let (h, px) = compose(&icon, badge);
    if crate::icon::art_target() != Some(h) { crate::icon::show_art(Some((h, px))); }
}

/// The session's thumbnail: a hash of its bytes and the stream (None: the song has no cover).
fn thumbnail(props: &Props) -> windows::core::Result<Option<(u64, IRandomAccessStream)>> {
    let Ok(thumb) = props.Thumbnail() else { return Ok(None) }; // no thumbnail: the call fails or gives null
    let stream = thumb.OpenReadAsync()?.join()?;
    let size = stream.Size()?;
    if size == 0 { return Ok(None); }
    if size > MAX_STREAM { return Err(windows::core::Error::new(windows::core::HRESULT(0x8007000Eu32 as i32), "thumbnail too big")); }
    let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
    let n = reader.LoadAsync(size as u32)?.join()?;
    let mut bytes = vec![0u8; n as usize];
    reader.ReadBytes(&mut bytes)?;
    let _ = reader.DetachStream(); // the reader must not close the stream when it goes
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in &bytes { h = (h ^ b as u64).wrapping_mul(0x100000001b3); }
    Ok(Some((h, stream.cast()?)))
}

/// Decode the built-in station PNG on the calling thread, preserving its transparency.
/// The startup thread does not otherwise use COM; balance our initialization after all WinRT objects drop.
pub(crate) fn decode_icon(bytes: &[u8]) -> windows::core::Result<Option<Vec<u8>>> {
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if initialized == windows::Win32::Foundation::RPC_E_CHANGED_MODE {
        // A development caller may already be STA. Keep its apartment and decode on a fresh MTA worker instead.
        let failed = |message: String| windows::core::Error::new(windows::core::HRESULT(0x80004005u32 as i32), message);
        return std::thread::scope(|scope| {
            let worker = std::thread::Builder::new().name("icon decode".to_string())
                .spawn_scoped(scope, || decode_icon(bytes)).map_err(|e| failed(format!("icon worker: {e}")))?;
            worker.join().map_err(|_| failed("icon worker panicked".to_string()))?
        });
    }
    initialized.ok()?;
    struct Apartment;
    impl Drop for Apartment { fn drop(&mut self) { unsafe { CoUninitialize(); } } }
    let _apartment = Apartment;
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(bytes)?;
    writer.StoreAsync()?.join()?;
    writer.DetachStream()?;
    decode(&stream.cast()?, false)
}

/// A picture as 256x256 RGBA8, row-major (None: no usable picture).
fn decode(stream: &IRandomAccessStream, opaque: bool) -> windows::core::Result<Option<Vec<u8>>> {
    stream.Seek(0)?;
    let dec = BitmapDecoder::CreateAsync(stream)?.join()?;
    let (w, h) = (dec.PixelWidth()?, dec.PixelHeight()?);
    // a strip (wider than 4:1) is no cover; its scaled size would also be huge
    if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE || w.max(h) > 4 * w.min(h) { return Ok(None); }
    let (sw, sh, x, y) = crop(w, h);
    let t = BitmapTransform::new()?;
    t.SetScaledWidth(sw)?;
    t.SetScaledHeight(sh)?;
    t.SetInterpolationMode(BitmapInterpolationMode::Fant)?;
    t.SetBounds(BitmapBounds { X: x, Y: y, Width: SIDE, Height: SIDE })?;
    let data = dec.GetPixelDataTransformedAsync(BitmapPixelFormat::Rgba8, BitmapAlphaMode::Straight, &t,
                                                ExifOrientationMode::IgnoreExifOrientation, ColorManagementMode::DoNotColorManage)?
        .join()?.DetachPixelData()?;
    if data.len() != crate::icon::PIXELS { return Ok(None); }
    let mut px = data.to_vec();
    if opaque { for a in px.iter_mut().skip(3).step_by(4) { *a = 255; } } // album covers stay opaque
    Ok(Some(px))
}

/// Scale (w, h) so the short side is SIDE, and the middle SIDE x SIDE square of that: (scaled w, scaled h, x, y).
fn crop(w: u32, h: u32) -> (u32, u32, u32, u32) {
    let short = w.min(h) as u64;
    let sw = ((w as u64 * SIDE as u64 + short / 2) / short).max(SIDE as u64) as u32;
    let sh = ((h as u64 * SIDE as u64 + short / 2) / short).max(SIDE as u64) as u32;
    (sw, sh, (sw - SIDE) / 2, (sh - SIDE) / 2)
}

/// The cover with its repeat badge, and the hash of that.
fn compose(px: &[u8], badge: u8) -> (u64, Vec<u8>) {
    let mut out = px.to_vec();
    draw_badge(&mut out, badge);
    (hash(&out) ^ (badge as u64).wrapping_mul(0x9e3779b97f4a7c15), out)
}

/// The badges in the top-right corner, each a dark disc with a white symbol: repeat (a circular arrow, with a 1 in it for
/// the song) on top, shuffle (two crossing arrows) under it, or at the top when repeat is off. `badge`: 0..=2 the repeat
/// (0 off, 1 album, 2 song) plus 4 for shuffle. Drawn with 3x3 samples a pixel, so the edges are smooth.
fn draw_badge(px: &mut [u8], badge: u8) {
    if px.len() != (SIDE * SIDE * 4) as usize { return; }
    let mut slot = 0;
    if badge & 3 != 0 { disc(px, slot, |q| repeat_glyph(q, badge & 3 == 2)); slot += 1; }
    if badge & 4 != 0 { disc(px, slot, shuffle_glyph); }
}

const BADGE_R: f32 = 26.0; // the disc's radius in pixels; the symbols are drawn for a radius of 30 and scaled

/// One disc, `slot` places down from the corner, with the symbol `glyph` says yes to (points in the 30-radius space).
fn disc(px: &mut [u8], slot: u32, glyph: impl Fn((f32, f32)) -> bool) {
    let k = BADGE_R / 30.0;
    let (cx, cy) = (SIDE as f32 - 6.0 - BADGE_R, 6.0 + BADGE_R + slot as f32 * (2.0 * BADGE_R + 4.0));
    let (x0, y0) = ((cx - BADGE_R) as i32 - 1, (cy - BADGE_R) as i32 - 1);
    let span = 2 * BADGE_R as i32 + 3;
    for y in y0..y0 + span {
        for x in x0..x0 + span {
            if x < 0 || y < 0 || x >= SIDE as i32 || y >= SIDE as i32 { continue; }
            let (mut inside_disc, mut inside_glyph) = (0u32, 0u32);
            for sy in 0..3 { for sx in 0..3 {
                let q = ((x as f32 + (sx as f32 + 0.5) / 3.0 - cx) / k, (y as f32 + (sy as f32 + 0.5) / 3.0 - cy) / k);
                if q.0.hypot(q.1) > 30.0 { continue; }
                inside_disc += 1;
                if glyph(q) { inside_glyph += 1; }
            } }
            if inside_disc == 0 { continue; }
            let o = ((y as u32 * SIDE + x as u32) * 4) as usize;
            // source-over on straight alpha (the player's icon has transparent parts; covers are opaque)
            let over = |px: &mut [u8], to: f32, a: f32| {
                let da = px[o + 3] as f32 / 255.0;
                let oa = a + da * (1.0 - a);
                if oa <= 0.0 { return; }
                for c in &mut px[o..o + 3] { *c = ((to * a + *c as f32 * da * (1.0 - a)) / oa).round() as u8; }
                px[o + 3] = (oa * 255.0).round() as u8;
            };
            over(px, 0.0, 0.7 * inside_disc as f32 / 9.0);
            if inside_glyph > 0 { over(px, 255.0, inside_glyph as f32 / 9.0); }
        }
    }
}

/// `q` is inside the triangle `v` (either winding).
fn in_tri(q: (f32, f32), v: &[(f32, f32); 3]) -> bool {
    let s = |a: (f32, f32), b: (f32, f32)| (b.0 - a.0) * (q.1 - a.1) - (b.1 - a.1) * (q.0 - a.0);
    let (d1, d2, d3) = (s(v[0], v[1]), s(v[1], v[2]), s(v[2], v[0]));
    !((d1 < 0.0 || d2 < 0.0 || d3 < 0.0) && (d1 > 0.0 || d2 > 0.0 || d3 > 0.0))
}

/// A circular arrow (a ring with a gap from g0 to g1; its arrowhead sits at g0 and points on, into the gap), with a 1
/// in it for repeating the song.
fn repeat_glyph(q: (f32, f32), one: bool) -> bool {
    let (g0, g1) = (-50f32.to_radians(), -15f32.to_radians());
    let (n, t) = ((g0.cos(), g0.sin()), (-g0.sin(), g0.cos()));
    let p = (15.0 * n.0, 15.0 * n.1);
    let head = [(p.0 + 9.0 * n.0 - 2.0 * t.0, p.1 + 9.0 * n.1 - 2.0 * t.1), (p.0 - 9.0 * n.0 - 2.0 * t.0, p.1 - 9.0 * n.1 - 2.0 * t.1),
                (p.0 + 11.0 * t.0, p.1 + 11.0 * t.1)];
    let d = q.0.hypot(q.1);
    let a = q.1.atan2(q.0);
    if (12.5..=17.5).contains(&d) && !(g0..=g1).contains(&a) || in_tri(q, &head) { return true; }
    one && ((-1.5..=2.0).contains(&q.0) && (-8.0..=8.0).contains(&q.1) || (-5.0..=5.5).contains(&q.0) && (6.5..=8.5).contains(&q.1)
        || in_tri(q, &[(-1.5, -8.5), (-1.5, -2.5), (-6.5, -2.5)]))
}

/// Two arrows crossing, from the left to the right, one going up and one going down.
fn shuffle_glyph(q: (f32, f32)) -> bool {
    let arrow = |from: (f32, f32), to: (f32, f32)| {
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let len = dx.hypot(dy);
        let (u, n) = ((dx / len, dy / len), (-dy / len, dx / len));
        let along = (((q.0 - from.0) * dx + (q.1 - from.1) * dy) / (len * len)).clamp(0.0, 1.0);
        let line = (q.0 - (from.0 + along * dx)).hypot(q.1 - (from.1 + along * dy)) <= 2.8;
        let head = [(to.0 + 6.5 * n.0 - 2.0 * u.0, to.1 + 6.5 * n.1 - 2.0 * u.1), (to.0 - 6.5 * n.0 - 2.0 * u.0, to.1 - 6.5 * n.1 - 2.0 * u.1),
                    (to.0 + 8.0 * u.0, to.1 + 8.0 * u.1)];
        line || in_tri(q, &head)
    };
    arrow((-15.0, 9.0), (8.0, -9.0)) || arrow((-15.0, -9.0), (8.0, 9.0))
}

fn hash(px: &[u8]) -> u64 {
    // FNV-1a over every 4th pixel: enough to tell covers apart
    let mut h: u64 = 0xcbf29ce484222325;
    for c in px.chunks_exact(16) { for &b in &c[..3] { h = (h ^ b as u64).wrapping_mul(0x100000001b3); } }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_icon_from_sta() {
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap(); }
        struct Apartment;
        impl Drop for Apartment { fn drop(&mut self) { unsafe { CoUninitialize(); } } }
        let _apartment = Apartment;
        let pixels = decode_icon(include_bytes!("../../assets/icon.png")).unwrap().unwrap();
        assert_eq!(pixels.len(), crate::icon::PIXELS);
        // The helper must leave the caller's STA initialized, without changing its apartment.
        assert_eq!(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }, windows::core::HRESULT(1));
        unsafe { CoUninitialize(); }
    }

    #[test]
    fn crops_to_the_middle_square() {
        assert_eq!(crop(300, 300), (256, 256, 0, 0));
        assert_eq!(crop(640, 640), (256, 256, 0, 0));
        assert_eq!(crop(600, 300), (512, 256, 128, 0));
        assert_eq!(crop(300, 400), (256, 341, 0, 42));
        assert_eq!(crop(1, 1), (256, 256, 0, 0));
        assert_eq!(crop(8192, 2048), (1024, 256, 384, 0));
    }

    #[test]
    fn the_badges_stay_in_the_top_right_corner() {
        let plain = vec![128u8; (SIDE * SIDE * 4) as usize];
        // none, album, song, shuffle, album + shuffle, song + shuffle
        let all: Vec<_> = [0u8, 1, 2, 4, 5, 6].iter().map(|&b| compose(&plain, b)).collect();
        assert_eq!(all[0].1, plain);
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] { assert!(a.0 != b.0 && a.1 != b.1); }
        }
        for (i, (a, b)) in plain.chunks_exact(4).zip(all[5].1.chunks_exact(4)).enumerate() {
            if a != b { assert!(i as u32 % SIDE >= SIDE - 70 && (i as u32 / SIDE) < 125, "pixel {i} changed"); }
        }
        // shuffle alone sits where repeat does; with repeat it goes under it
        let at = |p: &[u8], x: u32, y: u32| p[((y * SIDE + x) * 4) as usize];
        assert!(at(&all[3].1, SIDE - 32, 10) < 100 && at(&all[4].1, SIDE - 32, 10) < 100); // the top disc: dark
        assert!(at(&all[4].1, SIDE - 32, 10 + 56) < 100 && at(&all[1].1, SIDE - 32, 10 + 56) == 128); // the second: only with both
    }

    #[test]
    fn the_badge_shows_on_transparent_icon_pixels() {
        let clear = vec![0u8; (SIDE * SIDE * 4) as usize];
        let (_, px) = compose(&clear, 2);
        let o = ((32 * SIDE + SIDE - 32) * 4) as usize; // the disc's middle: dark, and no longer see-through
        assert!(px[o + 3] > 100, "alpha {}", px[o + 3]);
        assert_eq!(px[0..4], [0, 0, 0, 0]); // elsewhere still clear
    }

    #[test]
    fn hash_tells_covers_apart() {
        let a = vec![0u8; crate::icon::PIXELS];
        let mut b = a.clone(); b[0] = 1;
        assert_ne!(hash(&a), hash(&b));
        assert_eq!(hash(&a), hash(&a.clone()));
    }
}

/// Live check (not in the game): VI_ART_OUT=<file> cargo test --lib art::live -- --ignored --nocapture
/// writes the current Spotify song's cover as 256x256 RGBA.
#[cfg(test)]
mod live {
    #[test]
    #[ignore]
    fn current_cover() {
        use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager as Manager;
        let mgr = Manager::RequestAsync().unwrap().join().unwrap();
        let sessions = mgr.GetSessions().unwrap();
        for i in 0..sessions.Size().unwrap() {
            let s = sessions.GetAt(i).unwrap();
            let id = s.SourceAppUserModelId().unwrap().to_string();
            if !(crate::player::Player::AppleMusic.matches_aumid(&id) || crate::player::Player::Spotify.matches_aumid(&id)) { continue; }
            let p = s.TryGetMediaPropertiesAsync().unwrap().join().unwrap();
            let t0 = std::time::Instant::now();
            let (raw, stream) = super::thumbnail(&p).unwrap().expect("a thumbnail");
            let t1 = t0.elapsed();
            let px = super::decode(&stream, true).unwrap();
            println!("{} / {}: bytes hash {raw:#x} read in {t1:?}; {:?} decoded in {:?}", p.Title().unwrap(), p.Artist().unwrap(),
                     px.as_ref().map(|v| v.len()), t0.elapsed() - t1);
            let (raw2, _) = super::thumbnail(&p).unwrap().unwrap();
            assert_eq!(raw, raw2, "the same thumbnail reads the same");
            if let (Some(px), Ok(out)) = (px, std::env::var("VI_ART_OUT")) { std::fs::write(out, px).unwrap(); }
            return;
        }
        println!("Neither Apple Music nor Spotify is running");
    }
}
