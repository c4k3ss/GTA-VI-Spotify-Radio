//! Private D-Bus daemon + in-process pactl fake. Never connects to the desktop
//! bus, audio server or a real Spotify instance.
use super::*;
use std::{cell::RefCell, io::BufRead};

struct Mixer {
    input_index: u32,
    sink: u32,
    muted: bool,
    present: bool,
    playing: bool,
    fail_pause: bool,
    delayed_pause: bool,
    pauses: usize,
    moves: usize,
    unmutes: usize,
    unloads: usize,
    resume_on_move: bool,
    fail_move: bool,
    volume: f64,
    plays: usize,
    module_loaded: bool,
    monitor: bool,
    starts: usize,
    foreign_input: bool,
    string_indices: bool,
    delay_move: bool,
    bounce_on_release: bool,
    bounce_on_play: bool,
    recreate_on_play: bool,
    events: Vec<String>,
    ignore_volume: bool,
    fail_mute_reply: bool,
    orphan_sink: bool,
    fail_private_move: bool,
    lose_private_move_reply: bool,
    startup_volume_gate: bool,
    fail_input_list: bool,
    unknown_input_sink: bool,
    journal_path: Option<PathBuf>,
    volume_delay_reads: usize,
    pending_volume: Option<(f64, usize)>,
    volume_roundoff: f64,
    refuse_volume: bool,
    restore_failures: usize,
    restore_lost_reply: bool,
    restore_attempts: usize,
    metadata_title: String,
}

impl Default for Mixer {
    fn default() -> Self {
        Self {
            input_index: 42,
            sink: 9,
            muted: false,
            present: true,
            playing: true,
            fail_pause: false,
            delayed_pause: false,
            pauses: 0,
            moves: 0,
            unmutes: 0,
            unloads: 0,
            resume_on_move: true,
            fail_move: false,
            volume: 0.7,
            plays: 0,
            module_loaded: true,
            monitor: true,
            starts: 0,
            foreign_input: false,
            string_indices: false,
            delay_move: false,
            bounce_on_release: false,
            bounce_on_play: false,
            recreate_on_play: false,
            events: Vec::new(),
            ignore_volume: false,
            fail_mute_reply: false,
            orphan_sink: false,
            fail_private_move: false,
            lose_private_move_reply: false,
            startup_volume_gate: true,
            fail_input_list: false,
            unknown_input_sink: false,
            journal_path: None,
            volume_delay_reads: 0,
            pending_volume: None,
            volume_roundoff: 0.0,
            refuse_volume: false,
            restore_failures: 0,
            restore_lost_reply: false,
            restore_attempts: 0,
            metadata_title: String::new(),
        }
    }
}

thread_local! {
    static MIXER: RefCell<Option<Arc<Mutex<Mixer>>>> = const { RefCell::new(None) };
}

pub(super) fn mock_pactl(args: &[&str]) -> Option<io::Result<String>> {
    MIXER.with(|slot| {
        let state = slot.borrow().clone()?;
        let mut s = state.lock().unwrap_or_else(|p| p.into_inner());
        s.events.push(args.join(" "));
        Some(match args {
            ["-f", "json", "list", "sink-inputs"] => {
                if s.fail_input_list {
                    return Some(Err(io::Error::other("mock input list unavailable")));
                }
                let value = |n: u32| if s.string_indices { Value::String(n.to_string()) } else { Value::from(n) };
                let mut inputs = vec![serde_json::json!({
                    "index": 1177, "sink": 1, "mute": false, "corked": false,
                    "properties": { "application.name": "larp.exe", "application.process.id": "70532" }
                })];
                if s.present {
                    inputs.push(serde_json::json!({
                        "index": value(s.input_index), "sink": value(s.sink), "mute": s.muted,
                        "client": "174", "owner_module": null, "corked": !s.playing,
                        "properties": { "application.name": "Spotify", "node.name": "spotify",
                            "object.serial": "175", "module-stream-restore.id": "sink-input-by-media-role:music" }
                    }));
                }
                if s.foreign_input {
                    inputs.push(serde_json::json!({
                        "index": 200, "sink": value(9), "mute": false,
                        "properties": { "application.name": "Unrelated application" }
                    }));
                }
                if s.unknown_input_sink {
                    inputs.push(serde_json::json!({
                        "index": 201, "properties": { "application.name": "Unknown output" }
                    }));
                }
                Ok(Value::Array(inputs).to_string())
            }
            ["-f", "json", "list", "source-outputs"] => Ok(if s.monitor {
                serde_json::json!([{"index": 90, "source": "99", "properties": {
                    "application.name": "parec", "media.name": "larp_spotify monitor",
                    "media.category": "Capture"
                }}]).to_string()
            } else { "[]".into() }),
            ["-f", "json", "list", "sinks"] => {
                let mut sinks = vec![
                    serde_json::json!({"index": 1, "name": "desktop", "monitor_source": "desktop.monitor"}),
                    serde_json::json!({
                        "index": if s.string_indices { Value::from("9") } else { Value::from(9) },
                        "name": format!("larp_spotify_{}", std::process::id()),
                        "owner_module": 77,
                        "monitor_source": format!("larp_spotify_{}.monitor", std::process::id())
                    }),
                ];
                if s.orphan_sink {
                    sinks.push(serde_json::json!({
                        "index": 8, "name": "larp_spotify_orphan", "monitor_source": "larp_spotify_orphan.monitor"
                    }));
                }
                Ok(Value::Array(sinks).to_string())
            }
            ["get-default-sink"] => Ok("desktop".into()),
            ["load-module", "module-null-sink", ..] => {
                assert!(!s.module_loaded, "must reuse a retained module");
                s.module_loaded = true;
                Ok("77".into())
            }
            ["set-sink-input-mute", at, "1"] if at.parse::<u32>().ok() == Some(s.input_index) => {
                s.muted = true;
                if s.fail_mute_reply {
                    s.fail_mute_reply = false;
                    Err(io::Error::other("mute applied but reply lost"))
                } else { Ok(String::new()) }
            }
            ["set-sink-input-mute", at, "0"] if at.parse::<u32>().ok() == Some(s.input_index) => {
                assert!(!s.playing || s.sink == 9, "must not expose resumed desktop playback");
                s.muted = false;
                s.unmutes += 1;
                Ok(String::new())
            }
            ["move-sink-input", at, "1"] if at.parse::<u32>().ok() == Some(s.input_index) => {
                assert!(s.muted, "move must be muted even after Pause returned");
                if s.fail_move {
                    Err(io::Error::other("mock move failure"))
                } else {
                    if !s.delay_move { s.sink = 1; }
                    s.moves += 1;
                    if s.resume_on_move {
                        s.playing = true;
                    }
                    if s.bounce_on_release { s.sink = 9; s.bounce_on_release = false; }
                    Ok(String::new())
                }
            }
            ["move-sink-input", at, "9"] if at.parse::<u32>().ok() == Some(s.input_index) => {
                assert!(s.muted, "must mute before routing");
                if s.startup_volume_gate {
                    assert_eq!(s.volume, 0.0, "application gate must precede startup route changes");
                }
                if s.fail_private_move {
                    return Some(Err(io::Error::other("mock private move failure")));
                }
                if !s.delay_move { s.sink = 9; }
                if s.lose_private_move_reply {
                    s.lose_private_move_reply = false;
                    Err(io::Error::other("private move applied but reply lost"))
                } else { Ok(String::new()) }
            }
            ["unload-module", "77"] => {
                assert!(
                    !s.present || s.sink != 9,
                    "must not auto-migrate an owned input"
                );
                s.unloads += 1;
                assert!(!s.foreign_input, "must retain a sink with unrelated inputs");
                s.module_loaded = false;
                Ok(String::new())
            }
            _ => panic!("unexpected pactl command: {args:?}"),
        })
    })
}

pub(super) fn mock_capture_alive() -> Option<bool> {
    MIXER.with(|m| {
        m.borrow()
            .as_ref()
            .map(|s| s.lock().unwrap_or_else(|p| p.into_inner()).monitor)
    })
}

pub(super) fn mock_start_capture() -> bool {
    MIXER.with(|m| {
        let Some(s) = m.borrow().clone() else {
            return false;
        };
        let mut s = s.lock().unwrap_or_else(|p| p.into_inner());
        s.monitor = true;
        s.starts += 1;
        s.events.push("start monitor".into());
        true
    })
}

pub(super) fn mock_stop_capture() {
    MIXER.with(|m| {
        if let Some(s) = m.borrow().as_ref() {
            let mut s = s.lock().unwrap_or_else(|p| p.into_inner());
            s.monitor = false;
            s.events.push("stop monitor".into());
        }
    });
}

