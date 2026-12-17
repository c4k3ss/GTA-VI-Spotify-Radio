use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

use memmap2::MmapMut;
use serde_json::Value;
use zbus::{
    blocking::{Connection, Proxy},
    zvariant::OwnedValue,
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
    if fields.len() != 4 {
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
    }))
}

struct Radio {
    folder: PathBuf,
    bus: Connection,
    audio: Audio,
    requested: Option<bool>,
    commands: (i64, i64),
    retry_at: Instant,
}

impl Radio {
    fn new(folder: PathBuf) -> Result<Self, Box<dyn std::error::Error>> {
        let bus = Connection::session()?;
        Ok(Self {
            audio: Audio::new(&folder)?,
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
        let state = format!(
            "{}\n{}\n{}\n",
            u8::from(playing),
            clean(title),
            clean(&artists)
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
        let live = request(&radio.folder.join("request")).ok().flatten().is_some();
        seen_request |= live;
        if live {
            last_live = Instant::now();
        }
        if last_heartbeat.elapsed() >= Duration::from_secs(1) {
            fs::write(folder.join("ready"), b"1")?;
            last_heartbeat = Instant::now();
        }
        if folder.join("stop").exists()
            || (!live && ((seen_request && last_live.elapsed() > EXIT_AFTER_SILENCE)
                || (!seen_request && started.elapsed() > FIRST_REQUEST_WAIT)))
        {
            break;
        }
        thread::sleep(TICK);
    }
    drop(radio); // restore the Spotify stream before removing the shared files
    for file in ["request", "request.tmp", "state", "state.tmp", "audio", "ready", "stop", "vi_radio_host"] {
        let _ = fs::remove_file(folder.join(file));
    }
    let _ = fs::remove_dir(folder);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
                previous: 3
            })
        );
        fs::write(&path, "1 0 2").unwrap();
        assert!(request(&path).is_err());
        fs::remove_file(&path).unwrap();
        fs::remove_dir(&dir).unwrap();
        assert_eq!(request(&path).unwrap(), None);
    }
}
