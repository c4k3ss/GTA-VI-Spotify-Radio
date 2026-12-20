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
                Ok(Value::Array(inputs).to_string())
            }
            ["-f", "json", "list", "source-outputs"] => Ok(if s.monitor {
                serde_json::json!([{"index": 90, "source": "99", "properties": {
                    "application.name": "parec", "media.name": "larp_spotify monitor",
                    "media.category": "Capture"
                }}]).to_string()
            } else { "[]".into() }),
            ["-f", "json", "list", "sinks"] => Ok(serde_json::json!([
                {"index": 1, "name": "desktop", "monitor_source": "desktop.monitor"},
                {"index": if s.string_indices { Value::from("9") } else { Value::from(9) },
                 "name": format!("larp_spotify_{}", std::process::id()),
                 "owner_module": 536870916u32, "monitor_source": format!("larp_spotify_{}.monitor", std::process::id())}
            ]).to_string()),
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
                assert!(s.muted, "startup must mute before routing");
                assert_eq!(s.volume, 0.0, "application gate must precede route changes");
                if !s.delay_move { s.sink = 9; }
                Ok(String::new())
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
        HashMap::new()
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).volume
    }

    #[zbus(property)]
    fn set_volume(&mut self, volume: f64) {
        let mut s = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if volume != 0.0 {
            assert!(
                !s.playing || !s.present || s.sink == 9,
                "volume restore must not expose desktop audio"
            );
        }
        if !s.ignore_volume {
            s.volume = volume;
        }
        s.events.push(format!("Volume={volume}"));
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
        let folder = std::env::temp_dir()
            .join(format!("vi-handoff-{}-{label}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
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
        for name in ["audio", "request", "state", "state.tmp"] {
            let _ = fs::remove_file(self.folder.join(name));
        }
        let _ = fs::remove_dir(&self.folder);
    }
}

fn advance(radio: &mut Radio, ms: u64) {
    radio.audio.started -= Duration::from_millis(ms);
    if let Some(startup) = radio.startup.as_mut() {
        startup.began -= Duration::from_millis(ms);
        if let Some(since) = startup.routed_since.as_mut() {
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
    assert!(r.tick().is_err());
    assert_eq!(f.mixer.lock().unwrap().plays, 0);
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