struct MockPlayer(Arc<Mutex<Mixer>>);

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl MockPlayer {
    fn play(&self) {
        let mut s = self.0.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(
            s.volume, 0.0,
            "Play must not run before application volume is guarded"
        );
        assert!(
            s.module_loaded && s.monitor,
            "isolation/capture must exist before Play"
        );
        if s.present {
            assert!(
                s.sink == 9 && s.muted,
                "existing input must be isolated and muted before Play"
            );
        }
        s.plays += 1;
        s.playing = true;
        s.events.push("Play".into());
        if s.bounce_on_play {
            s.sink = 1;
        }
        if s.recreate_on_play {
            s.present = true;
            s.input_index = 175;
            s.sink = 1;
            s.muted = false;
        }
    }

    fn pause(&self) -> zbus::fdo::Result<()> {
        let mut s = self.0.lock().unwrap_or_else(|p| p.into_inner());
        s.pauses += 1;
        if s.fail_pause {
            return Err(zbus::fdo::Error::Failed("mock Pause failed".into()));
        }
        if !s.delayed_pause {
            s.playing = false;
        }
        Ok(())
    }

    #[zbus(property)]
    fn playback_status(&self) -> String {
        if self.0.lock().unwrap_or_else(|p| p.into_inner()).playing {
            "Playing"
        } else {
            "Paused"
        }
        .into()
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        let s = self.0.lock().unwrap_or_else(|p| p.into_inner());
        HashMap::from([(
            "xesam:title".into(),
            OwnedValue::from(zbus::zvariant::Str::from(s.metadata_title.as_str())),
        )])
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn volume(&self) -> f64 {
        let mut s = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((target, left)) = s.pending_volume {
            if left == 0 {
                s.volume = target;
                s.pending_volume = None;
            } else {
                s.pending_volume = Some((target, left - 1));
            }
        }
        s.volume
    }

    #[zbus(property)]
    fn set_volume(&mut self, volume: f64) -> zbus::fdo::Result<()> {
        let mut s = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if volume == 0.0 {
            let path = s
                .journal_path
                .as_ref()
                .expect("private fixture journal path");
            let record: Value = serde_json::from_slice(
                &fs::read(path.join("volume.json"))
                    .expect("startup must persist recovery evidence before Volume=0"),
            )
            .unwrap();
            if s.volume != 0.0 {
                assert_eq!(
                    record["volume"].as_f64(),
                    Some(s.volume),
                    "journal must contain the pre-mute baseline"
                );
            }
        }
        if volume != 0.0 {
            assert!(
                !s.playing || !s.present || s.sink == 9,
                "volume restore must not expose desktop audio"
            );
            s.restore_attempts += 1;
            if s.restore_failures != 0 {
                s.restore_failures -= 1;
                return Err(zbus::fdo::Error::Failed("restore not applied".into()));
            }
        }
        if s.refuse_volume {
            return Err(zbus::fdo::Error::Failed("mock Volume setter refused".into()));
        }
        if !s.ignore_volume {
            let target = volume + if volume == 0.0 { 0.0 } else { s.volume_roundoff };
            if s.volume_delay_reads == 0 {
                s.volume = target;
                s.pending_volume = None;
            } else {
                s.pending_volume = Some((target, s.volume_delay_reads));
            }
        }
        s.events.push(format!("Volume={volume}"));
        if volume != 0.0 && s.restore_lost_reply {
            s.restore_lost_reply = false;
            return Err(zbus::fdo::Error::Failed("restore applied but reply lost".into()));
        }
        Ok(())
    }
}

struct Fixture {
    mixer: Arc<Mutex<Mixer>>,
    folder: PathBuf,
    daemon: Child,
    _server: Connection,
    bus: Connection,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let mut daemon = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("private mock tests require dbus-daemon");
        let mut address = String::new();
        io::BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let mixer = Arc::new(Mutex::new(Mixer::default()));
        let server = zbus::blocking::connection::Builder::address(address.trim())
            .unwrap()
            .name(DEST)
            .unwrap()
            .serve_at(OBJECT, MockPlayer(mixer.clone()))
            .unwrap()
            .build()
            .unwrap();
        let bus = zbus::blocking::connection::Builder::address(address.trim())
            .unwrap()
            .method_timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let folder =
            std::env::temp_dir().join(format!("vi-handoff-{}-{label}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        mixer.lock().unwrap().journal_path = Some(folder.join("volume-state"));
        MIXER.with(|s| *s.borrow_mut() = Some(mixer.clone()));
        Self {
            mixer,
            folder,
            daemon,
            _server: server,
            bus,
        }
    }

    fn radio(&self) -> Radio {
        let mut audio = Audio::new(&self.folder).unwrap();
        audio.module = Some("77".into());
        audio.sink = Some(9);
        audio.routes.insert(42, 1);
        let mut playback = Playback::default();
        playback.action(true, false, true);
        Radio {
            folder: self.folder.clone(),
            bus: self.bus.clone(),
            audio,
            art: Art::new(),
            requested: Some(true),
            commands: (0, 0),
            retry_at: Instant::now(),
            playback,
            suspended: false,
            startup: None,
            greeted: true,
            presentation_error: None,
            journal: volume_guard::VolumeJournal::open(self.folder.join("volume-state")).unwrap(),
            volume_blocked: false,
        }
    }

    fn cold_radio(&self) -> Radio {
        let mut r = self.radio();
        r.audio.module = None;
        r.audio.sink = None;
        r.audio.routes.clear();
        r.playback = Playback::default();
        r.requested = Some(false);
        let mut s = self.mixer.lock().unwrap();
        s.sink = 1;
        s.playing = false;
        s.module_loaded = false;
        s.monitor = false;
        r
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        MIXER.with(|s| *s.borrow_mut() = None);
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        // Only the known files created by this fixture.
        for name in ["audio", "request", "state", "state.tmp", "art", "art.tmp"] {
            let _ = fs::remove_file(self.folder.join(name));
        }
        let _ = fs::remove_dir_all(self.folder.join("volume-state"));
        let _ = fs::remove_dir(&self.folder);
    }
}

fn advance(radio: &mut Radio, ms: u64) {
    radio.audio.started -= Duration::from_millis(ms);
    if let Some(startup) = radio.startup.as_mut() {
        startup.began -= Duration::from_millis(ms);
        startup.gate_since -= Duration::from_millis(ms);
        if let Some(since) = startup.routed_since.as_mut() {
            *since -= Duration::from_millis(ms);
        }
        if let Some(since) = startup.restore_since.as_mut() {
            *since -= Duration::from_millis(ms);
        }
    }
}

#[test]
fn request_off_drains_tail_then_catches_routing_auto_resume() {
    let f = Fixture::new("off");
    let mut r = f.radio();
    fs::write(f.folder.join("request"), "0 0 0 0 0 0").unwrap();
    f.mixer.lock().unwrap().delayed_pause = true;
    r.tick().unwrap(); // Pause reply succeeds, status still Playing.
    advance(&mut r, 1200);
    r.tick().unwrap();
    assert_eq!(f.mixer.lock().unwrap().moves, 0);
    f.mixer.lock().unwrap().playing = false;
    r.tick().unwrap(); // First observed Paused.
    advance(&mut r, 1000);
    // Tail is still arriving even though MPRIS says Paused.
    r.audio.noise.store(
        r.audio.started.elapsed().as_millis() as u64,
        Ordering::Relaxed,
    );
    r.tick().unwrap();
    assert_eq!(f.mixer.lock().unwrap().moves, 0);
    advance(&mut r, 450);
    r.tick().unwrap(); // Muted desktop move resumes Spotify.
    {
        let s = f.mixer.lock().unwrap();
        assert_eq!(s.moves, 1);
        assert!(s.muted && s.playing);
        assert_eq!(s.unloads, 0);
    }
    f.mixer.lock().unwrap().delayed_pause = false;
    r.audio.pause_retry = Instant::now();
    r.tick().unwrap(); // Observe auto-resume and re-Pause, still muted.
    r.tick().unwrap(); // First fresh observed Paused.
    advance(&mut r, 1000);
    r.tick().unwrap();
    assert!(r.audio.handoff.is_none());
    let s = f.mixer.lock().unwrap();
    assert!(!s.playing && !s.muted);
    assert_eq!(s.unmutes, 1);
    assert_eq!(s.unloads, 1);
    drop(s);
    drop(r);
}

#[test]
fn heartbeat_loss_uses_stop_without_blocking_then_drop_finishes() {
    let f = Fixture::new("heartbeat");
    let mut r = f.radio();
    let path = f.folder.join("request");
    fs::write(&path, "1 1 0 0 0 0").unwrap();
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - HEARTBEAT - Duration::from_secs(1))
        .unwrap();
    let start = Instant::now();
    r.tick().unwrap(); // stale request -> Radio::stop, one step only
    assert!(start.elapsed() < Duration::from_secs(1));
    assert!(r.audio.handoff.is_some());
    assert_eq!(f.mixer.lock().unwrap().moves, 0);
    assert!(!r.playback.owns());
    drop(r); // bounded shutdown completes both pre/post-move settling
    let s = f.mixer.lock().unwrap();
    assert!(!s.playing && !s.muted);
    assert_eq!(s.moves, 1);
    assert_eq!(s.unloads, 1);
}

#[test]
fn stop_marker_or_signal_drop_runs_full_guarded_cleanup() {
    let f = Fixture::new("drop");
    // Main breaks on stop marker/SIGTERM and drops Radio directly. No req.play
    // false tick or stale heartbeat is needed for the teardown to be safe.
    drop(f.radio());
    let s = f.mixer.lock().unwrap();
    assert!(!s.playing && !s.muted);
    assert!(s.pauses >= 2); // initial Pause + route-triggered resume
    assert_eq!(s.moves, 1);
    assert_eq!(s.unloads, 1);
}

#[test]
fn pause_failure_on_drop_is_bounded_and_never_unloads_owned_sink() {
    let f = Fixture::new("failure");
    f.mixer.lock().unwrap().fail_pause = true;
    let start = Instant::now();
    drop(f.radio());
    assert!(start.elapsed() < Duration::from_secs(7));
    let s = f.mixer.lock().unwrap();
    assert!(s.playing);
    assert_eq!((s.moves, s.unmutes, s.unloads), (0, 0, 0));
}

#[test]
fn failed_move_stays_muted_and_manual_output_move_is_not_overridden() {
    let f = Fixture::new("manual");
    let mut r = f.radio();
    r.stop();
    r.stop(); // observe Paused
    f.mixer.lock().unwrap().fail_move = true;
    advance(&mut r, 1000);
    r.stop(); // mute succeeds, move fails
    assert!(f.mixer.lock().unwrap().muted);
    {
        let mut s = f.mixer.lock().unwrap();
        s.sink = 4; // user chose a different output; do not move or unmute it
        s.fail_move = false;
    }
    r.stop();
    r.stop();
    advance(&mut r, 1000);
    r.stop();
    let s = f.mixer.lock().unwrap();
    assert_eq!(s.sink, 4);
    assert_eq!((s.moves, s.unmutes), (0, 0));
    assert!(s.muted); // explicit conservative recovery, not a desktop blast
    drop(s);
    drop(r);
}

#[test]
fn failed_repause_after_routing_leaves_desktop_stream_muted() {
    let f = Fixture::new("repause");
    let mut r = f.radio();
    r.stop();
    r.stop();
    advance(&mut r, 1000);
    r.stop(); // guarded move causes resume
    f.mixer.lock().unwrap().fail_pause = true;
    advance(&mut r, 6000);
    r.audio.pause_retry = Instant::now();
    r.stop();
    assert!(r.audio.handoff.is_some());
    {
        let s = f.mixer.lock().unwrap();
        assert!(s.playing && s.muted);
        assert_eq!(s.unmutes, 0);
    }
    drop(r); // bounded timeout cannot undo the safety mute
    let s = f.mixer.lock().unwrap();
    assert!(s.muted);
    assert_eq!(s.unmutes, 0);
}

#[test]
fn preexisting_user_mute_is_not_released() {
    let f = Fixture::new("muted");
    f.mixer.lock().unwrap().muted = true;
    let mut r = f.radio();
    r.stop();
    r.stop();
    advance(&mut r, 1000);
    r.stop();
    r.audio.pause_retry = Instant::now();
    r.stop();
    r.stop();
    advance(&mut r, 1000);
    r.stop();
    let s = f.mixer.lock().unwrap();
    assert!(s.muted);
    assert_eq!(s.unmutes, 0);
    assert_eq!(s.unloads, 1);
    drop(s);
    drop(r);
}

#[test]
fn menu_pause_retains_capture_without_starting_desktop_handback() {
    let f = Fixture::new("menu");
    let mut r = f.radio();
    fs::write(f.folder.join("request"), "1 1 0 0 0 1").unwrap();
    r.tick().unwrap();
    r.tick().unwrap();
    assert!(r.playback.owns()); // retained menu-resume credit
    assert!(r.audio.handoff.is_none());
    assert!(r.audio.module.is_some());
    let s = f.mixer.lock().unwrap();
    assert!(!s.playing);
    assert_eq!((s.moves, s.unmutes, s.unloads), (0, 0, 0));
    drop(s);
    drop(r);
}

fn select(f: &Fixture) {
    fs::write(f.folder.join("request"), "1 1 0 0 0 0").unwrap();
}

fn settle_startup(r: &mut Radio) {
    r.tick().unwrap(); // fresh observed Playing + isolated routing
    advance(r, 500);
    r.tick().unwrap();
    assert!(r.startup.is_none());
}

#[test]
fn delayed_volume_gate_waits_for_observed_zero_without_play_or_handback() {
    for reads in 1..=3 {
        let f = Fixture::new(&format!("delayed-gate-{reads}"));
        let mut r = f.cold_radio();
        let identity = fixture_identity(&f);
        f.mixer.lock().unwrap().volume_delay_reads = reads;
        select(&f);
        for tick in 0..reads {
            publish_waiting_tick(&f, &mut r, &format!("gate pending {tick}"));
            assert!(r.audio.handoff.is_none());
            assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
            let s = f.mixer.lock().unwrap();
            assert_eq!((s.volume, s.plays, s.moves, s.unloads), (0.7, 0, 0, 0));
            assert_eq!(s.events.iter().filter(|e| *e == "Volume=0").count(), 1);
        }
        r.tick().unwrap();
        assert_eq!(f.mixer.lock().unwrap().plays, 1);
        f.mixer.lock().unwrap().volume_delay_reads = 0;
        settle_startup(&mut r);
    }
}

fn publish_waiting_tick(f: &Fixture, r: &mut Radio, title: &str) {
    f.mixer.lock().unwrap().metadata_title = title.into();
    fs::write(f.folder.join("request"), "1 1 0 0 1 0").unwrap();
    let identity = ArtIdentity {
        track: String::new(),
        title: title.into(),
        artists: String::new(),
        url: None,
    };
    r.art.current = Some(identity.clone());
    r.art.shared.0.lock().unwrap().completed = Some(ArtResult {
        identity,
        pixels: Ok(vec![1, 2, 3, 4]),
    });
    let token = r.art.next_token + 1;
    r.tick().expect("waiting must keep publishing metadata and art");
    let state = fs::read_to_string(f.folder.join("state")).unwrap();
    assert_eq!(state.lines().nth(1), Some(title));
    assert_eq!(state.lines().nth(3), Some(token.to_string().as_str()));
    let art = fs::read(f.folder.join("art")).unwrap();
    assert_eq!(&art[..8], &token.to_le_bytes());
    assert_eq!(&art[8..], &[1, 2, 3, 4]);
}

fn mutations(s: &Mixer) -> Vec<String> {
    s.events
        .iter()
        .filter(|e| {
            e.starts_with("set-sink-input-")
                || e.starts_with("move-sink-input")
                || e.starts_with("Volume=")
                || *e == "Play"
        })
        .cloned()
        .collect()
}

#[test]
fn delayed_volume_restore_preserves_routing_and_publication_including_menu_resume() {
    for menu in [false, true] {
        let f = Fixture::new(if menu { "delayed-menu-restore" } else { "delayed-restore" });
        let mut r = f.cold_radio();
        let identity = fixture_identity(&f);
        select(&f);
        r.tick().unwrap();
        if menu {
            settle_startup(&mut r);
            fs::write(f.folder.join("request"), "1 1 0 0 0 1").unwrap();
            r.tick().unwrap();
            r.tick().unwrap();
            assert!(r.playback.owns());
            select(&f);
            r.retry_at = Instant::now();
            r.tick().unwrap();
            assert_eq!(f.mixer.lock().unwrap().plays, 2);
        }
        r.tick().unwrap(); // First isolated Playing observation.
        advance(&mut r, 500);
        f.mixer.lock().unwrap().volume_delay_reads = 3;
        publish_waiting_tick(&f, &mut r, "restore pending 1");
        let (before, pauses) = {
            let s = f.mixer.lock().unwrap();
            assert_eq!(s.volume, 0.0);
            assert!(!s.muted && s.playing && s.monitor);
            (mutations(&s), s.pauses)
        };
        for tick in 2..=3 {
            assert!(r.startup.is_some());
            assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
            advance(&mut r, 150);
            publish_waiting_tick(&f, &mut r, &format!("restore pending {tick}"));
            assert!(r.audio.handoff.is_none());
            let s = f.mixer.lock().unwrap();
            assert_eq!(mutations(&s), before, "waiting must not remute, move, Play or repeat Set");
            assert_eq!((s.pauses, s.moves, s.unloads), (pauses, 0, 0));
            assert!(!s.muted && s.playing && s.monitor);
        }
        assert!(r.startup.is_some());
        assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
        publish_waiting_tick(&f, &mut r, "restore confirmed");
        assert!(r.startup.is_none());
        assert_eq!(r.journal.pending_volume(&identity).unwrap(), None);
        let s = f.mixer.lock().unwrap();
        assert_eq!(s.volume, 0.7);
        assert_eq!(mutations(&s), before);
    }
}

#[test]
fn volume_restore_retry_recovers_unapplied_write_without_handback() {
    let f = Fixture::new("restore-retry");
    let mut r = failed_restore(&f, 1, false);
    let identity = fixture_identity(&f);
    let routing = |s: &Mixer| (s.moves, s.unloads, s.starts, s.plays, s.pauses);
    let before = routing(&f.mixer.lock().unwrap());
    for ms in [0, 0, 2000] {
        advance(&mut r, ms);
        r.tick().unwrap();
        assert_eq!(f.mixer.lock().unwrap().restore_attempts, 1);
        assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
        assert!(r.audio.handoff.is_none());
    }
    advance(&mut r, 1100);
    r.tick().unwrap();
    assert!(r.startup.is_none());
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), None);
    let s = f.mixer.lock().unwrap();
    assert_eq!((s.restore_attempts, s.volume, s.sink), (2, 0.7, 9));
    assert_eq!(routing(&s), before);
    assert!(s.monitor && !s.muted);
}

