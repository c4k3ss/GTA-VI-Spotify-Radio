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
#[cfg(not(test))]
use memmap2::MmapRaw;
use serde_json::Value;
use url::Url;
use zbus::{
    blocking::{Connection, Proxy},
    zvariant::{OwnedObjectPath, OwnedValue},
};

#[allow(dead_code)]
#[path = "../../../../asi/src/log_support.rs"]
mod log_support;
#[allow(dead_code)]
#[path = "../../../../asi/src/linux_pause.rs"]
mod pause_policy;
use pause_policy::{Action, Playback};
#[cfg(test)]
#[allow(dead_code)]
#[path = "../../../../asi/src/pause_snapshot.rs"]
mod pause_snapshot;
#[cfg(test)]
#[allow(dead_code)]
#[path = "../../../../asi/src/linux_paths.rs"]
mod linux_paths;
#[cfg(test)]
#[allow(dead_code)]
#[path = "../../../../asi/src/linux_state.rs"]
mod linux_state;
mod handoff;
use handoff::{Handoff, Step};
mod volume_guard;
use volume_guard::{Identity, RecoveryPolicy, VolumeJournal};
#[path = "../../../../asi/src/audio_ring.rs"]
mod audio_ring;
#[cfg(not(test))]
use audio_ring::BLOCK;

const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const DEST: &str = "org.mpris.MediaPlayer2.spotify";
const OBJECT: &str = "/org/mpris/MediaPlayer2";
const TICK: Duration = Duration::from_millis(150);
const VOLUME_CONFIRM_TIMEOUT: Duration = Duration::from_secs(3);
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
    #[cfg(test)]
    {
        handoff_tests::mock_pactl(args)
            .unwrap_or_else(|| Err(io::Error::other("pactl called outside test fixture")))
    }
    #[cfg(not(test))]
    pactl_command(args)
}

#[cfg(not(test))]
fn pactl_command(args: &[&str]) -> io::Result<String> {
    let mut child = Command::new("pactl")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Drain both pipes while waiting, including large JSON stream lists.
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out = thread::spawn(move || {
        let mut b = Vec::new();
        stdout.read_to_end(&mut b).map(|_| b)
    });
    let err = thread::spawn(move || {
        let mut b = Vec::new();
        stderr.read_to_end(&mut b).map(|_| b)
    });
    let deadline = Instant::now() + Duration::from_millis(600);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        thread::sleep(Duration::from_millis(5));
    };
    let stdout = out
        .join()
        .map_err(|_| io::Error::other("pactl stdout reader failed"))??;
    let stderr = err
        .join()
        .map_err(|_| io::Error::other("pactl stderr reader failed"))??;
    let status =
        status.ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "pactl timed out"))?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "pactl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&stdout).trim().to_owned())
}

fn objects(kind: &str) -> io::Result<Vec<Value>> {
    let json = pactl(&["-f", "json", "list", kind])?;
    serde_json::from_str(&json).map_err(io::Error::other)
}

fn index(value: &Value) -> Option<u32> {
    value
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .or_else(|| value.as_str()?.parse().ok())
}

fn spotify(stream: &Value) -> bool {
    ["application.process.binary", "application.name"]
        .iter()
        .any(|key| {
            stream["properties"][*key]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case("spotify"))
        })
}

fn streams() -> io::Result<HashMap<u32, u32>> {
    let mut result = HashMap::new();
    for stream in objects("sink-inputs")? {
        if spotify(&stream) {
            let at = index(&stream["index"])
                .ok_or_else(|| io::Error::other("invalid Spotify stream index"))?;
            let sink = index(&stream["sink"])
                .ok_or_else(|| io::Error::other("invalid Spotify stream sink"))?;
            result.insert(at, sink);
        }
    }
    Ok(result)
}

struct Audio {
    #[cfg_attr(test, allow(dead_code))]
    path: PathBuf,
    name: String,
    module: Option<String>,
    sink: Option<u32>,
    reader: Option<Child>,
    pump: Option<JoinHandle<()>>,
    last: Arc<AtomicU64>,
    noise: Arc<AtomicU64>,
    started: Instant,
    routes: HashMap<u32, u32>,
    check: Instant,
    failed: bool,
    // Only mutes applied by handback, with the expected desktop sink.
    guarded: HashMap<u32, u32>,
    handoff: Option<Handoff>,
    pause_retry: Instant,
    pause_backoff: Duration,
    close_retry: Instant,
    close_warned: bool,
    startup_mutes: HashMap<u32, u32>,
    last_output: Option<u32>,
}

impl Audio {
    fn new(folder: &Path) -> io::Result<Self> {
        let path = folder.join("audio");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        match file.metadata()?.len() {
            0 => file.set_len(audio_ring::BYTES as u64)?,
            size if size == audio_ring::BYTES as u64 => {}
            _ => return Err(io::Error::other("existing audio ring has an invalid size")),
        }
        Ok(Self {
            path,
            name: format!("larp_spotify_{}", std::process::id()),
            module: None,
            sink: None,
            reader: None,
            pump: None,
            last: Arc::new(AtomicU64::new(0)),
            noise: Arc::new(AtomicU64::new(0)),
            started: Instant::now(),
            routes: HashMap::new(),
            check: Instant::now(),
            failed: false,
            guarded: HashMap::new(),
            handoff: None,
            pause_retry: Instant::now(),
            pause_backoff: Duration::from_secs(1),
            close_retry: Instant::now(),
            close_warned: false,
            startup_mutes: HashMap::new(),
            last_output: None,
        })
    }

    fn start(&mut self) -> io::Result<()> {
        if self.module.is_none() {
            let name = format!("sink_name={}", self.name);
            self.module = Some(pactl(&[
                "load-module",
                "module-null-sink",
                &name,
                "rate=48000",
                "channels=2",
                "sink_properties=device.description=LarpSpotify",
            ])?);
        }
        let sink = objects("sinks")?
            .into_iter()
            .find(|s| s["name"] == self.name)
            .and_then(|s| index(&s["index"]))
            .ok_or_else(|| io::Error::other("virtual output not found"))?;
        self.sink = Some(sink);
        self.ensure_not_default()?;
        if !self.capture_alive() {
            self.start_capture()?;
        }
        Ok(())
    }

