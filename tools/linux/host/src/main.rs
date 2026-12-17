use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

use image::{imageops::FilterType, DynamicImage, ImageFormat, ImageReader};
use memmap2::MmapMut;
use serde_json::Value;
use url::Url;
use zbus::{
    blocking::{Connection, Proxy},
    zvariant::{OwnedObjectPath, OwnedValue},
};

const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const DEST: &str = "org.mpris.MediaPlayer2.spotify";
const OBJECT: &str = "/org/mpris/MediaPlayer2";
const BLOCK: usize = 3840;
const SLOTS: usize = 32;
const TICK: Duration = Duration::from_millis(150);
const HEARTBEAT: Duration = Duration::from_secs(3);
const EXIT_AFTER_SILENCE: Duration = Duration::from_secs(30);
// The ASI can spend time waiting for the wheel icon before it starts writing requests.
const FIRST_REQUEST_WAIT: Duration = Duration::from_secs(180);
const ART_BYTES: usize = 256 * 256 * 4;
const MAX_DOWNLOAD: u64 = 4 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
struct ArtIdentity {
    track: String,
    title: String,
    artists: String,
    url: Option<String>,
}

fn https_art_url(value: &str) -> Option<String> {
    let url = Url::parse(value).ok()?;
    (url.scheme() == "https"
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.into())
}

fn cover_pixels(image: &DynamicImage) -> Vec<u8> {
    let square = image.width().min(image.height());
    let x = (image.width() - square) / 2;
    let y = (image.height() - square) / 2;
    let rgb = image.crop_imm(x, y, square, square).to_rgb8();
    let resized = image::imageops::resize(&rgb, 256, 256, FilterType::Lanczos3);
    let mut rgba = Vec::with_capacity(ART_BYTES);
    for pixel in resized.pixels() {
        rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
    }
    rgba
}