fn failed_restore(f: &Fixture, failures: usize, lost_reply: bool) -> Radio {
    let mut r = f.cold_radio();
    select(f);
    r.tick().unwrap();
    r.tick().unwrap();
    advance(&mut r, 500);
    {
        let mut s = f.mixer.lock().unwrap();
        s.restore_failures = failures;
        s.restore_lost_reply = lost_reply;
    }
    r.tick().unwrap();
    assert!(r.startup.as_ref().unwrap().restore_since.is_some());
    assert!(r.audio.handoff.is_none());
    r
}

#[test]
fn volume_restore_retry_observes_applied_write_with_lost_reply() {
    let f = Fixture::new("restore-lost-reply");
    let mut r = failed_restore(&f, 0, true);
    r.tick().unwrap();
    assert!(r.startup.is_none());
    assert_eq!(r.journal.pending_volume(&fixture_identity(&f)).unwrap(), None);
    let s = f.mixer.lock().unwrap();
    assert_eq!((s.restore_attempts, s.volume), (1, 0.7));
}

#[test]
fn volume_restore_retry_spaces_persistent_failures() {
    let f = Fixture::new("restore-persistent-failure");
    let mut r = failed_restore(&f, 3, false);
    for attempts in 1..=3 {
        for ms in [0, 0, 2000] {
            advance(&mut r, ms);
            r.tick().unwrap();
            assert_eq!(f.mixer.lock().unwrap().restore_attempts, attempts);
            assert!(r.audio.handoff.is_none());
        }
        advance(&mut r, 1100);
        r.tick().unwrap();
        assert_eq!(f.mixer.lock().unwrap().restore_attempts, attempts + 1);
    }
    assert!(r.startup.is_none());
    assert_eq!(f.mixer.lock().unwrap().volume, 0.7);
}