    fn capture_alive(&mut self) -> bool {
        #[cfg(test)]
        if let Some(alive) = handoff_tests::mock_capture_alive() {
            return alive;
        }
        self.reader
            .as_mut()
            .is_some_and(|r| r.try_wait().ok() == Some(None))
            && self.started.elapsed().as_millis() as u64
                <= self.last.load(Ordering::Relaxed).saturating_add(1501)
    }

    fn start_capture(&mut self) -> io::Result<()> {
        self.stop_capture();
        #[cfg(test)]
        {
            if !handoff_tests::mock_start_capture() {
                return Err(io::Error::other("capture called outside test fixture"));
            }
            self.started = Instant::now();
            self.last.store(1, Ordering::Relaxed);
            Ok(())
        }
        #[cfg(not(test))]
        self.start_capture_process()
    }

    #[cfg(not(test))]
    fn start_capture_process(&mut self) -> io::Result<()> {
        let file = OpenOptions::new().read(true).write(true).open(&self.path)?;
        let mapping = MmapRaw::map_raw(&file)?;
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
        self.noise.store(0, Ordering::Relaxed);
        let last = Arc::clone(&self.last);
        let noise = Arc::clone(&self.noise);
        let started = self.started;
        self.pump = Some(thread::spawn(move || {
            let ring = unsafe { audio_ring::Ring::from_raw(mapping.as_ptr()) };
            let mut block = [0; BLOCK];
            while pipe.read_exact(&mut block).is_ok() {
                if block.iter().any(|byte| *byte != 0) {
                    noise.store(
                        started.elapsed().as_millis().min(u64::MAX as u128) as u64 + 1,
                        Ordering::Relaxed,
                    );
                }
                unsafe { ring.publish(&block); }
                last.store(
                    started.elapsed().as_millis().min(u64::MAX as u128) as u64 + 1,
                    Ordering::Relaxed,
                );
            }
            drop(mapping);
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

    fn original_output(&self, output: u32) -> io::Result<u32> {
        let sinks = objects("sinks")?;
        let name = sinks
            .iter()
            .find(|s| index(&s["index"]) == Some(output))
            .and_then(|s| s["name"].as_str())
            .ok_or_else(|| io::Error::other("Spotify original output unavailable"))?;
        if name.starts_with("larp_spotify_") {
            return Err(io::Error::other(
                "Spotify is on a private output from another helper; retaining protection, recover manually",
            ));
        }
        Ok(output)
    }

    /// Acquire while muted, including a retained/corked input before Play.
    /// During the short, volume-gated Play transaction only, tolerate Spotify
    /// restoring its *known original* output. A different user output is never
    /// overridden. Outside this transaction update() still rejects any move.
    fn prepare_startup(&mut self, allow_original_restore: bool) -> io::Result<(bool, bool, bool)> {
        self.start()?;
        let sink = self
            .sink
            .ok_or_else(|| io::Error::other("missing virtual output"))?;
        let current = objects("sink-inputs")?;
        let mut found = false;
        let mut moved = false;
        for stream in current.iter().filter(|s| spotify(s)) {
            let at =
                index(&stream["index"]).ok_or_else(|| io::Error::other("invalid stream index"))?;
            let output =
                index(&stream["sink"]).ok_or_else(|| io::Error::other("invalid stream sink"))?;
            let original = match self.routes.get(&at).copied() {
                Some(original)
                    if output == sink || allow_original_restore && output == original =>
                {
                    original
                }
                Some(_) => return Err(io::Error::other("startup output changed manually")),
                None if output == sink => self
                    .last_output
                    .ok_or_else(|| io::Error::other("unowned Spotify input on virtual output"))?,
                None => self.original_output(output)?,
            };
            let muted = stream["mute"]
                .as_bool()
                .ok_or_else(|| io::Error::other("missing stream mute state"))?;
            found = true;
            self.routes.insert(at, original);
            self.last_output = Some(original);
            if !muted {
                self.startup_mutes.insert(at, original);
                pactl(&["set-sink-input-mute", &at.to_string(), "1"])?;
            }
            if output != sink {
                pactl(&["move-sink-input", &at.to_string(), &sink.to_string()])?;
                moved = true;
            }
        }
        let after = streams()?;
        let ready = found
            && !after.is_empty()
            && after
                .iter()
                .all(|(at, output)| *output == sink && self.routes.contains_key(at));
        if ready {
            self.failed = false;
        }
        Ok((!found, ready, moved))
    }

    fn release_startup_mutes(&mut self) -> io::Result<()> {
        let current = streams()?;
        if current.is_empty()
            || current
                .iter()
                .any(|(at, output)| Some(*output) != self.sink || !self.routes.contains_key(at))
        {
            return Err(io::Error::other("startup routing changed before unmute"));
        }
        for at in self.startup_mutes.keys() {
            if current.get(at) == self.sink.as_ref() {
                pactl(&["set-sink-input-mute", &at.to_string(), "0"])?;
            }
        }
        self.startup_mutes.clear();
        Ok(())
    }

    fn update(&mut self, wanted: bool) -> bool {
        if !wanted {
            self.begin_handoff();
            if self.handoff.is_none() {
                self.close();
                self.failed = false;
            }
            return false;
        }
        if self.failed || Instant::now() < self.check {
            return !self.failed && !self.routes.is_empty();
        }
        self.check = Instant::now() + Duration::from_millis(800);
        let result = (|| -> io::Result<bool> {
            let current = objects("sink-inputs")?;
            let current: Vec<_> = current.iter().filter(|s| spotify(s)).collect();
            if current.is_empty() {
                // A corked Spotify can remove its stream and later recreate it.
                // Do not unload an owned sink as a side effect of that gap.
                return Ok(false);
            }
            if self.module.is_none() {
                self.start()?;
            }
            self.ensure_not_default()?;
            if !self.capture_alive() {
                // A retained sink is reusable. Restart only its monitor, never
                // create another same-name module or abandon route ownership.
                self.start_capture()?;
            }
            let sink = self
                .sink
                .ok_or_else(|| io::Error::other("missing virtual output"))?;
            for stream in current {
                let index = index(&stream["index"])
                    .ok_or_else(|| io::Error::other("invalid Spotify stream index"))?;
                let original = crate::index(&stream["sink"])
                    .ok_or_else(|| io::Error::other("invalid Spotify stream sink"))?;
                if original != sink {
                    if self.routes.contains_key(&index) {
                        return Err(io::Error::other("output changed manually"));
                    }
                    let original = self.original_output(original)?;
                    let muted = stream["mute"].as_bool()
                        .ok_or_else(|| io::Error::other("missing stream mute state"))?;
                    // Own the route/mute before issuing commands: a lost reply
                    // must still leave enough state for protected handback.
                    self.routes.insert(index, original);
                    self.last_output = Some(original);
                    if !muted {
                        self.startup_mutes.insert(index, original);
                        pactl(&["set-sink-input-mute", &index.to_string(), "1"])?;
                    }
                    pactl(&["move-sink-input", &index.to_string(), &sink.to_string()])?;
                    println!("VI Radio: Spotify → PipeWire → GTA");
                }
            }
            if !self.startup_mutes.is_empty() {
                self.release_startup_mutes()?;
            }
            Ok(!self.routes.is_empty())
        })();
        match result {
            Ok(active) => active,
            Err(error) => {
                eprintln!("Spotify: retaining isolated output after routing failure: {error}");
                self.failed = true;
                false
            }
        }
    }

    fn stop_capture(&mut self) {
        #[cfg(test)]
        handoff_tests::mock_stop_capture();
        if let Some(mut reader) = self.reader.take() {
            let _ = reader.kill();
            let _ = reader.wait();
        }
        if let Some(pump) = self.pump.take() {
            let _ = pump.join();
        }
    }

    fn close(&mut self) -> bool {
        self.close_inner(false)
    }

    fn close_inner(&mut self, final_attempt: bool) -> bool {
        if !final_attempt && Instant::now() < self.close_retry {
            return false;
        }
        self.close_retry = Instant::now() + Duration::from_secs(1);
        if let Some(module) = self.module.as_ref() {
            if self.sink.is_none() {
                // Module loading may have succeeded before sink discovery failed.
                // Resolve it now, but never unload from missing/ambiguous evidence.
                self.sink = objects("sinks").ok().and_then(|sinks| {
                    let mut owned = sinks.iter().filter(|s| {
                        s["name"] == self.name
                            && index(&s["owner_module"]).map(|n| n.to_string()).as_ref() == Some(module)
                    });
                    let sink = owned.next().and_then(|s| index(&s["index"]))?;
                    owned.next().is_none().then_some(sink)
                });
            }
            // Unloading implicitly moves any remaining inputs to the desktop.
            // Never use that as a fallback for a failed/partial handback.
            match (self.sink, objects("sink-inputs")) {
                (Some(sink), Ok(inputs))
                    if !inputs
                        .iter()
                        .any(|s| index(&s["sink"]).is_none_or(|at| at == sink)) => {}
                _ => {
                    if !self.close_warned {
                        eprintln!("Spotify: virtual output still occupied/unavailable; retaining capture for retry");
                        self.close_warned = true;
                    }
                    return false;
                }
            }
            if let Err(error) = pactl(&["unload-module", module]) {
                eprintln!("Spotify: unloading virtual output: {error}");
                return false;
            }
            self.module = None;
        }
        self.stop_capture();
        self.routes.clear();
        self.sink = None;
        self.check = Instant::now();
        self.close_warned = false;
        true
    }

    fn begin_handoff(&mut self) {
        if self.handoff.is_none() && (!self.routes.is_empty() || !self.guarded.is_empty()) {
            self.handoff = Some(Handoff::new(self.started.elapsed()));
            self.pause_retry = Instant::now();
            self.pause_backoff = Duration::from_secs(1);
            println!("VI Radio: pausing Spotify before output handback");
        }
    }

    /// Mute before moving, never after: moving itself may make Spotify resume.
    /// Retain already-muted streams as muted and never undo a manual output move.
    fn move_muted(&mut self) -> io::Result<()> {
        let current = objects("sink-inputs")?;
        for stream in current {
            if !spotify(&stream) {
                continue;
            }
            let Some(index) = index(&stream["index"]) else {
                continue;
            };
            let Some(original) = self.routes.get(&index).copied() else {
                continue;
            };
            if crate::index(&stream["sink"]) != self.sink {
                if self.startup_mutes.remove(&index).is_some()
                    && crate::index(&stream["sink"]) == Some(original)
                {
                    self.guarded.insert(index, original);
                }
                continue;
            }
            // Missing mute information is not permission to restore audibly.
            let muted = stream["mute"]
                .as_bool()
                .ok_or_else(|| io::Error::other("missing stream mute state"))?;
            if !muted {
                self.guarded.insert(index, original);
                pactl(&["set-sink-input-mute", &index.to_string(), "1"])?;
            }
            if self.startup_mutes.remove(&index).is_some() {
                self.guarded.insert(index, original);
            }
            pactl(&["move-sink-input", &index.to_string(), &original.to_string()])?;
        }
        Ok(())
    }

    fn release_guards(&mut self) -> io::Result<()> {
        let current = streams()?;
        if self
            .sink
            .is_some_and(|sink| self.routes.keys().any(|at| current.get(at) == Some(&sink)))
        {
            return Err(io::Error::other(
                "Spotify returned to private output before mute release",
            ));
        }
        let mut done = Vec::new();
        for (&index, &expected) in &self.guarded {
            if current.get(&index) == Some(&expected) {
                pactl(&["set-sink-input-mute", &index.to_string(), "0"])?;
            }
            done.push(index);
        }
        for index in done {
            self.guarded.remove(&index);
        }
        Ok(())
    }

    fn handoff_tick(&mut self, player: Option<&Proxy<'_>>, paused: Option<bool>) -> io::Result<()> {
        self.begin_handoff();
        let Some(handoff) = self.handoff.as_mut() else {
            // No owned stream: unloading an unused sink cannot expose Spotify.
            if self.routes.is_empty() && self.guarded.is_empty() {
                self.close();
            }
            return Ok(());
        };
        let now = self.started.elapsed();
        let noise = Duration::from_millis(self.noise.load(Ordering::Relaxed));
        let step = handoff.step(now, paused, now.saturating_sub(noise));
        if handoff.warn_timeout(now) {
            eprintln!("Spotify: handback did not settle; keeping owned output isolated/muted. \
                Will recover after observed pause; manual recovery: pause Spotify, then choose output/unmute in mixer.");
        }
        if paused == Some(true) {
            self.pause_backoff = Duration::from_secs(1);
            self.pause_retry = Instant::now();
        }
        if paused != Some(true) && Instant::now() >= self.pause_retry {
            if let Some(player) = player {
                self.pause_retry = Instant::now() + self.pause_backoff;
                self.pause_backoff = (self.pause_backoff * 2).min(Duration::from_secs(30));
                if let Err(error) = player.call_method("Pause", &()) {
                    eprintln!("Spotify: handback pause failed (output retained): {error}");
                }
            }
        }
        match step {
            Step::MoveMuted => {
                self.move_muted()?;
                self.handoff.as_mut().unwrap().moved(self.started.elapsed());
                println!("VI Radio: output restored muted; checking for Spotify auto-resume");
            }
            Step::Release => {
                let current = streams()?;
                if self.sink.is_some_and(|sink| {
                    self.routes
                        .keys()
                        .any(|index| current.get(index) == Some(&sink))
                }) {
                    // A move reply is not a routing observation. PipeWire may
                    // still show the old sink, or Spotify may return to it.
                    // Keep ownership/mutes/capture and retry before releasing.
                    self.move_muted()?;
                    self.handoff.as_mut().unwrap().moved(self.started.elapsed());
                    return Ok(());
                }
                self.release_guards()?;
                // All owned streams were moved while muted. close() must not
                // perform a second, unguarded restore.
                self.routes.clear();
                self.handoff = None;
                self.close();
                self.failed = false;
                println!("VI Radio: Spotify output handback settled");
            }
            Step::Wait => {}
        }
        Ok(())
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        if self.routes.is_empty() && self.guarded.is_empty() {
            self.close_inner(true);
            // Runtime close retries retain capture; process teardown must not
            // leave an orphan parec child if a foreign input keeps the sink.
            self.stop_capture();
        } else {
            // Never unload an unresolved sink: PulseAudio would automatically
            // move its still-playing inputs to the default output.
            self.stop_capture();
            eprintln!(
                "Spotify: leaving unresolved output isolated/muted for manual recovery \
                (sink {}, module {:?}); pause Spotify before changing output/unmuting",
                self.name, self.module
            );
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Request {
    play: bool,
    feed: bool,
    next: i64,
    previous: i64,
    art: bool,
    paused: bool,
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
    if !(4..=6).contains(&fields.len()) {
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
        paused: values.get(5).is_some_and(|v| *v != 0),
    }))
}

struct Radio {
    folder: PathBuf,
    bus: Connection,
    audio: Audio,
    art: Art,
    requested: Option<bool>,
    greeted: bool,
    presentation_error: Option<String>,
    commands: (i64, i64),
    retry_at: Instant,
    playback: Playback,
    suspended: bool,
    startup: Option<Startup>,
    journal: VolumeJournal,
    volume_blocked: bool,
}

struct Startup {
    volume: f64,
    identity: Identity,
    began: Instant,
    routed_since: Option<Instant>,
    play_sent: bool,
    muted: bool,
    gate_since: Instant,
    restore_since: Option<Instant>,
}

fn player(bus: &Connection) -> zbus::Result<Proxy<'_>> {
    // A Spotify restart must not retarget a volume transaction to a new owner.
    let owner = zbus::blocking::fdo::DBusProxy::new(bus)?
        .get_name_owner(DEST.try_into()?)?;
    zbus::blocking::proxy::Builder::new(bus)
        .destination(owner)?
        .path(OBJECT)?
        .interface(PLAYER)?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
}

fn player_identity(player: &Proxy<'_>) -> zbus::Result<Identity> {
    let pid = zbus::blocking::fdo::DBusProxy::new(player.connection())?
        .get_connection_unix_process_id(player.destination().clone())?;
    Identity::from_process(pid, player.destination().as_str())
        .map_err(|error| zbus::Error::Failure(format!("Spotify identity unavailable: {error}")))
}

fn volume_matches(observed: f64, expected: f64) -> bool {
    observed.is_finite() && expected.is_finite()
        && (observed - expected).abs() <= 1e-6 * expected.abs().max(1.0)
}

impl Radio {
    fn new(folder: PathBuf) -> Result<Self, Box<dyn std::error::Error>> {
        let bus = zbus::blocking::connection::Builder::session()?
            .method_timeout(Duration::from_millis(500))
            .build()?;
        Ok(Self {
            journal: VolumeJournal::open(volume_guard::default_state_dir()?)?,
            audio: Audio::new(&folder)?,
            art: Art::new(),
            bus,
            folder,
            requested: None,
            greeted: false,
            presentation_error: None,
            commands: (0, 0),
            retry_at: Instant::now(),
            playback: Playback::default(),
            suspended: false,
            startup: None,
            volume_blocked: false,
        })
    }

    fn stop(&mut self) {
        let owned = self.playback.owns() || !self.audio.routes.is_empty() || self.startup.is_some();
        self.protect_startup_abort();
        if self.art.current.is_some() {
            let tmp = self.folder.join("state.tmp");
            if let Err(error) = fs::write(&tmp, b"0\n\n\n0\n")
                .and_then(|()| fs::rename(tmp, self.folder.join("state")))
            {
                eprintln!("Spotify: clearing state: {error}");
            }
        }
        let _ = self.art.update(None, &self.folder);
        let bus = self.bus.clone();
        let player = if owned || self.audio.handoff.is_some() {
            player(&bus).ok()
        } else {
            None
        };
        if owned && self.audio.routes.is_empty() && self.audio.handoff.is_none() {
            if let Some(player) = &player {
                if let Err(error) = player.call_method("Pause", &()) {
                    eprintln!("Spotify: pause on stop failed: {error}");
                }
            }
        }
        let paused = player
            .as_ref()
            .and_then(|p| p.get_property::<String>("PlaybackStatus").ok())
            .map(|status| status == "Paused" || status == "Stopped");
        if let Err(error) = self.audio.handoff_tick(player.as_ref(), paused) {
            eprintln!("Spotify: retaining output during handback: {error}");
        }
        if paused == Some(true) && self.audio.handoff.is_none() {
            if let Some(player) = player.as_ref() {
                if let Err(error) = self.release_volume(player) {
                    eprintln!("Spotify: startup volume remains protected: {error}");
                }
            }
        }
        if self.audio.handoff.is_none() {
            self.requested = None;
        }
        self.playback = Playback::default();
        self.suspended = false;
    }

    fn tick(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let Some(req) = request(&self.folder.join("request"))? else {
            self.stop();
            return Ok(());
        };
        let bus = self.bus.clone();
        let player = player(&bus)?;
        let playing: String = player.get_property("PlaybackStatus")?;
        let paused = playing == "Paused" || playing == "Stopped";
        let playing = playing == "Playing";
        let metadata: HashMap<String, OwnedValue> = player.get_property("Metadata")?;
        self.publish_metadata(&metadata, playing, req.art);
        let was_suspended = self.suspended;
        self.suspended = req.paused;
        if was_suspended && !req.paused {
            // Handle the transition even when handback/reselection returns early.
            self.audio.check = Instant::now() + Duration::from_millis(800);
            if let Some(startup) = self.startup.as_mut() {
                startup.began = Instant::now();
                startup.routed_since = None;
                if !startup.muted && startup.restore_since.is_none() {
                    startup.gate_since = Instant::now();
                }
            }
        }
        if !req.play {
            self.volume_blocked = false;
            self.protect_startup_abort();
        }
        if self.audio.handoff.is_some()
            && req.play
            && req.feed
            && !req.paused
            && self.requested == Some(false)
        {
            // Explicit off -> on may reuse an isolated/muted stream even when
            // its original desktop output disappeared or a restore is stuck.
            // Establish the application gate before cancelling handback.
            if self.startup.as_ref().is_some_and(|s| s.restore_since.is_some())
                && !self.release_volume(&player)?
            {
                return Ok(());
            }
            if !self.arm_startup(&player)? {
                return Ok(());
            }
            for (at, original) in self.audio.guarded.drain() {
                self.audio.startup_mutes.insert(at, original);
            }
            self.audio.handoff = None;
            self.audio.failed = false;
            let startup = self.startup.as_mut().unwrap();
            startup.began = Instant::now();
            startup.routed_since = None;
            self.playback = Playback::default();
            self.requested = Some(true);
            println!("VI Radio: reusing protected output for fresh station selection");
        }
        if self.audio.handoff.is_some() {
            // Otherwise finish the handback without undoing safety mutes early.
            if !req.play || !req.paused {
                self.requested = Some(req.play);
            }
            self.audio.handoff_tick(Some(&player), Some(paused))?;
            if paused && self.audio.handoff.is_none() {
                self.release_volume(&player)?;
            }
            return Ok(());
        }
        if self.volume_blocked && req.play {
            if paused {
                self.release_volume(&player)?;
            }
            return Ok(());
        }
        let mut gate_ready = self.startup.as_ref().is_none_or(|s| s.muted);
        if req.play
            && req.paused
            && !was_suspended
            && playing
            && self.startup.as_ref().is_some_and(|s| s.play_sent)
        {
            // The first Playing observation may be the menu-entry tick itself.
            // Record that a successfully requested outside-menu Play took
            // effect before asking the menu policy to pause it.
            self.playback.action(true, false, true);
        }
        // Preserve the bridge's historical pause-on-connect outside a station,
        // but never acquire menu-resume credit from desktop playback.
        let first_contact = !self.greeted;
        self.greeted = true;
        if !req.play && !req.paused && first_contact && playing {
            player.call_method("Pause", &())?;
        }
        let action = self.playback.action(req.play, req.paused, playing);
        if playing {
            if let Some(startup) = self.startup.as_mut() {
                startup.play_sent = false;
            }
        }
        if req.play
            && req.feed
            && !req.paused
            && (action == Some(Action::Play) || self.requested != Some(true)
                || self.startup.as_ref().is_some_and(|s| !s.muted && s.restore_since.is_none()))
        {
            gate_ready = self.arm_startup(&player)?;
        }
        if let Some(action) = action {
            if action == Action::Play && req.feed && !gate_ready {
                // A successful Set reply can precede Volume's observable update.
                // Keep the route/state intact; do not Play on an unconfirmed gate.
            } else if !req.play && !self.audio.routes.is_empty() {
                // The handback owns Pause/retries until observed silence, not
                // just until this method returns.
            } else if action == Action::Pause || Instant::now() >= self.retry_at {
                if action == Action::Play && req.feed {
                    let (empty, ready, _) = self.audio.prepare_startup(true)?;
                    // With no input, a player-level zero-volume gate is the
                    // only available protection while Play creates that input.
                    if !empty && !ready {
                        return Ok(());
                    }
                }
                player.call_method(
                    if action == Action::Play {
                        "Play"
                    } else {
                        "Pause"
                    },
                    &(),
                )?;
                self.playback.applied(action);
                if action == Action::Play {
                    if let Some(startup) = self.startup.as_mut() {
                        startup.play_sent = true;
                    }
                }
                self.retry_at = Instant::now() + Duration::from_secs(1);
            }
        }
        if req.play {
            // Startup/owned resume is volume-gated before Play and stream-muted
            // until isolated Playing has settled. Ordinary menu suspension keeps
            // its existing sink/monitor, including corked or absent sink-inputs.
            if self.startup.is_some() && req.feed && !req.paused {
                if self.startup.as_ref().unwrap().restore_since.is_some() {
                    // Restore acknowledgement must not suspend routing:
                    // Spotify can replace an input while Volume still reads zero.
                    self.audio.check = Instant::now();
                    let routed = self.audio.update(true);
                    if self.audio.failed {
                        return Err(io::Error::other(
                            "Spotify output changed during volume confirmation; retaining protection",
                        ).into());
                    }
                    if (routed || paused) && self.release_volume(&player)? {
                        println!("VI Radio: Spotify startup isolated and ready");
                    }
                } else if gate_ready {
                    let allow_restore = self.startup.as_ref().unwrap().routed_since.is_none();
                    let (_, ready, moved) = self.audio.prepare_startup(allow_restore)?;
                    let startup = self.startup.as_mut().unwrap();
                    if moved {
                        startup.routed_since = None;
                    }
                    if !playing && action.is_none() {
                        // An observed manual pause is not a failed startup and
                        // must not become an error/reset that later grants Play.
                        startup.began = Instant::now();
                    }
                    if startup.began.elapsed() > Duration::from_secs(5) {
                        return Err(io::Error::other(
                            "Spotify startup routing did not settle; retaining protection",
                        )
                        .into());
                    }
                    if playing && ready {
                        let since = *startup.routed_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= Duration::from_millis(450) {
                            self.audio.release_startup_mutes()?;
                            // Re-read after unmuting. Do not restore application
                            // volume if a route changed in that interval.
                            let current = streams()?;
                            if current.is_empty()
                                || current.values().any(|s| Some(*s) != self.audio.sink)
                            {
                                return Err(io::Error::other(
                                    "Spotify startup output changed before volume restore",
                                )
                                .into());
                            }
                            if self.release_volume(&player)? {
                                println!("VI Radio: Spotify startup isolated and ready");
                            }
                        }
                    } else {
                        startup.routed_since = None;
                    }
                }
            } else if !(req.feed && self.audio.module.is_some() && (req.paused || !playing)) {
                self.audio.update(req.feed && playing);
            }
            for (old, new, method) in [
                (self.commands.0, req.next, "Next"),
                (self.commands.1, req.previous, "Previous"),
            ] {
                for _ in 0..if req.paused {
                    0
                } else {
                    new.saturating_sub(old).min(5)
                } {
                    player.call_method(method, &())?;
                    println!("VI Radio: Spotify {method} sent");
                }
            }
        } else {
            self.requested = Some(false);
            self.audio.handoff_tick(Some(&player), Some(paused))?;
            if paused && self.audio.handoff.is_none() {
                self.release_volume(&player)?;
            }
            self.retry_at = Instant::now();
        }
        drop(player);
        self.requested = Some(req.play);
        self.commands = (req.next, req.previous);
        Ok(())
    }

    fn publish_metadata(&mut self, metadata: &HashMap<String, OwnedValue>, playing: bool, show_art: bool) {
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
        let token = match self.art.update(show_art.then_some(identity), &self.folder) {
            Ok(token) => token,
            Err(error) => {
                eprintln!("Spotify: cover publication failed (audio retained): {error}");
                self.art.token
            }
        };
        let state = format!(
            "{}\n{}\n{}\n{}\n",
            u8::from(playing),
            clean(title),
            clean(&artists),
            token
        );
        let tmp = self.folder.join("state.tmp");
        let published = fs::File::create(&tmp)
            .and_then(|mut file| file.write_all(state.as_bytes()))
            .and_then(|()| fs::rename(tmp, self.folder.join("state")));
        match published {
            Ok(()) => {
                if self.presentation_error.take().is_some() {
                    eprintln!("Spotify: metadata publication recovered");
                }
            }
            Err(error) => {
                let message = error.to_string();
                if self.presentation_error.as_ref() != Some(&message) {
                    eprintln!("Spotify: metadata publication failed (audio retained): {message}");
                    self.presentation_error = Some(message);
                }
            }
        }
    }

    fn arm_startup(&mut self, player: &Proxy<'_>) -> zbus::Result<bool> {
        if self.startup.is_none() {
            let volume: f64 = player.get_property("Volume")?;
            if !volume.is_finite() || volume < 0.0 {
                return Err(zbus::Error::Failure("invalid Spotify Volume".into()));
            }
            let identity = player_identity(player)?;
            let pending = self.journal.pending_volume(&identity)
                .map_err(|error| zbus::Error::Failure(format!("reading volume journal: {error}")))?;
            if volume == 0.0 && pending.is_some_and(|saved| saved > 0.0) {
                return Err(zbus::Error::Failure(
                    "unresolved startup volume guard; close the game, then run vi_radio_host --recover-volume or restore Spotify volume manually".into(),
                ));
            }
            self.journal.clear()
                .and_then(|()| self.journal.save(&identity, volume))
                .map_err(|error| zbus::Error::Failure(format!("saving volume journal before mute: {error}")))?;
            self.startup = Some(Startup {
                volume,
                identity,
                began: Instant::now(),
                routed_since: None,
                play_sent: false,
                muted: false,
                gate_since: Instant::now(),
                restore_since: None,
            });
            player.set_property("Volume", 0.0f64)?;
            self.audio.failed = false;
            println!("VI Radio: requested startup Volume=0; awaiting observation before Play");
        } else {
            if player_identity(player)? != self.startup.as_ref().unwrap().identity {
                return Err(zbus::Error::Failure("Spotify changed during startup guard".into()));
            }
            if self.startup.as_ref().unwrap().restore_since.is_some() {
                return Ok(false);
            }
        }
        let current: f64 = player.get_property("Volume")?;
        if !current.is_finite() || current < 0.0 {
            return Err(zbus::Error::Failure("invalid Spotify Volume".into()));
        }
        let startup = self.startup.as_mut().unwrap();
        if current == 0.0 {
            if !startup.muted {
                println!("VI Radio: startup Volume=0 observed after {} ms", startup.gate_since.elapsed().as_millis());
                startup.began = Instant::now();
                startup.muted = true;
            }
            return Ok(true);
        }
        if startup.muted {
            // Only an observation AFTER confirmed zero can be a manual
            // nonzero override. Pending/stale baseline reads aren't overrides.
            self.journal.clear()
                .and_then(|()| self.journal.save(&startup.identity, current))
                .map_err(|error| zbus::Error::Failure(format!("updating volume journal: {error}")))?;
            startup.volume = current;
            startup.muted = false;
            startup.gate_since = Instant::now();
            startup.routed_since = None;
            player.set_property("Volume", 0.0f64)?;
            return Ok(false);
        }
        if startup.gate_since.elapsed() >= VOLUME_CONFIRM_TIMEOUT {
            self.volume_blocked = true;
            return Err(zbus::Error::Failure(format!(
                "startup Volume=0 not observed within {} ms (observed={current}, saved={}); \
                 not issuing Play; reselect station after recovery",
                VOLUME_CONFIRM_TIMEOUT.as_millis(), startup.volume,
            )));
        }
        Ok(false)
    }

    fn protect_startup_abort(&mut self) {
        if self.startup.is_some() && self.audio.handoff.is_none() {
            self.audio.handoff = Some(Handoff::new(self.audio.started.elapsed()));
            self.audio.pause_retry = Instant::now();
            self.audio.pause_backoff = Duration::from_secs(1);
        }
    }

    fn release_volume(&mut self, player: &Proxy<'_>) -> zbus::Result<bool> {
        if let Some(startup) = self.startup.as_mut() {
            if player_identity(player)? == startup.identity {
                let current: f64 = player.get_property("Volume")?;
                if !current.is_finite() || current < 0.0 {
                    return Err(zbus::Error::Failure("invalid Spotify Volume".into()));
                }
                let write = if let Some(since) = startup.restore_since {
                    if current == 0.0 && startup.volume != 0.0 {
                        if since.elapsed() < VOLUME_CONFIRM_TIMEOUT {
                            return Ok(false);
                        }
                        eprintln!("Spotify: retrying Volume={} after {} ms (observed=0); keeping journal and route",
                            startup.volume, since.elapsed().as_millis());
                        true
                    } else {
                        if !volume_matches(current, startup.volume) {
                            eprintln!("Spotify: volume changed during restore (observed={current}, requested={}); \
                                preserving manual override", startup.volume);
                        }
                        false
                    }
                } else {
                    current == 0.0 || !startup.muted && volume_matches(current, startup.volume)
                };
                if write {
                    // Mark before Set, including failed replies: retry only after
                    // another timeout and a fresh zero-volume observation.
                    // On abort before gate confirmation, supersede the pending
                    // zero with the saved baseline on the same bound owner.
                    startup.restore_since = Some(Instant::now());
                    if let Err(error) = player.set_property("Volume", startup.volume) {
                        eprintln!("Spotify: Volume={} restore failed; keeping journal and route for retry: {error}",
                            startup.volume);
                        return Ok(false);
                    }
                    let restored: f64 = player.get_property("Volume")?;
                    if !restored.is_finite() || restored < 0.0 {
                        return Err(zbus::Error::Failure("invalid Spotify restored Volume".into()));
                    }
                    if restored == 0.0 && startup.volume != 0.0 {
                        return Ok(false);
                    }
                }
            }
            self.journal.clear()
                .map_err(|error| zbus::Error::Failure(format!("clearing volume journal: {error}")))?;
            self.startup = None;
        }
        Ok(true)
    }
}

impl Drop for Radio {
    fn drop(&mut self) {
        // Only process teardown may wait. Normal request loss/tune-away advances
        // one handback step per tick so ready/request heartbeats remain live.
        let deadline = Instant::now() + Duration::from_secs(5);
        self.stop();
        while (self.audio.handoff.is_some() || self.startup.is_some()) && Instant::now() < deadline
        {
            thread::sleep(TICK);
            self.stop();
        }
        if let Some(startup) = self.startup.as_ref() {
            eprintln!(
                "Spotify: startup volume guard could not be released; pause Spotify before \
                restoring its application volume (previously {})",
                startup.volume
            );
        }
    }
}

fn clean(text: &str) -> String {
    text.lines().collect::<Vec<_>>().join(" ")
}

fn recover_volume_on_bus(bus: &Connection, journal: &mut VolumeJournal) -> Result<(), Box<dyn std::error::Error>> {
    let player = player(bus)?;
    let identity = player_identity(&player)?;
    let current: f64 = player.get_property("Volume")?;
    if !current.is_finite() || current < 0.0 {
        return Err("invalid Spotify Volume".into());
    }
    if current != 0.0 {
        journal.clear()?;
        println!("VI Radio: Spotify volume changed; leaving it untouched and clearing recovery record");
        return Ok(());
    }
    let saved = journal.pending_volume(&identity)?
        .ok_or("no volume recovery record for this Spotify instance")?;
    if saved == 0.0 {
        journal.clear()?;
        println!("VI Radio: Spotify was already muted before capture; mute preserved");
        return Ok(());
    }
    player.call_method("Pause", &())?;
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut paused_since = None;
    loop {
        let status: String = player.get_property("PlaybackStatus")?;
        if status == "Paused" || status == "Stopped" {
            let since = *paused_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_millis(900) {
                break;
            }
        } else {
            paused_since = None;
        }
        if Instant::now() >= deadline {
            return Err("Spotify did not settle paused; volume recovery record retained".into());
        }
        thread::sleep(TICK);
    }
    let current: f64 = player.get_property("Volume")?;
    if current != 0.0 {
        journal.clear()?;
        println!("VI Radio: manual volume change observed; recovery cancelled");
        return Ok(());
    }
    let status: String = player.get_property("PlaybackStatus")?;
    let restore = journal.recover_candidate(
        &player_identity(&player)?, current,
        status == "Paused" || status == "Stopped",
        RecoveryPolicy::RestoreJournaledMute,
    )?.ok_or("Spotify state changed; volume recovery cancelled")?;
    player.set_property("Volume", restore)?;
    let deadline = Instant::now() + VOLUME_CONFIRM_TIMEOUT;
    loop {
        let restored: f64 = player.get_property("Volume")?;
        if !restored.is_finite() || restored < 0.0 {
            return Err("invalid Spotify restored Volume; recovery record retained".into());
        }
        if volume_matches(restored, restore) {
            break;
        }
        if restored != 0.0 {
            journal.clear()?;
            println!("VI Radio: manual volume change observed during recovery; leaving it untouched");
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("Spotify volume restore not yet observed; recovery record retained".into());
        }
        thread::sleep(TICK);
    }
    journal.clear()?;
    println!("VI Radio: startup volume restored to {restore}; Spotify remains paused");
    Ok(())
}

fn format_usage(
    program: &std::ffi::OsStr,
    redactor: &log_support::Redactor,
    help: bool,
) -> String {
    let program = redactor.path(Path::new(program));
    if help {
        format!(
            "Usage: {program} BRIDGE_DIRECTORY | --recover-volume\n\
            --recover-volume: with the game/helper closed, pause Spotify and explicitly restore \
            a saved startup volume for the same Spotify instance. Never changes output routes.\n\
            State: $XDG_STATE_HOME/vi-radio (otherwise $HOME/.local/state/vi-radio).\n\
            A later manual zero cannot be distinguished from the journaled mute."
        )
    } else {
        format!("Usage: {program} BRIDGE_DIRECTORY | --recover-volume | --help")
    }
}

fn invalid_bridge_dir(folder: &Path, redactor: &log_support::Redactor) -> String {
    format!("not a bridge directory: {}", redactor.path(folder))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let redactor = log_support::Redactor::from_env();
    let mut args = std::env::args_os();
    let program = args.next().unwrap_or_default();
    let Some(folder) = args.next() else {
        return Err(format_usage(&program, &redactor, false).into());
    };
    if args.next().is_some() {
        return Err("expected exactly one bridge directory".into());
    }
    if folder == "--help" {
        println!("{}", format_usage(&program, &redactor, true));
        return Ok(());
    }
    if folder == "--recover-volume" {
        let mut journal = VolumeJournal::open(volume_guard::default_state_dir()?)?;
        let bus = zbus::blocking::connection::Builder::session()?
            .method_timeout(Duration::from_millis(500))
            .build()?;
        return recover_volume_on_bus(&bus, &mut journal);
    }
    let folder = PathBuf::from(folder);
    if !folder.is_dir() {
        return Err(invalid_bridge_dir(&folder, &redactor).into());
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
                // Lost MPRIS/malformed heartbeat revokes ownership immediately,
                // but routing remains protected until a guarded handback settles.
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
    drop(radio); // bounded guarded handback before removing the shared files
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
mod handoff_tests;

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
    fn shared_pcm_views_preserve_publication_across_writer_remap() {
        let path = std::env::temp_dir().join(format!("vi-radio-ring-test-{}", std::process::id()));
        let file = OpenOptions::new().read(true).write(true).create_new(true).open(&path).unwrap();
        file.set_len(audio_ring::BYTES as u64).unwrap();
        let reader = memmap2::MmapOptions::new().map_raw_read_only(&file).unwrap();
        let ring = unsafe { audio_ring::Ring::from_raw(reader.as_ptr()) };
        let mut out = [0; audio_ring::BLOCK];
        for (sequence, byte) in [7, 8].into_iter().enumerate() {
            let mapping = memmap2::MmapRaw::map_raw(&file).unwrap();
            let writer = unsafe { audio_ring::Ring::from_raw(mapping.as_ptr()) };
            assert_eq!(unsafe { writer.publish(&[byte; audio_ring::BLOCK]) }, sequence as u32 + 1);
            drop(mapping);
            assert!(ring.read(sequence as u32, &mut out));
            assert_eq!(out, [byte; audio_ring::BLOCK]);
        }
        drop(reader);
        drop(file);
        fs::remove_file(path).unwrap();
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
                paused: false,
            })
        );
        fs::write(&path, "1 1 12 3 1").unwrap();
        assert!(request(&path).unwrap().unwrap().art);
        assert!(!request(&path).unwrap().unwrap().paused);
        fs::write(&path, "1 1 12 3 1 1").unwrap();
        assert!(request(&path).unwrap().unwrap().paused);
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::now() - HEARTBEAT - Duration::from_secs(1))
            .unwrap();
        assert_eq!(request(&path).unwrap(), None);
        fs::write(&path, "1 0 2").unwrap();
        assert!(request(&path).is_err());
        fs::remove_file(&path).unwrap();
        fs::remove_dir(&dir).unwrap();
        assert_eq!(request(&path).unwrap(), None);
    }

    #[test]
    fn helper_usage_and_bridge_errors_redact_the_home_path() {
        let redactor = log_support::Redactor::with_profile_home(
            None,
            Some("/home/alice"),
            &["alice"],
        );
        let program = std::ffi::OsStr::new(
            "/home/alice/.local/share/larp/vi-radio-42-7/vi_radio_host",
        );
        let usage = format_usage(program, &redactor, false);
        assert_eq!(
            usage,
            "Usage: $HOME/.local/share/larp/vi-radio-42-7/vi_radio_host \
             BRIDGE_DIRECTORY | --recover-volume | --help"
        );
        let help = format_usage(program, &redactor, true);
        assert!(help.starts_with(
            "Usage: $HOME/.local/share/larp/vi-radio-42-7/vi_radio_host \
             BRIDGE_DIRECTORY | --recover-volume\n"
        ));
        assert!(help.contains("State: $XDG_STATE_HOME/vi-radio (otherwise $HOME/.local/state/vi-radio)."));
        assert!(!usage.contains("alice") && !help.contains("alice"));
        assert_eq!(
            invalid_bridge_dir(Path::new("/home/alice/My Games/not a bridge"), &redactor),
            "not a bridge directory: $HOME/My Games/not a bridge"
        );
    }
}