fn fetch_art(url: &str) -> io::Result<Vec<u8>> {
    // No automatic redirects: every hop must independently pass the HTTPS check.
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(FETCH_TIMEOUT)
        .build();
    let mut url = url.to_owned();
    let mut response = None;
    for _ in 0..=3 {
        let parsed = https_art_url(&url).ok_or_else(|| io::Error::other("non-HTTPS cover URL"))?;
        match agent.get(&parsed).call() {
            Ok(reply) => {
                response = Some(reply);
                break;
            }
            Err(ureq::Error::Status(code, reply)) if (300..400).contains(&code) => {
                let location = reply
                    .header("Location")
                    .ok_or_else(|| io::Error::other("cover redirect without Location"))?;
                url = Url::parse(&parsed)
                    .and_then(|base| base.join(location))
                    .map_err(io::Error::other)?
                    .to_string();
            }
            Err(error) => return Err(io::Error::other(error)),
        }
    }
    let reply = response.ok_or_else(|| io::Error::other("too many cover redirects"))?;
    let mut bytes = Vec::new();
    reply
        .into_reader()
        .take(MAX_DOWNLOAD + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_DOWNLOAD {
        return Err(io::Error::other("cover exceeds download limit"));
    }
    let format = image::guess_format(&bytes).map_err(io::Error::other)?;
    if !matches!(format, ImageFormat::Png | ImageFormat::Jpeg) {
        return Err(io::Error::other("cover is not PNG or JPEG"));
    }
    let mut reader = ImageReader::with_format(io::Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().map_err(io::Error::other)?;
    Ok(cover_pixels(&image))
}

struct ArtJob {
    identity: ArtIdentity,
    url: String,
}

struct ArtResult {
    identity: ArtIdentity,
    pixels: io::Result<Vec<u8>>,
}

#[derive(Default)]
struct ArtShared {
    pending: Option<ArtJob>,
    completed: Option<ArtResult>,
    closed: bool,
}

struct Art {
    shared: Arc<(Mutex<ArtShared>, Condvar)>,
    worker: Option<JoinHandle<()>>,
    current: Option<ArtIdentity>,
    token: u64,
    next_token: u64,
}

impl Art {
    fn new() -> Self {
        let shared = Arc::new((Mutex::new(ArtShared::default()), Condvar::new()));
        let worker_shared = Arc::clone(&shared);
        let worker = thread::spawn(move || loop {
            let job = {
                let (lock, wake) = &*worker_shared;
                let mut shared = lock.lock().unwrap();
                while shared.pending.is_none() && !shared.closed {
                    shared = wake.wait(shared).unwrap();
                }
                if shared.closed {
                    return;
                }
                shared.pending.take().unwrap()
            };
            let pixels = fetch_art(&job.url);
            let (lock, _) = &*worker_shared;
            let mut shared = lock.lock().unwrap();
            if shared.closed {
                return;
            }
            shared.completed = Some(ArtResult {
                identity: job.identity,
                pixels,
            });
        });
        Self {
            shared,
            worker: Some(worker),
            current: None,
            token: 0,
            next_token: 0,
        }
    }

    fn update(&mut self, identity: Option<ArtIdentity>, folder: &Path) -> io::Result<u64> {
        if self.current != identity {
            self.token = 0;
            self.current = identity.clone();
            let (lock, wake) = &*self.shared;
            let mut shared = lock.lock().unwrap();
            shared.completed = None;
            shared.pending = identity
                .and_then(|identity| identity.url.clone().map(|url| ArtJob { identity, url }));
            wake.notify_one();
        }
        let result = self.shared.0.lock().unwrap().completed.take();
        if let Some(result) = result {
            if Some(&result.identity) == self.current.as_ref() {
                match result.pixels {
                    Ok(pixels) => {
                        let token = self
                            .next_token
                            .checked_add(1)
                            .ok_or_else(|| io::Error::other("cover token exhausted"))?;
                        let tmp = folder.join("art.tmp");
                        let mut file = fs::File::create(&tmp)?;
                        file.write_all(&token.to_le_bytes())?;
                        file.write_all(&pixels)?;
                        drop(file);
                        fs::rename(tmp, folder.join("art"))?;
                        self.next_token = token;
                        self.token = token;
                    }
                    Err(error) => eprintln!("Spotify: cover unavailable: {error}"),
                }
            }
        }
        Ok(self.token)
    }
}

impl Drop for Art {
    fn drop(&mut self) {
        let (lock, wake) = &*self.shared;
        lock.lock().unwrap().closed = true;
        wake.notify_one();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn pactl(args: &[&str]) -> io::Result<String> {
    let output = Command::new("pactl").args(args).output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "pactl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn objects(kind: &str) -> io::Result<Vec<Value>> {
    let json = pactl(&["-f", "json", "list", kind])?;
    serde_json::from_str(&json).map_err(io::Error::other)
}

fn streams() -> io::Result<HashMap<u32, u32>> {
    let mut result = HashMap::new();
    for stream in objects("sink-inputs")? {
        let props = &stream["properties"];
        if ["application.process.binary", "application.name"]
            .iter()
            .any(|key| {
                props[*key]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case("spotify"))
            })
        {
            if let (Some(index), Some(sink)) = (stream["index"].as_u64(), stream["sink"].as_u64()) {
                if let (Ok(index), Ok(sink)) = (u32::try_from(index), u32::try_from(sink)) {
                    result.insert(index, sink);
                }
            }
        }
    }
    Ok(result)
}

struct Audio {
    path: PathBuf,
    name: String,
    module: Option<String>,
    sink: Option<u32>,
    reader: Option<Child>,
    pump: Option<JoinHandle<()>>,
    last: Arc<AtomicU64>,
    started: Instant,
    routes: HashMap<u32, u32>,
    check: Instant,
    failed: bool,
}

impl Audio {
    fn new(folder: &Path) -> io::Result<Self> {
        let path = folder.join("audio");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)?;
        file.set_len((4 + SLOTS * BLOCK) as u64)?;
        Ok(Self {
            path,
            name: format!("larp_spotify_{}", std::process::id()),
            module: None,
            sink: None,
            reader: None,
            pump: None,
            last: Arc::new(AtomicU64::new(0)),
            started: Instant::now(),
            routes: HashMap::new(),
            check: Instant::now(),
            failed: false,
        })
    }

    fn start(&mut self) -> io::Result<()> {
        let name = format!("sink_name={}", self.name);
        self.module = Some(pactl(&[
            "load-module",
            "module-null-sink",
            &name,
            "rate=48000",
            "channels=2",
            "sink_properties=device.description=LarpSpotify",
        ])?);
        let sink = objects("sinks")?
            .into_iter()
            .find(|s| s["name"] == self.name)
            .and_then(|s| s["index"].as_u64())
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| io::Error::other("virtual output not found"))?;
        self.sink = Some(sink);
        self.ensure_not_default()?;
        let file = OpenOptions::new().read(true).write(true).open(&self.path)?;
        let mut ring = unsafe { MmapMut::map_mut(&file)? };
        let initial_seq = u32::from_le_bytes(ring[..4].try_into().expect("ring counter"));
        let mut reader = Command::new("parec")
            .args([
                "--raw",
                "--format=s16le",
                "--channels=2",
                "--rate=48000",
                "--latency-msec=40",
                &format!("--device={}.monitor", self.name),
                "--property=object.linger=false",
                "--property=node.dont-reconnect=true",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut pipe = reader
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("parec stdout unavailable"))?;
        self.started = Instant::now();
        self.last.store(0, Ordering::Relaxed);
        let last = Arc::clone(&self.last);
        let started = self.started;
        self.pump = Some(thread::spawn(move || {
            let mut block = [0; BLOCK];
            let mut seq = initial_seq;
            while pipe.read_exact(&mut block).is_ok() {
                let offset = 4 + (seq as usize % SLOTS) * BLOCK;
                ring[offset..offset + BLOCK].copy_from_slice(&block);
                seq = seq.wrapping_add(1);
                ring[..4].copy_from_slice(&seq.to_le_bytes());
                last.store(
                    started.elapsed().as_millis().min(u64::MAX as u128) as u64 + 1,
                    Ordering::Relaxed,
                );
            }
        }));
        self.reader = Some(reader);
        Ok(())
    }

    fn ensure_not_default(&self) -> io::Result<()> {
        if pactl(&["get-default-sink"])? == self.name {
            Err(io::Error::other("virtual output became default"))
        } else {
            Ok(())
        }
    }

    fn update(&mut self, wanted: bool) -> bool {
        if !wanted {
            self.close();
            self.failed = false;
            return false;
        }
        if self.failed || Instant::now() < self.check {
            return !self.failed && !self.routes.is_empty();
        }
        self.check = Instant::now() + Duration::from_millis(800);
        let result = (|| -> io::Result<bool> {
            let current = streams()?;
            if current.is_empty() {
                self.close();
                return Ok(false);
            }
            if self.module.is_none() {
                self.start()?;
            }
            self.ensure_not_default()?;
            if self
                .reader
                .as_mut()
                .is_some_and(|r| r.try_wait().ok().flatten().is_some())
                || self.started.elapsed().as_millis() as u64
                    > self.last.load(Ordering::Relaxed).saturating_add(1501)
            {
                return Err(io::Error::other("monitor unavailable"));
            }
            let sink = self
                .sink
                .ok_or_else(|| io::Error::other("missing virtual output"))?;
            for (index, original) in current {
                if original != sink {
                    if self.routes.contains_key(&index) {
                        return Err(io::Error::other("output changed manually"));
                    }
                    pactl(&["move-sink-input", &index.to_string(), &sink.to_string()])?;
                    self.routes.insert(index, original);
                    println!("VI Radio: Spotify → PipeWire → GTA");
                }
            }
            Ok(!self.routes.is_empty())
        })();
        match result {
            Ok(active) => active,
            Err(error) => {
                eprintln!("Spotify: falling back to desktop output: {error}");
                self.close();
                self.failed = true;
                false
            }
        }
    }

    fn close(&mut self) {
        if let Some(mut reader) = self.reader.take() {
            let _ = reader.kill();
            let _ = reader.wait();
        }
        if let Some(pump) = self.pump.take() {
            let _ = pump.join();
        }
        if let Some(module) = self.module.take() {
            if let (Some(sink), Ok(current)) = (self.sink, streams()) {
                for (index, original) in &self.routes {
                    // Never override a stream subsequently moved by the user.
                    if current.get(index) == Some(&sink) {
                        if let Err(error) =
                            pactl(&["move-sink-input", &index.to_string(), &original.to_string()])
                        {
                            eprintln!("Spotify: restoring output: {error}");
                        }
                    }
                }
            }
            if let Err(error) = pactl(&["unload-module", &module]) {
                eprintln!("Spotify: unloading virtual output: {error}");
            }
        }
        self.routes.clear();
        self.sink = None;
        self.check = Instant::now();
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.close();
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Request {
    play: bool,
    feed: bool,
    next: i64,
    previous: i64,
    art: bool,
}

fn request(path: &Path) -> io::Result<Option<Request>> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if SystemTime::now()
        .duration_since(metadata.modified()?)
        .unwrap_or_default()
        > HEARTBEAT
    {
        return Ok(None);
    }
    let text = fs::read_to_string(path)?;
    let fields: Vec<_> = text.split_whitespace().collect();
    if fields.len() != 4 && fields.len() != 5 {
        return Err(io::Error::other("invalid request"));
    }
    let values: Vec<i64> = fields
        .iter()
        .map(|s| s.parse::<i64>().map_err(io::Error::other))
        .collect::<io::Result<_>>()?;
    Ok(Some(Request {
        play: values[0] != 0,
        feed: values[1] != 0,
        next: values[2],
        previous: values[3],
        art: values.get(4).is_some_and(|v| *v != 0),
    }))
}

struct Radio {
    folder: PathBuf,
    bus: Connection,
    audio: Audio,
    art: Art,
    requested: Option<bool>,
    commands: (i64, i64),
    retry_at: Instant,
}

impl Radio {
    fn new(folder: PathBuf) -> Result<Self, Box<dyn std::error::Error>> {
        let bus = Connection::session()?;
        Ok(Self {
            audio: Audio::new(&folder)?,
            art: Art::new(),
            bus,
            folder,
            requested: None,
            commands: (0, 0),
            retry_at: Instant::now(),
        })
    }

    fn player(&self) -> zbus::Result<Proxy<'_>> {
        Proxy::new(&self.bus, DEST, OBJECT, PLAYER)
    }

    fn stop(&mut self) {
        if self.art.current.is_some() {
            let tmp = self.folder.join("state.tmp");
            if let Err(error) = fs::write(&tmp, b"0\n\n\n0\n")
                .and_then(|()| fs::rename(tmp, self.folder.join("state")))
            {
                eprintln!("Spotify: clearing state: {error}");
            }
        }
        let _ = self.art.update(None, &self.folder);
        if self.requested == Some(true) {
            if let Ok(player) = self.player() {
                if let Err(error) = player.call_method("Pause", &()) {
                    eprintln!("Spotify: pause on stop failed: {error}");
                }
            }
        }
        self.audio.update(false);
        // Moving the stream back to the desktop can cause Spotify to resume it.
        if self.requested == Some(true) {
            if let Ok(player) = self.player() {
                if let Err(error) = player.call_method("Pause", &()) {
                    eprintln!("Spotify: pause after restoring output failed: {error}");
                }
            }
        }
        self.requested = None;
    }

    fn tick(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let Some(req) = request(&self.folder.join("request"))? else {
            self.stop();
            return Ok(());
        };
        let player = Proxy::new(&self.bus, DEST, OBJECT, PLAYER)?;
        let playing: String = player.get_property("PlaybackStatus")?;
        let playing = playing == "Playing";
        let metadata: HashMap<String, OwnedValue> = player.get_property("Metadata")?;
        if req.play {
            if !playing && Instant::now() >= self.retry_at {
                player.call_method("Play", &())?;
                self.retry_at = Instant::now() + Duration::from_secs(1);
            }
            // A paused Spotify may retain a sink-input and move it back to its
            // desktop output during Play. Route only after it reports Playing.
            self.audio.update(req.feed && playing);
            for (old, new, method) in [
                (self.commands.0, req.next, "Next"),
                (self.commands.1, req.previous, "Previous"),
            ] {
                for _ in 0..new.saturating_sub(old).min(5) {
                    player.call_method(method, &())?;
                }
            }
        } else {
            if self.requested != Some(false) && playing {
                player.call_method("Pause", &())?;
            }
            self.audio.update(false);
            if self.requested == Some(true) {
                player.call_method("Pause", &())?;
            }
            self.retry_at = Instant::now();
        }
        drop(player);
        self.requested = Some(req.play);
        self.commands = (req.next, req.previous);
        let title = metadata
            .get("xesam:title")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("");
        let artists = metadata
            .get("xesam:artist")
            .and_then(|v| Vec::<String>::try_from(v.clone()).ok())
            .unwrap_or_default()
            .join(", ");
        let identity = ArtIdentity {
            track: metadata
                .get("mpris:trackid")
                .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok())
                .map(|v| v.to_string())
                .unwrap_or_default(),
            title: title.to_owned(),
            artists: artists.clone(),
            url: metadata
                .get("mpris:artUrl")
                .and_then(|v| <&str>::try_from(v).ok())
                .and_then(https_art_url),
        };
        let token = self.art.update(req.art.then_some(identity), &self.folder)?;
        let state = format!(
            "{}\n{}\n{}\n{}\n",
            u8::from(playing),
            clean(title),
            clean(&artists),
            token
        );
        let tmp = self.folder.join("state.tmp");
        fs::File::create(&tmp)?.write_all(state.as_bytes())?;
        fs::rename(tmp, self.folder.join("state"))?;
        Ok(())
    }
}

impl Drop for Radio {
    fn drop(&mut self) {
        self.stop();
    }
}

fn clean(text: &str) -> String {
    text.lines().collect::<Vec<_>>().join(" ")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os();
    let program = args.next().unwrap_or_default();
    let Some(folder) = args.next() else {
        return Err(format!("Usage: {} BRIDGE_DIRECTORY", program.to_string_lossy()).into());
    };
    if args.next().is_some() {
        return Err("expected exactly one bridge directory".into());
    }
    let folder = PathBuf::from(folder);
    if !folder.is_dir() {
        return Err(format!("not a bridge directory: {}", folder.display()).into());
    }
    let shutdown = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&shutdown))?;
    signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&shutdown))?;
    let mut radio = Radio::new(folder.clone())?;
    fs::write(folder.join("ready"), b"1")?;
    let started = Instant::now();
    let mut seen_request = false;
    let mut last_live = Instant::now();
    let mut last_heartbeat = Instant::now();
    let mut last_error = String::new();
    let mut last_error_at = Instant::now() - Duration::from_secs(6);
    while !shutdown.load(Ordering::Relaxed) {
        match radio.tick() {
            Ok(()) => last_error.clear(),
            Err(error) => {
                let message = error.to_string();
                if message != last_error || last_error_at.elapsed() >= Duration::from_secs(5) {
                    eprintln!("VI Radio: {message}");
                    last_error = message;
                    last_error_at = Instant::now();
                }
                // Lost MPRIS or malformed heartbeat must not leave Spotify routed.
                radio.stop();
            }
        }
        let live = request(&radio.folder.join("request"))
            .ok()
            .flatten()
            .is_some();
        seen_request |= live;
        if live {
            last_live = Instant::now();
        }
        if last_heartbeat.elapsed() >= Duration::from_secs(1) {
            fs::write(folder.join("ready"), b"1")?;
            last_heartbeat = Instant::now();
        }
        if folder.join("stop").exists()
            || (!live
                && ((seen_request && last_live.elapsed() > EXIT_AFTER_SILENCE)
                    || (!seen_request && started.elapsed() > FIRST_REQUEST_WAIT)))
        {
            break;
        }
        thread::sleep(TICK);
    }
    drop(radio); // restore the Spotify stream before removing the shared files
    for file in [
        "request",
        "request.tmp",
        "state",
        "state.tmp",
        "art",
        "art.tmp",
        "audio",
        "ready",
        "stop",
        "vi_radio_host",
    ] {
        let _ = fs::remove_file(folder.join(file));
    }
    let _ = fs::remove_dir(folder);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    #[test]
    fn only_https_cover_urls() {
        assert!(https_art_url("https://example.org/a.jpg").is_some());
        for url in [
            "http://example.org/a",
            "file:///tmp/a",
            "https://user@example.org/a",
            "https://",
            "data:image/png;base64,AA",
        ] {
            assert!(https_art_url(url).is_none(), "{url}");
        }
    }

    #[test]
    fn crops_center_and_flattens_alpha() {
        let mut image = RgbaImage::new(6, 2);
        for y in 0..2 {
            for x in 0..6 {
                image.put_pixel(
                    x,
                    y,
                    if x < 2 {
                        Rgba([255, 0, 0, 0])
                    } else if x < 4 {
                        Rgba([0, 200, 0, 12])
                    } else {
                        Rgba([0, 0, 255, 255])
                    },
                );
            }
        }
        let pixels = cover_pixels(&DynamicImage::ImageRgba8(image));
        assert_eq!(pixels.len(), ART_BYTES);
        for pixel in pixels.chunks_exact(4) {
            assert_eq!(pixel, &[0, 200, 0, 255]);
        }
    }

    #[test]
    fn cover_token_resets_and_is_monotonic() {
        let folder = std::env::temp_dir().join(format!("vi-radio-art-test-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let mut art = Art::new();
        let identity = ArtIdentity {
            track: "/one".into(),
            title: "Song".into(),
            artists: "Artist".into(),
            url: None,
        };
        assert_eq!(art.update(Some(identity.clone()), &folder).unwrap(), 0);
        let pixels = vec![42; ART_BYTES];
        art.shared.0.lock().unwrap().completed = Some(ArtResult {
            identity: identity.clone(),
            pixels: Ok(pixels.clone()),
        });
        assert_eq!(art.update(Some(identity.clone()), &folder).unwrap(), 1);
        let bytes = fs::read(folder.join("art")).unwrap();
        assert_eq!(bytes.len(), 8 + ART_BYTES);
        assert_eq!(&bytes[..8], &1u64.to_le_bytes());
        assert_eq!(&bytes[8..], pixels);
        let next = ArtIdentity {
            track: "/two".into(),
            ..identity.clone()
        };
        assert_eq!(art.update(Some(next.clone()), &folder).unwrap(), 0);
        art.shared.0.lock().unwrap().completed = Some(ArtResult {
            identity,
            pixels: Ok(vec![0; ART_BYTES]),
        });
        assert_eq!(art.update(Some(next.clone()), &folder).unwrap(), 0);
        art.shared.0.lock().unwrap().completed = Some(ArtResult {
            identity: next.clone(),
            pixels: Ok(vec![1; ART_BYTES]),
        });
        assert_eq!(art.update(Some(next), &folder).unwrap(), 2);
        assert_eq!(art.update(None, &folder).unwrap(), 0);
        drop(art);
        fs::remove_file(folder.join("art")).unwrap();
        fs::remove_dir(folder).unwrap();
    }

    #[test]
    fn parses_request_and_expires_heartbeat() {
        let dir = std::env::temp_dir().join(format!("vi-radio-host-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("request");
        fs::write(&path, "1 0 12 3\n").unwrap();
        assert_eq!(
            request(&path).unwrap(),
            Some(Request {
                play: true,
                feed: false,
                next: 12,
                previous: 3,
                art: false,
            })
        );
        fs::write(&path, "1 1 12 3 1").unwrap();
        assert!(request(&path).unwrap().unwrap().art);
        fs::write(&path, "1 0 2").unwrap();
        assert!(request(&path).is_err());
        fs::remove_file(&path).unwrap();
        fs::remove_dir(&dir).unwrap();
        assert_eq!(request(&path).unwrap(), None);
    }
}