#[test]
fn volume_restore_retry_preserves_manual_positive_volume() {
    let f = Fixture::new("restore-manual-positive");
    let mut r = failed_restore(&f, 1, false);
    f.mixer.lock().unwrap().volume = 0.42;
    advance(&mut r, 3100);
    r.tick().unwrap();
    assert!(r.startup.is_none());
    let s = f.mixer.lock().unwrap();
    assert_eq!((s.restore_attempts, s.volume), (1, 0.42));
}

#[test]
fn volume_restore_retry_does_not_write_to_a_different_identity() {
    let f = Fixture::new("restore-different-owner");
    let mut r = failed_restore(&f, 1, false);
    r.startup.as_mut().unwrap().identity.bus_owner = ":1.999999".into();
    advance(&mut r, 3100);
    r.tick().unwrap();
    assert!(r.startup.is_none());
    assert_eq!(f.mixer.lock().unwrap().restore_attempts, 1);
}

#[test]
fn restored_volume_roundoff_is_accepted_without_repeating_the_write() {
    let f = Fixture::new("restore-roundoff");
    let mut r = f.cold_radio();
    let identity = fixture_identity(&f);
    select(&f);
    r.tick().unwrap();
    f.mixer.lock().unwrap().volume_roundoff = 0.00000001;
    settle_startup(&mut r);
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), None);
    let s = f.mixer.lock().unwrap();
    assert!((s.volume - 0.70000001).abs() < 1e-12);
    assert_eq!(s.events.iter().filter(|e| *e == "Volume=0.7").count(), 1);
}

#[test]
fn refused_volume_gate_fails_closed_and_keeps_the_original_baseline() {
    let f = Fixture::new("refused-gate");
    let mut r = f.cold_radio();
    let identity = fixture_identity(&f);
    f.mixer.lock().unwrap().refuse_volume = true;
    select(&f);
    assert!(r.tick().is_err());
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
    {
        let s = f.mixer.lock().unwrap();
        assert_eq!((s.volume, s.plays, s.moves, s.unloads), (0.7, 0, 0, 0));
        assert!(!s.events.iter().any(|e| e.starts_with("move-sink-input")));
    }
    f.mixer.lock().unwrap().refuse_volume = false;
}

#[test]
fn startup_gate_requires_exact_zero_even_with_restore_roundoff_tolerance() {
    let f = Fixture::new("gate-not-nearly-zero");
    let mut r = f.cold_radio();
    let identity = fixture_identity(&f);
    f.mixer.lock().unwrap().volume_delay_reads = 3;
    select(&f);
    r.tick().unwrap();
    {
        let mut s = f.mixer.lock().unwrap();
        s.pending_volume = None;
        s.volume = 0.00000001;
    }
    r.tick().unwrap();
    assert_eq!(f.mixer.lock().unwrap().plays, 0);
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
    f.mixer.lock().unwrap().volume = 0.0;
    r.tick().unwrap();
    assert_eq!(f.mixer.lock().unwrap().plays, 1);
    f.mixer.lock().unwrap().volume_delay_reads = 0;
    settle_startup(&mut r);
    assert_eq!(f.mixer.lock().unwrap().volume, 0.7);
}

#[test]
fn abort_before_gate_confirmation_supersedes_pending_zero_with_saved_baseline() {
    let f = Fixture::new("abort-pending-gate");
    let mut r = f.cold_radio();
    let identity = fixture_identity(&f);
    f.mixer.lock().unwrap().volume_delay_reads = 3;
    select(&f);
    r.tick().unwrap();
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
    let bus = f.bus.clone();
    let p = player(&bus).unwrap();
    assert!(r.release_volume(&p).unwrap());
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), None);
    assert!(r.startup.is_none());
    for _ in 0..4 {
        assert_eq!(p.get_property::<f64>("Volume").unwrap(), 0.7);
    }
    let s = f.mixer.lock().unwrap();
    assert_eq!((s.volume, s.plays), (0.7, 0));
    assert_eq!(s.events.iter().filter(|e| *e == "Volume=0").count(), 1);
    assert_eq!(s.events.iter().filter(|e| *e == "Volume=0.7").count(), 1);
}

#[test]
fn unconfirmed_volume_restore_keeps_journal_and_capture_even_past_deadline() {
    let f = Fixture::new("restore-never-confirmed");
    let mut r = f.cold_radio();
    let identity = fixture_identity(&f);
    select(&f);
    r.tick().unwrap();
    r.tick().unwrap();
    advance(&mut r, 500);
    f.mixer.lock().unwrap().ignore_volume = true;
    r.tick().unwrap();
    let mut expected = mutations(&f.mixer.lock().unwrap());
    for tick in 0..3 {
        advance(&mut r, 3100);
        publish_waiting_tick(&f, &mut r, &format!("still unconfirmed {tick}"));
        assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
        assert!(r.startup.is_some() && r.audio.handoff.is_none());
        let s = f.mixer.lock().unwrap();
        expected.push("Volume=0.7".into());
        assert_eq!(mutations(&s), expected);
        assert_eq!(s.restore_attempts, tick + 2);
        assert_eq!((s.volume, s.pauses, s.moves, s.unloads), (0.0, 0, 0, 0));
        assert!(s.playing && s.monitor && !s.muted);
    }
    // Settle explicitly so Drop need not spend five real seconds polling.
    f.mixer.lock().unwrap().volume = 0.7;
    r.tick().unwrap();
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), None);
}

#[test]
fn genuine_manual_nonzero_during_pending_restore_is_preserved() {
    let f = Fixture::new("restore-manual-override");
    let mut r = f.cold_radio();
    let identity = fixture_identity(&f);
    select(&f);
    r.tick().unwrap();
    r.tick().unwrap();
    advance(&mut r, 500);
    f.mixer.lock().unwrap().volume_delay_reads = 3;
    r.tick().unwrap();
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
    let before = mutations(&f.mixer.lock().unwrap());
    {
        let mut s = f.mixer.lock().unwrap();
        s.pending_volume = None;
        s.volume = 0.35;
    }
    r.tick().unwrap();
    assert!(r.startup.is_none());
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), None);
    let s = f.mixer.lock().unwrap();
    assert_eq!(s.volume, 0.35);
    assert_eq!(mutations(&s), before);
    assert_eq!((s.pauses, s.moves, s.unloads), (0, 0, 0));
}

#[test]
fn fresh_reselection_advances_pending_restore_before_rearming_the_gate() {
    let f = Fixture::new("reselect-pending-restore");
    let mut r = f.cold_radio();
    let identity = fixture_identity(&f);
    select(&f);
    r.tick().unwrap();
    r.tick().unwrap();
    advance(&mut r, 500);
    f.mixer.lock().unwrap().volume_delay_reads = 3;
    r.tick().unwrap(); // Restore accepted, first read still reports zero.
    assert!(r.startup.as_ref().unwrap().restore_since.is_some());
    fs::write(f.folder.join("request"), "0 0 0 0 0 0").unwrap();
    r.tick().unwrap();
    assert!(r.audio.handoff.is_some());
    assert_eq!(r.requested, Some(false));
    f.mixer.lock().unwrap().volume_delay_reads = 0; // The next gate is immediate.
    let before = mutations(&f.mixer.lock().unwrap());
    let pauses = f.mixer.lock().unwrap().pauses;
    select(&f);
    r.retry_at = Instant::now();
    for _ in 0..2 {
        r.tick().unwrap();
        assert!(r.audio.handoff.is_some());
        assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
        let s = f.mixer.lock().unwrap();
        assert_eq!(mutations(&s), before);
        assert_eq!((s.plays, s.pauses), (1, pauses));
    }
    r.tick().unwrap(); // Restore confirms; fresh gate and Play can now progress.
    assert!(r.audio.handoff.is_none());
    assert_eq!(f.mixer.lock().unwrap().plays, 2);
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
    settle_startup(&mut r);
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), None);
    let s = f.mixer.lock().unwrap();
    assert_eq!((s.volume, s.sink), (0.7, 9));
    assert_eq!(s.events.iter().filter(|e| *e == "Volume=0").count(), 2);
    assert_eq!(s.events.iter().filter(|e| *e == "Volume=0.7").count(), 2);
}

#[test]
fn pending_gate_interrupted_by_menu_or_off_does_not_leave_a_late_zero_after_drop() {
    for menu in [false, true] {
        let f = Fixture::new(if menu { "pending-gate-menu-drop" } else { "pending-gate-off-drop" });
        let identity = fixture_identity(&f);
        let mut r = f.cold_radio();
        f.mixer.lock().unwrap().volume_delay_reads = 3;
        select(&f);
        r.tick().unwrap();
        assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
        fs::write(
            f.folder.join("request"),
            if menu { "1 1 0 0 0 1" } else { "0 0 0 0 0 0" },
        ).unwrap();
        r.tick().unwrap();
        if menu {
            r.tick().unwrap();
            assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
        }
        if let Some(saved) = r.journal.pending_volume(&identity).unwrap() {
            assert_eq!(saved, 0.7);
        }
        assert_eq!(f.mixer.lock().unwrap().plays, 0);
        drop(r);
        let p = player(&f.bus).unwrap();
        for _ in 0..6 {
            assert_eq!(p.get_property::<f64>("Volume").unwrap(), 0.7);
        }
        let s = f.mixer.lock().unwrap();
        assert_eq!((s.volume, s.plays), (0.7, 0));
        assert!(s.pending_volume.is_none());
        assert_eq!(s.events.iter().filter(|e| *e == "Volume=0").count(), 1);
        assert_eq!(s.events.iter().filter(|e| *e == "Volume=0.7").count(), 1);
        assert!(!f.folder.join("volume-state/volume.json").exists());
    }
}

#[test]
fn gate_timeout_stays_latched_until_explicit_off_then_on() {
    let f = Fixture::new("gate-timeout-latch");
    let mut r = f.cold_radio();
    select(&f);
    f.mixer.lock().unwrap().ignore_volume = true;
    r.tick().unwrap();
    advance(&mut r, 3100);
    assert!(r.tick().is_err());
    assert!(r.volume_blocked);
    r.stop(); // Main's error path must not implicitly grant a fresh startup.
    f.mixer.lock().unwrap().ignore_volume = false;
    let before = mutations(&f.mixer.lock().unwrap());
    for _ in 0..4 {
        r.tick().unwrap();
        advance(&mut r, 1000);
        assert!(r.volume_blocked);
        assert_eq!(f.mixer.lock().unwrap().plays, 0);
    }
    {
        let s = f.mixer.lock().unwrap();
        let mut expected = before;
        expected.push("Volume=0.7".into()); // Abort supersedes a possibly pending zero.
        assert_eq!(mutations(&s), expected);
    }
    let after_abort = mutations(&f.mixer.lock().unwrap());
    for _ in 0..3 {
        r.tick().unwrap();
        assert_eq!(mutations(&f.mixer.lock().unwrap()), after_abort);
        assert_eq!(f.mixer.lock().unwrap().plays, 0);
    }
    fs::write(f.folder.join("request"), "0 0 0 0 0 0").unwrap();
    r.tick().unwrap();
    assert!(!r.volume_blocked);
    select(&f);
    r.retry_at = Instant::now();
    r.tick().unwrap();
    assert_eq!(f.mixer.lock().unwrap().plays, 1);
    settle_startup(&mut r);
    assert_eq!(f.mixer.lock().unwrap().volume, 0.7);
}

#[test]
fn pending_restore_supervises_recreated_desktop_stream_without_throttle_or_repeat_set() {
    let f = Fixture::new("restore-recreated-stream");
    let mut r = f.cold_radio();
    select(&f);
    r.tick().unwrap();
    r.tick().unwrap();
    advance(&mut r, 500);
    f.mixer.lock().unwrap().volume_delay_reads = 3;
    r.tick().unwrap();
    assert!(r.startup.as_ref().unwrap().restore_since.is_some());
    {
        let mut s = f.mixer.lock().unwrap();
        s.input_index = 175;
        s.sink = 1;
        s.muted = false;
    }
    r.audio.check = Instant::now() + Duration::from_millis(800);
    r.tick().unwrap(); // Must supervise now, not after the normal stream-check throttle.
    assert_eq!(r.audio.routes.get(&175), Some(&1));
    {
        let s = f.mixer.lock().unwrap();
        let at = |event: &str| s.events.iter().position(|e| e == event).unwrap();
        assert!(at("set-sink-input-mute 175 1") < at("move-sink-input 175 9"));
        assert_eq!((s.sink, s.volume), (9, 0.0));
        assert_eq!(s.events.iter().filter(|e| *e == "Volume=0.7").count(), 1);
        assert_eq!(s.plays, 1);
    }
    r.tick().unwrap();
    assert!(r.startup.is_some());
    r.tick().unwrap();
    assert!(r.startup.is_none());
    let s = f.mixer.lock().unwrap();
    assert_eq!((s.sink, s.volume), (9, 0.7));
    assert_eq!(s.events.iter().filter(|e| *e == "Volume=0.7").count(), 1);
    assert_eq!(s.events.iter().filter(|e| *e == "Volume=0").count(), 1);
}

#[test]
fn pending_restore_can_finish_when_manually_paused_with_no_input() {
    let f = Fixture::new("restore-paused-absent");
    let mut r = f.cold_radio();
    let identity = fixture_identity(&f);
    select(&f);
    r.tick().unwrap();
    r.tick().unwrap();
    advance(&mut r, 500);
    f.mixer.lock().unwrap().volume_delay_reads = 3;
    r.tick().unwrap();
    {
        let mut s = f.mixer.lock().unwrap();
        s.present = false;
        s.playing = false;
    }
    for _ in 0..3 {
        r.tick().unwrap();
    }
    assert!(r.startup.is_none());
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), None);
    let s = f.mixer.lock().unwrap();
    assert_eq!(s.volume, 0.7);
    assert_eq!(s.plays, 1);
    assert_eq!(s.events.iter().filter(|e| *e == "Volume=0.7").count(), 1);
}

#[test]
fn long_menu_during_fresh_reselection_does_not_expire_the_pending_gate() {
    let f = Fixture::new("reselect-pending-gate-long-menu");
    let mut r = f.radio();
    let identity = fixture_identity(&f);
    {
        let mut s = f.mixer.lock().unwrap();
        s.delay_move = true;
        s.resume_on_move = false;
    }
    fs::write(f.folder.join("request"), "0 0 0 0 0 0").unwrap();
    r.tick().unwrap();
    r.tick().unwrap();
    advance(&mut r, 1000);
    r.tick().unwrap(); // Handback's move is accepted but never observed.
    assert!(r.audio.handoff.is_some());
    assert_eq!(f.mixer.lock().unwrap().sink, 9);
    f.mixer.lock().unwrap().volume_delay_reads = 3;
    select(&f);
    r.tick().unwrap(); // Fresh reselection waits for its application gate.
    assert!(r.audio.handoff.is_some());
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
    fs::write(f.folder.join("request"), "1 1 0 0 0 1").unwrap();
    r.tick().unwrap();
    assert!(r.suspended);
    advance(&mut r, 4100);
    r.tick().unwrap();
    assert!(r.suspended && !r.volume_blocked);
    {
        let mut s = f.mixer.lock().unwrap();
        assert_eq!((s.volume, s.plays), (0.7, 0));
        s.delay_move = false;
        s.volume_delay_reads = 0; // Only the already-pending gate remains delayed.
    }
    select(&f);
    r.retry_at = Instant::now();
    for _ in 0..2 {
        r.tick().expect("menu time must not consume the gate confirmation deadline");
        assert!(!r.suspended && !r.volume_blocked);
        assert!(r.audio.handoff.is_some());
        assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
        let s = f.mixer.lock().unwrap();
        assert_eq!((s.volume, s.plays), (0.7, 0));
        assert_eq!(s.events.iter().filter(|e| *e == "Volume=0").count(), 1);
    }
    r.tick().unwrap(); // Zero is finally observed; retained handback can be cancelled.
    assert!(!r.volume_blocked && r.audio.handoff.is_none());
    assert_eq!(f.mixer.lock().unwrap().plays, 1);
    settle_startup(&mut r);
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), None);
    assert_eq!(f.mixer.lock().unwrap().volume, 0.7);
}

#[test]
fn first_play_is_volume_gated_muted_and_routed_before_play() {
    let f = Fixture::new("cold");
    let mut r = f.cold_radio();
    f.mixer.lock().unwrap().string_indices = true;
    select(&f);
    r.tick().unwrap();
    {
        let s = f.mixer.lock().unwrap();
        assert_eq!(s.plays, 1);
        assert!(s.muted && s.monitor && s.module_loaded);
        assert_eq!(s.volume, 0.0);
        let at = |name: &str| s.events.iter().position(|e| e == name).unwrap();
        assert!(at("Volume=0") < at("start monitor"));
        assert!(at("start monitor") < at("set-sink-input-mute 42 1"));
        assert!(at("set-sink-input-mute 42 1") < at("move-sink-input 42 9"));
        assert!(at("move-sink-input 42 9") < at("Play"));
    }
    settle_startup(&mut r);
    let s = f.mixer.lock().unwrap();
    assert!(s.playing && !s.muted && s.monitor);
    assert_eq!((s.sink, s.volume), (9, 0.7));
    drop(s);
    drop(r);
}

#[test]
fn absent_input_is_created_by_play_under_volume_guard_then_routed() {
    let f = Fixture::new("absent");
    let mut r = f.cold_radio();
    {
        let mut s = f.mixer.lock().unwrap();
        s.present = false;
        s.recreate_on_play = true;
    }
    select(&f);
    r.tick().unwrap();
    assert!(r.audio.routes.contains_key(&175));
    assert_eq!(f.mixer.lock().unwrap().volume, 0.0);
    settle_startup(&mut r);
    let s = f.mixer.lock().unwrap();
    assert_eq!((s.sink, s.volume), (9, 0.7));
    assert!(!s.muted);
    drop(s);
    drop(r);
}

#[test]
fn play_can_restore_original_output_without_a_desktop_burst() {
    let f = Fixture::new("play-bounce");
    let mut r = f.cold_radio();
    f.mixer.lock().unwrap().bounce_on_play = true;
    select(&f);
    r.tick().unwrap();
    {
        let s = f.mixer.lock().unwrap();
        assert_eq!(s.volume, 0.0);
        assert!(s.muted);
        assert_eq!(s.sink, 9);
        assert_eq!(
            s.events
                .iter()
                .filter(|e| *e == "move-sink-input 42 9")
                .count(),
            2
        );
    }
    settle_startup(&mut r);
    drop(r);
}

#[test]
fn returning_input_during_handback_does_not_drop_routes_or_kill_capture() {
    let f = Fixture::new("return-to-sink");
    let mut r = f.radio();
    f.mixer.lock().unwrap().bounce_on_release = true;
    r.stop();
    r.stop();
    advance(&mut r, 1000);
    r.stop(); // move acknowledged, but the input is back on the private sink
    r.audio.pause_retry = Instant::now();
    r.stop(); // re-Pause
    r.stop(); // observed Paused
    advance(&mut r, 1000);
    r.stop(); // release revalidates routing and retries the move, still muted
    assert!(!r.audio.routes.is_empty());
    assert!(r.audio.handoff.is_some());
    {
        let s = f.mixer.lock().unwrap();
        assert!(s.monitor && s.muted);
        assert_eq!((s.unmutes, s.unloads), (0, 0));
    }
    r.audio.pause_retry = Instant::now();
    r.stop();
    r.stop();
    advance(&mut r, 1000);
    r.stop();
    assert!(r.audio.handoff.is_none());
    let s = f.mixer.lock().unwrap();
    assert_eq!(s.unloads, 1);
    assert!(!s.muted && !s.monitor);
    drop(s);
    drop(r);
}

#[test]
fn delayed_move_reply_cannot_release_mute_or_stop_capture() {
    let f = Fixture::new("delayed-move");
    let mut r = f.radio();
    {
        let mut s = f.mixer.lock().unwrap();
        s.delay_move = true;
        s.resume_on_move = false;
    }
    r.stop();
    r.stop();
    advance(&mut r, 1000);
    r.stop();
    r.stop();
    advance(&mut r, 1000);
    r.stop();
    assert!(!r.audio.routes.is_empty());
    assert!(r.audio.handoff.is_some());
    {
        let s = f.mixer.lock().unwrap();
        assert_eq!(s.sink, 9);
        assert!(s.monitor && s.muted);
        assert_eq!((s.unmutes, s.unloads), (0, 0));
    }
    // PipeWire finally publishes the acknowledged desktop route.
    f.mixer.lock().unwrap().sink = 1;
    r.stop();
    advance(&mut r, 1000);
    r.stop();
    assert!(r.audio.handoff.is_none());
    drop(r);
}

#[test]
fn occupied_sink_retains_live_monitor_and_can_be_reselected() {
    let f = Fixture::new("foreign");
    let mut r = f.radio();
    {
        let mut s = f.mixer.lock().unwrap();
        s.foreign_input = true;
        s.resume_on_move = false;
    }
    r.stop();
    r.stop();
    advance(&mut r, 1000);
    r.stop();
    r.stop();
    advance(&mut r, 1000);
    r.stop();
    assert!(r.audio.handoff.is_none());
    assert!(r.audio.routes.is_empty());
    assert!(r.audio.module.is_some());
    assert!(f.mixer.lock().unwrap().monitor);
    // Repeated idle closes are throttled, not a 150-ms flood/query loop.
    let calls = f.mixer.lock().unwrap().events.len();
    for _ in 0..10 {
        assert!(!r.audio.close());
    }
    assert_eq!(f.mixer.lock().unwrap().events.len(), calls);
    select(&f);
    r.tick().unwrap();
    settle_startup(&mut r);
    let s = f.mixer.lock().unwrap();
    assert!(s.playing && s.monitor && !s.muted);
    assert_eq!((s.unloads, s.starts), (0, 0)); // reused, no duplicate sink/monitor
    assert_eq!(s.volume, 0.7);
    drop(s);
    drop(r);
}

#[test]
fn retained_sink_restarts_a_dead_monitor_without_loading_a_second_module() {
    let f = Fixture::new("monitor-restart");
    let mut r = f.radio();
    f.mixer.lock().unwrap().monitor = false;
    assert!(r.audio.update(true));
    let s = f.mixer.lock().unwrap();
    assert_eq!(s.starts, 1);
    assert!(s.monitor && s.module_loaded);
    assert!(!s.events.iter().any(|e| e.starts_with("load-module")));
    drop(s);
    drop(r);
}

#[test]
fn initial_user_mute_and_observed_manual_volume_change_are_preserved() {
    let f = Fixture::new("startup-user-state");
    let mut r = f.cold_radio();
    f.mixer.lock().unwrap().muted = true;
    select(&f);
    r.tick().unwrap();
    // A visible user change revokes the application's volume-restore credit.
    f.mixer.lock().unwrap().volume = 0.35;
    settle_startup(&mut r);
    let s = f.mixer.lock().unwrap();
    assert!(s.muted);
    assert_eq!((s.volume, s.unmutes), (0.35, 0));
    drop(s);
    drop(r);
}

#[test]
fn a_distinct_manual_output_during_startup_is_not_recaptured() {
    let f = Fixture::new("startup-manual");
    let mut r = f.cold_radio();
    select(&f);
    r.tick().unwrap();
    f.mixer.lock().unwrap().sink = 4;
    assert!(r.tick().is_err());
    r.stop(); // main's error path: pause and settle, do not move to sink 9/1
    drop(r);
    assert_eq!(f.mixer.lock().unwrap().sink, 4);
}

#[test]
fn unsupported_volume_guard_never_issues_play() {
    let f = Fixture::new("volume-ignored");
    let mut r = f.cold_radio();
    f.mixer.lock().unwrap().ignore_volume = true;
    select(&f);
    r.tick().unwrap();
    assert!(r.audio.handoff.is_none());
    advance(&mut r, 3100);
    assert!(r.tick().is_err());
    assert_eq!(f.mixer.lock().unwrap().plays, 0);
    assert_eq!(r.journal.pending_volume(&fixture_identity(&f)).unwrap(), Some(0.7));
    drop(r);
}

#[test]
fn fresh_selection_reuses_protected_sink_when_desktop_restore_is_stuck() {
    let f = Fixture::new("reselect-stuck");
    let mut r = f.radio();
    fs::write(f.folder.join("request"), "0 0 0 0 0 0").unwrap();
    r.tick().unwrap();
    r.tick().unwrap();
    advance(&mut r, 1000);
    f.mixer.lock().unwrap().fail_move = true;
    assert!(r.tick().is_err()); // mute succeeded, original output unavailable
    r.stop(); // main error path
              // Publish the explicit off selection while handback remains unresolved.
    r.tick().unwrap_err();
    r.stop();
    assert_eq!(r.requested, Some(false));
    select(&f);
    r.tick().unwrap();
    settle_startup(&mut r);
    let s = f.mixer.lock().unwrap();
    assert!(s.monitor && s.playing && !s.muted);
    assert_eq!((s.sink, s.volume, s.unloads), (9, 0.7, 0));
    drop(s);
    f.mixer.lock().unwrap().fail_move = false;
    drop(r);
}

#[test]
fn menu_resume_is_gated_without_spending_menu_time_on_startup_deadline() {
    let f = Fixture::new("menu-resume");
    let mut r = f.cold_radio();
    select(&f);
    r.tick().unwrap();
    r.tick().unwrap(); // observed Playing, startup guard not released yet
    fs::write(f.folder.join("request"), "1 1 0 0 0 1").unwrap();
    r.tick().unwrap();
    r.startup.as_mut().unwrap().began -= Duration::from_secs(100);
    r.tick().unwrap();
    assert!(r.playback.owns());
    select(&f);
    r.retry_at = Instant::now();
    r.tick().unwrap();
    assert_eq!(f.mixer.lock().unwrap().plays, 2);
    settle_startup(&mut r);
    let s = f.mixer.lock().unwrap();
    assert!(s.playing && !s.muted);
    assert_eq!((s.sink, s.volume), (9, 0.7));
    drop(s);
    drop(r);
}

#[test]
fn first_playing_observation_on_menu_entry_is_paused_immediately() {
    let f = Fixture::new("fast-menu");
    let mut r = f.cold_radio();
    select(&f);
    r.tick().unwrap(); // Play succeeded, original status snapshot was Paused.
    fs::write(f.folder.join("request"), "1 1 0 0 0 1").unwrap();
    r.tick().unwrap(); // first Playing observation arrives with the menu flag
    assert!(!f.mixer.lock().unwrap().playing);
    assert!(r.playback.owns()); // only successful Play + observed Playing grants credit
    assert!(r.audio.handoff.is_none());
    drop(r);
}

#[test]
fn manual_pause_during_startup_never_acquires_automatic_resume_from_timeout() {
    let f = Fixture::new("startup-pause");
    let mut r = f.cold_radio();
    select(&f);
    r.tick().unwrap();
    r.tick().unwrap(); // observed Playing
    f.mixer.lock().unwrap().playing = false; // user Pause
    advance(&mut r, 6000);
    r.tick().unwrap();
    assert_eq!(f.mixer.lock().unwrap().plays, 1);
    assert!(!r.playback.owns());
    // Manual Play may complete the still-protected routing transaction.
    f.mixer.lock().unwrap().playing = true;
    settle_startup(&mut r);
    assert_eq!(f.mixer.lock().unwrap().plays, 1);
    drop(r);
}

#[test]
fn pactl_numeric_fields_and_monitor_objects_are_not_confused() {
    // Shape observed read-only on this machine, including a large module id,
    // a corked native Spotify stream, string client ids and a separate capture.
    let sink: Value = serde_json::from_str(
        r#"{
        "index":1552,"owner_module":536870916,"monitor_source":"larp_spotify_72403.monitor"
    }"#,
    )
    .unwrap();
    let input: Value = serde_json::from_str(
        r#"{
        "index":175,"client":"174","sink":1552,"corked":true,"mute":true,
        "properties":{"application.name":"Spotify","object.serial":"175"}
    }"#,
    )
    .unwrap();
    let monitor: Value = serde_json::from_str(r#"{
        "index":200,"source":1553,"properties":{"application.name":"parec","media.category":"Capture"}
    }"#).unwrap();
    assert_eq!(index(&sink["index"]), Some(1552));
    assert_eq!(index(&input["index"]), Some(175));
    assert_eq!(index(&Value::from("1552")), Some(1552));
    assert!(spotify(&input));
    assert!(!spotify(&monitor));
    assert_eq!(index(&monitor["sink"]), None);
    for bad in [
        Value::Null,
        Value::from(-1),
        Value::from(4294967296u64),
        Value::from("n/a"),
    ] {
        assert_eq!(index(&bad), None);
    }
}

#[test]
fn mute_reply_failure_keeps_restore_credit_for_safe_retry() {
    let f = Fixture::new("mute-reply");
    let mut r = f.radio();
    r.stop();
    r.stop();
    advance(&mut r, 1000);
    f.mixer.lock().unwrap().fail_mute_reply = true;
    r.stop();
    assert!(r.audio.guarded.contains_key(&42));
    assert!(f.mixer.lock().unwrap().muted);
    assert_eq!(f.mixer.lock().unwrap().moves, 0);
    r.stop(); // retry sees already-muted stream; credit must not be forgotten
    r.audio.pause_retry = Instant::now();
    r.stop();
    r.stop();
    advance(&mut r, 1000);
    r.stop();
    assert!(!f.mixer.lock().unwrap().muted);
    drop(r);
}

#[test]
fn second_routing_observation_cannot_silently_discard_mute_ownership() {
    let f = Fixture::new("release-recheck");
    let mut r = f.radio();
    r.audio.guarded.insert(42, 1);
    f.mixer.lock().unwrap().muted = true;
    // An input can come back between the phase's first routing check and
    // release_guards' own fresh observation.
    assert!(r.audio.release_guards().is_err());
    assert!(r.audio.guarded.contains_key(&42));
    assert!(r.audio.routes.contains_key(&42));
    assert!(f.mixer.lock().unwrap().monitor);
    drop(r);
}

#[test]
fn missing_thread_local_fixture_never_falls_back_to_desktop_processes() {
    let f = Fixture::new("no-fixture");
    MIXER.with(|slot| *slot.borrow_mut() = None);
    assert!(pactl(&["get-default-sink"]).is_err());
    let mut audio = Audio::new(&f.folder).unwrap();
    assert!(audio.start_capture().is_err());
    assert!(audio.reader.is_none() && audio.pump.is_none());
    drop(audio);
    MIXER.with(|slot| *slot.borrow_mut() = Some(f.mixer.clone()));

    // The fixture is intentionally thread-local: workers must fail closed too.
    let folder = f.folder.clone();
    thread::spawn(move || {
        assert!(pactl(&["get-default-sink"]).is_err());
        let mut audio = Audio::new(&folder).unwrap();
        assert!(audio.start_capture().is_err());
        assert!(audio.reader.is_none() && audio.pump.is_none());
    })
    .join()
    .unwrap();
    assert!(f.mixer.lock().unwrap().events.is_empty());
}

#[test]
fn pause_on_connect_is_not_rearmed_by_stop_or_requested_reset() {
    let f = Fixture::new("greeting");
    let mut r = f.cold_radio();
    r.greeted = false;
    r.requested = None;
    f.mixer.lock().unwrap().playing = true;
    fs::write(f.folder.join("request"), "0 0 0 0 0 0").unwrap();
    r.tick().unwrap();
    assert!(r.greeted);
    assert_eq!(f.mixer.lock().unwrap().pauses, 1);
    for _ in 0..3 {
        r.stop();
        r.requested = None;
        f.mixer.lock().unwrap().playing = true;
        r.tick().unwrap();
    }
    assert_eq!(f.mixer.lock().unwrap().pauses, 1);
}

#[test]
fn failed_connect_pause_is_still_only_attempted_once() {
    let f = Fixture::new("greeting-error");
    let mut r = f.cold_radio();
    r.greeted = false;
    r.requested = None;
    {
        let mut s = f.mixer.lock().unwrap();
        s.playing = true;
        s.fail_pause = true;
    }
    fs::write(f.folder.join("request"), "0 0 0 0 0 0").unwrap();
    assert!(r.tick().is_err());
    r.stop(); // Same recovery used by main.
    r.requested = None;
    r.tick().unwrap();
    assert!(r.greeted);
    assert_eq!(f.mixer.lock().unwrap().pauses, 1);
}

#[test]
fn handback_pause_retries_back_off_and_observed_pause_resets_backoff() {
    let f = Fixture::new("pause-backoff");
    let mut r = f.radio();
    f.mixer.lock().unwrap().fail_pause = true;
    for expected in [2, 4, 8, 16, 30, 30] {
        r.audio.pause_retry = Instant::now();
        r.stop();
        assert_eq!(r.audio.pause_backoff, Duration::from_secs(expected));
        let pauses = f.mixer.lock().unwrap().pauses;
        r.stop();
        assert_eq!(f.mixer.lock().unwrap().pauses, pauses);
    }
    {
        let mut s = f.mixer.lock().unwrap();
        s.playing = false;
        s.fail_pause = false;
    }
    r.stop();
    assert_eq!(r.audio.pause_backoff, Duration::from_secs(1));
}

#[test]
fn orphan_private_sink_cannot_be_recorded_as_startup_origin() {
    let f = Fixture::new("orphan-startup");
    let mut r = f.cold_radio();
    {
        let mut s = f.mixer.lock().unwrap();
        s.orphan_sink = true;
        s.sink = 8;
    }
    select(&f);
    assert!(r.tick().is_err());
    assert!(r.audio.routes.is_empty());
    assert!(r.audio.last_output.is_none());
    let s = f.mixer.lock().unwrap();
    assert_eq!((s.sink, s.plays), (8, 0));
    assert!(!s.events.iter().any(|e| e.starts_with("move-sink-input")));
    drop(s);
    drop(r);
}

fn recreate_stream(f: &Fixture) {
    let mut s = f.mixer.lock().unwrap();
    s.input_index = 175;
    s.sink = 1;
    s.muted = false;
    // Ordinary stream recreation is not a new application startup transaction.
    s.startup_volume_gate = false;
    s.events.clear();
}

#[test]
fn recreated_stream_is_muted_before_routing_then_only_helper_mute_is_released() {
    let f = Fixture::new("recreate");
    let mut r = f.radio();
    recreate_stream(&f);
    assert!(r.audio.update(true));
    assert_eq!(r.audio.routes.get(&175), Some(&1));
    let s = f.mixer.lock().unwrap();
    let at = |event: &str| s.events.iter().position(|e| e == event).unwrap();
    assert!(at("set-sink-input-mute 175 1") < at("move-sink-input 175 9"));
    assert!(at("move-sink-input 175 9") < at("set-sink-input-mute 175 0"));
    assert_eq!(s.sink, 9);
    assert!(!s.muted);
    assert_eq!(s.volume, 0.7);
    drop(s);
    drop(r);
}

#[test]
fn recreated_stream_preserves_preexisting_manual_mute() {
    let f = Fixture::new("recreate-muted");
    let mut r = f.radio();
    recreate_stream(&f);
    f.mixer.lock().unwrap().muted = true;
    assert!(r.audio.update(true));
    let s = f.mixer.lock().unwrap();
    assert_eq!(s.sink, 9);
    assert!(s.muted);
    assert_eq!(s.unmutes, 0);
    drop(s);
    drop(r);
    assert!(f.mixer.lock().unwrap().muted);
}

#[test]
fn recreated_stream_move_failure_keeps_route_and_mute_ownership() {
    for applied in [false, true] {
        let f = Fixture::new(if applied {
            "recreate-lost-reply"
        } else {
            "recreate-failed-move"
        });
        let mut r = f.radio();
        recreate_stream(&f);
        {
            let mut s = f.mixer.lock().unwrap();
            s.fail_private_move = !applied;
            s.lose_private_move_reply = applied;
        }
        assert!(!r.audio.update(true));
        assert_eq!(r.audio.routes.get(&175), Some(&1));
        assert!(r.audio.startup_mutes.contains_key(&175));
        {
            let s = f.mixer.lock().unwrap();
            assert!(s.muted);
            assert_eq!(s.sink, if applied { 9 } else { 1 });
            assert_eq!(s.unmutes, 0);
        }
        drop(r); // Lost replies must not strand an unowned private input.
        let s = f.mixer.lock().unwrap();
        assert!(!s.playing);
        assert_eq!(s.sink, 1);
        assert!(!s.muted);
    }
}

#[test]
fn orphan_private_sink_cannot_be_recorded_as_recreated_stream_origin() {
    let f = Fixture::new("orphan-recreate");
    let mut r = f.radio();
    recreate_stream(&f);
    {
        let mut s = f.mixer.lock().unwrap();
        s.orphan_sink = true;
        s.sink = 8;
    }
    assert!(!r.audio.update(true));
    assert!(!r.audio.routes.contains_key(&175));
    assert_ne!(r.audio.last_output, Some(8));
    assert_eq!(f.mixer.lock().unwrap().sink, 8);
    drop(r);
}

#[test]
fn final_drop_rechecks_throttled_close_when_sink_has_become_empty() {
    let f = Fixture::new("final-retry");
    let mut r = f.radio();
    r.audio.routes.clear();
    f.mixer.lock().unwrap().foreign_input = true;
    assert!(!r.audio.close());
    {
        let mut s = f.mixer.lock().unwrap();
        s.foreign_input = false;
        s.present = false;
    }
    assert!(!r.audio.close()); // Still throttled.
    drop(r);
    assert_eq!(f.mixer.lock().unwrap().unloads, 1);
}

#[test]
fn final_drop_never_unloads_occupied_or_unverifiable_sink() {
    for mode in 0..3 {
        let f = Fixture::new(&format!("final-unsafe-{mode}"));
        let mut r = f.radio();
        r.audio.routes.clear();
        {
            let mut s = f.mixer.lock().unwrap();
            s.present = false;
            s.foreign_input = mode == 0;
            s.fail_input_list = mode == 1;
            s.unknown_input_sink = mode == 2;
        }
        assert!(!r.audio.close());
        drop(r);
        assert_eq!(f.mixer.lock().unwrap().unloads, 0);
    }
}

#[test]
fn state_write_failure_does_not_abort_a_playing_tick_or_stop_capture() {
    let f = Fixture::new("state-error");
    let mut r = f.radio();
    select(&f);
    fs::create_dir(f.folder.join("state.tmp")).unwrap();
    assert!(r.tick().is_ok());
    assert!(r.tick().is_ok());
    let s = f.mixer.lock().unwrap();
    assert!(s.playing && s.monitor);
    assert_eq!((s.pauses, s.unloads), (0, 0));
    drop(s);
    fs::remove_dir(f.folder.join("state.tmp")).unwrap();
    drop(r);
}

#[test]
fn completed_art_write_failure_is_nonfatal_through_tick() {
    let f = Fixture::new("art-error");
    let mut r = f.radio();
    fs::write(f.folder.join("request"), "1 1 0 0 1 0").unwrap();
    // Empty metadata creates this identity without issuing any network request.
    let identity = ArtIdentity {
        track: String::new(),
        title: String::new(),
        artists: String::new(),
        url: None,
    };
    r.art.current = Some(identity.clone());
    r.art.shared.0.lock().unwrap().completed = Some(ArtResult {
        identity,
        pixels: Ok(vec![0; 4]),
    });
    fs::create_dir(f.folder.join("art.tmp")).unwrap();
    assert!(r.tick().is_ok());
    assert!(r.tick().is_ok());
    let s = f.mixer.lock().unwrap();
    assert!(s.playing && s.monitor);
    assert_eq!((s.pauses, s.unloads), (0, 0));
    drop(s);
    fs::remove_dir(f.folder.join("art.tmp")).unwrap();
    drop(r);
}

#[test]
fn recreated_stream_unconfirmed_move_cannot_release_safety_mute() {
    let f = Fixture::new("recreate-unconfirmed");
    let mut r = f.radio();
    recreate_stream(&f);
    f.mixer.lock().unwrap().delay_move = true;
    assert!(!r.audio.update(true));
    assert_eq!(r.audio.routes.get(&175), Some(&1));
    assert!(r.audio.startup_mutes.contains_key(&175));
    let s = f.mixer.lock().unwrap();
    assert_eq!(s.sink, 1);
    assert!(s.muted);
    assert_eq!(s.unmutes, 0);
    drop(s);
    drop(r);
}

#[test]
fn recreated_stream_lost_mute_reply_retains_restore_credit_before_move() {
    let f = Fixture::new("recreate-mute-reply");
    let mut r = f.radio();
    recreate_stream(&f);
    f.mixer.lock().unwrap().fail_mute_reply = true;
    assert!(!r.audio.update(true));
    assert_eq!(r.audio.routes.get(&175), Some(&1));
    assert!(r.audio.startup_mutes.contains_key(&175));
    let s = f.mixer.lock().unwrap();
    assert!(s.muted);
    assert!(!s.events.iter().any(|e| e == "move-sink-input 175 9"));
    drop(s);
    drop(r);
    assert!(!f.mixer.lock().unwrap().muted);
}

#[test]
fn final_drop_resolves_loaded_module_when_initial_sink_discovery_was_missing() {
    let f = Fixture::new("final-resolve");
    let mut r = f.radio();
    r.audio.routes.clear();
    r.audio.sink = None;
    f.mixer.lock().unwrap().present = false;
    r.audio.close_retry = Instant::now() + Duration::from_secs(30);
    drop(r);
    let s = f.mixer.lock().unwrap();
    assert_eq!(s.unloads, 1);
    assert!(!s.monitor && !s.module_loaded);
}

fn fixture_identity(f: &Fixture) -> volume_guard::Identity {
    volume_guard::Identity::from_process(
        std::process::id(),
        f._server.unique_name().unwrap().as_str(),
    )
    .unwrap()
}

#[test]
fn startup_persists_volume_baseline_before_mute_and_clears_after_completion() {
    let f = Fixture::new("journal-startup");
    let mut r = f.cold_radio();
    let identity = fixture_identity(&f);
    select(&f);
    r.tick().unwrap(); // Mock setter verifies the record already exists at Volume=0.
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
    assert_eq!(f.mixer.lock().unwrap().volume, 0.0);
    settle_startup(&mut r);
    assert_eq!(f.mixer.lock().unwrap().volume, 0.7);
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), None);
    assert!(!f.folder.join("volume-state/volume.json").exists());
    drop(r);
}

#[test]
fn manual_nonzero_volume_during_startup_clears_journal_without_restoring_baseline() {
    let f = Fixture::new("journal-manual");
    let mut r = f.cold_radio();
    let identity = fixture_identity(&f);
    select(&f);
    r.tick().unwrap();
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
    {
        let mut s = f.mixer.lock().unwrap();
        s.volume = 0.35;
        s.events.clear();
    }
    settle_startup(&mut r);
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), None);
    let s = f.mixer.lock().unwrap();
    assert_eq!(s.volume, 0.35);
    assert!(!s.events.iter().any(|e| e.starts_with("Volume=")));
    drop(s);
    drop(r);
}

#[test]
fn unresolved_matching_volume_journal_blocks_automatic_startup_and_survives_restart() {
    let f = Fixture::new("journal-pending");
    let identity = fixture_identity(&f);
    {
        let mut r = f.cold_radio();
        r.journal.save(&identity, 0.7).unwrap();
        f.mixer.lock().unwrap().volume = 0.0;
        select(&f);
        assert!(r.tick().is_err());
        assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
        assert_eq!(f.mixer.lock().unwrap().plays, 0);
    }
    // Reconstruct the helper on the same private bus/process identity. Neither
    // normal startup nor Drop may silently treat an old zero as a new baseline.
    let mut r = f.cold_radio();
    assert_eq!(r.journal.pending_volume(&identity).unwrap(), Some(0.7));
    select(&f);
    assert!(r.tick().is_err());
    let s = f.mixer.lock().unwrap();
    assert_eq!((s.volume, s.plays), (0.0, 0));
    assert!(!s.events.iter().any(|e| e.starts_with("Volume=")));
    drop(s);
    drop(r);
}

#[test]
fn reconstructed_helper_requires_explicit_recovery_policy_and_observed_pause() {
    use volume_guard::RecoveryPolicy;
    let f = Fixture::new("journal-recovery-policy");
    let identity = fixture_identity(&f);
    {
        let mut r = f.cold_radio();
        r.journal.save(&identity, 0.7).unwrap();
        f.mixer.lock().unwrap().volume = 0.0;
    }
    let r = f.cold_radio();
    for (paused, policy, expected) in [
        (true, RecoveryPolicy::default(), None),
        (false, RecoveryPolicy::RestoreJournaledMute, None),
        (true, RecoveryPolicy::RestoreJournaledMute, Some(0.7)),
    ] {
        assert_eq!(
            r.journal
                .recover_candidate(&identity, 0.0, paused, policy)
                .unwrap(),
            expected
        );
    }
    let s = f.mixer.lock().unwrap();
    assert_eq!((s.volume, s.plays), (0.0, 0));
    assert!(!s.events.iter().any(|e| e.starts_with("Volume=")));
    drop(s);
    drop(r);
}

#[test]
fn explicit_volume_recovery_pauses_then_restores_and_clears_record() {
    let f = Fixture::new("explicit-recovery");
    let identity = fixture_identity(&f);
    let mut journal = volume_guard::VolumeJournal::open(f.folder.join("volume-state")).unwrap();
    journal.save(&identity, 0.7).unwrap();
    {
        let mut s = f.mixer.lock().unwrap();
        s.volume = 0.0;
        s.sink = 1; // Recovery must also be safe on the normal desktop output.
        s.playing = true;
    }
    recover_volume_on_bus(&f.bus, &mut journal).unwrap();
    assert_eq!(journal.pending_volume(&identity).unwrap(), None);
    assert!(!f.folder.join("volume-state/volume.json").exists());
    let s = f.mixer.lock().unwrap();
    assert_eq!(s.volume, 0.7);
    assert!(!s.playing);
    assert_eq!((s.pauses, s.plays, s.moves, s.unloads), (1, 0, 0, 0));
    assert_eq!(s.sink, 1);
    assert_eq!(
        s.events
            .iter()
            .map(String::as_str)
            .filter(|e| e.starts_with("Volume="))
            .collect::<Vec<_>>(),
        vec!["Volume=0.7"]
    );
    assert!(!s.events.iter().any(|e| e.starts_with("move-sink-input")));
}

#[test]
fn explicit_volume_recovery_preserves_nonzero_manual_volume_and_clears_record() {
    let f = Fixture::new("explicit-recovery-manual");
    let identity = fixture_identity(&f);
    let mut journal = volume_guard::VolumeJournal::open(f.folder.join("volume-state")).unwrap();
    journal.save(&identity, 0.7).unwrap();
    f.mixer.lock().unwrap().volume = 0.35;
    recover_volume_on_bus(&f.bus, &mut journal).unwrap();
    assert_eq!(journal.pending_volume(&identity).unwrap(), None);
    assert!(!f.folder.join("volume-state/volume.json").exists());
    let s = f.mixer.lock().unwrap();
    assert_eq!(s.volume, 0.35);
    assert!(s.playing);
    assert_eq!((s.pauses, s.plays, s.moves, s.unloads), (0, 0, 0, 0));
    assert!(s.events.is_empty());
}

#[test]
fn explicit_volume_recovery_without_matching_record_never_pauses() {
    for mismatched in [false, true] {
        let f = Fixture::new(if mismatched {
            "explicit-recovery-mismatch"
        } else {
            "explicit-recovery-missing"
        });
        let mut journal = volume_guard::VolumeJournal::open(f.folder.join("volume-state")).unwrap();
        let mut identity = fixture_identity(&f);
        identity.start_time_ticks += 1;
        if mismatched {
            journal.save(&identity, 0.7).unwrap();
        }
        f.mixer.lock().unwrap().volume = 0.0;
        assert!(recover_volume_on_bus(&f.bus, &mut journal).is_err());
        assert_eq!(
            journal.pending_volume(&identity).unwrap(),
            mismatched.then_some(0.7)
        );
        let s = f.mixer.lock().unwrap();
        assert_eq!(s.volume, 0.0);
        assert!(s.playing);
        assert_eq!((s.pauses, s.plays, s.moves, s.unloads), (0, 0, 0, 0));
        assert!(s.events.is_empty());
    }
}
