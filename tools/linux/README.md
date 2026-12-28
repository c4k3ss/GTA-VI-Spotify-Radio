# Spotify Radio on Linux / Proton

This branch integrates upstream v0.3.5 and documentation through `b8f305e`,
with the Linux fixes from upstream #42 and #43. It builds a Windows x64 ASI
for the runner, embedding a native Linux helper. The ASI starts that helper
through Wine; inside Steam Runtime it uses
`steam-runtime-launch-client --host`. No Python wrapper, separate Spotify
startup script or Spotify API key is needed. Keep your normal game launcher
and any save/session protections.

## Upstream integration

The v0.3.5 hook-allocation fix (`355f689`, #47) searches below the game image
when no nearby memory is available above it. This fixes missing station icons
and song names on Coroq. Linux playback, routing and recovery are unchanged;
the fix has not yet been tested in game on Linux. The branch remains MIT.

Integrated from upstream v0.3.4 (`e0b16ef`) and main (`bc7a703`):

- Logged paths replace the Windows profile with `%USERPROFILE%` and the
  account/profile component with `<user>`; native Linux logs use `$HOME` and
  `<user>`. Redaction changes log output only, never real paths, routing,
  recovery, hooks or state files.
- Complete ASI log lines are buffered and serialized with a process-local
  mutex, including retries after interrupted/short writes. This does not
  promise atomic writes across processes or separate loaded DLL instances.
- The default Windows build retains upstream's in-process exit guard,
  per-device volume recovery, missing-media-session handling, UI Automation
  artist catch-up, COM decoder lifetime fix and renamed-repository updater.
  Updated Windows compatibility reports remain explicitly Windows reports.

Linux-specific choices:

- The native MPRIS/PipeWire helper remains responsible for playback, metadata,
  routing, menu pause, volume journaling and recovery. Windows window/console
  exit hooks are not compiled into the Linux feature. Missing bridge startup
  stops link/capture rather than falling back to Windows media/volume APIs.
- Linux auto-update stays off. No Windows release is installed automatically.
- The v0.3.4 peak-gate increase (`65ec96f`) applies only to Windows: its reported failures come from
  Windows 7.1 WASAPI capture amplified by `1/V_LOW`. The Linux helper captures
  PipeWire S16LE at gain 1, so pre-gain samples remain within [-1, 1] and do
  not trip the existing +6 dB gate.

Upstream's Discord release announcement workflow is not adopted in this fork.
No release or account integration is enabled by this source update.

The published `linux-proton-v0.3.3.2` release predates #42/#43 and this
integration; build from source for these changes.

## Tested setup

**The v0.3.4 integration was player-tested on 2026-12-27** on CachyOS,
Proton Experimental, LarpCity v1.3.1-linux, ViceHook, GTA VI Xbox Series
1.0.2.1 and native desktop Spotify. The latest short run confirmed:

- In-car audio, song metadata, station icon and changing covers.
- Menu pause and resume (map pause was also confirmed on earlier Linux builds).
- D-pad left + B/X to skip tracks.
- Closing the game and returning Spotify to desktop output; the helper logged
  `Spotify output handback settled`.

An earlier run left Spotify routed to the virtual output after exit and needed
manual rerouting. The latest run completed handback, but this does not establish
that intermittent exit recovery issues are resolved.

This does not validate other runners. VODKA, Larp-More-Better, other
distributions, Steam Deck and Flatpak Spotify remain unverified. Windows
reports in the main README are not Linux test results. Long-session, world
radio, forced-kill and audio-server restart behavior need more testing.

## Install / update

1. Close the game. Download `vi_radio.zip` and `SHA256SUMS.txt` from the
   [Linux fork's releases](https://github.com/vantajem/GTA-VI-Spotify-Radio-Linux/releases).
   Check the release notes: older binaries do not contain every change here.
   Verify the ZIP's SHA-256 before extracting.
2. Put its `vi_radio.asi` in `Larp/mods` beside ViceHook, replacing the previous
   ASI. Keep only one copy. The separate DLL is the same binary under another
   name; do not install both. PDB symbols are optional.
3. Keep `vi_radio.toml` and your normal game launcher. Remove an old
   `vi_radio.py` wrapper if present; do not run both bridges.
4. Install PipeWire with its PulseAudio compatibility service, `pactl` and
   `parec` (`pipewire-pulse` and `libpulse` on CachyOS). Open native desktop
   Spotify, load a song, then start the game normally and select Spotify.

The runner must retain access to your desktop session bus and PulseAudio
socket. The Linux data directory (`LARP_LINUX_DATA`, otherwise
`$HOME/.local/share/larp`) must be mapped into Wine. The ASI uses Wine's path
conversion APIs; Z: is a compatibility fallback when that API is unavailable.
Wine detection also probes `ntdll!wine_get_version`.

Linux updates are manual. Windows self-update is disabled in this build.
Do not replace an ASI while the game is running.

## Settings and behavior

- `album_art = true`: use the current cover; default off. HTTPS PNG/JPEG
  covers are downloaded asynchronously and cropped to 256×256.
- `controller_skip = true`: hold d-pad left and tap B/Circle for next,
  X/Square for previous. XInput, HID and already-open SDL3 controllers are
  observed without initializing SDL or consuming the game's events. Mirrored
  input is deduplicated; the game must own the foreground window.
- `volume_db`: station gain from −20 to +10 dB.
- `world_radios`: retained upstream setting, not separately validated here.

Menu/map pause freezes playback the mod owns and retains the capture output.
Closing a menu does not deliberately resume an observable manual pause.
A redundant manual Pause while Spotify is already mod-paused cannot be
distinguished through MPRIS. No sample-exact pause timing is promised.

Leaving a car is not itself a command to pause. While the game still plays
the station as your radio, audio can continue from the car. Once station
ownership ends, the Linux controller uses a 300 ms debounce plus polling
before pausing, rather than the previous five-second silent grace period.

Linux does not implement upstream's optional `continuous_playback` mode
(keep advancing silently after leaving the station), playing handback for
`pause_on_start = false`, Windows local-file normalization or Windows
accessibility-based artist enrichment.

## Audio routing and recovery

The helper routes Spotify to a private virtual output and reads its monitor
at 48 kHz, stereo S16LE. It publishes a counter plus a 32-slot shared PCM ring
for the ASI's mixer. Captured samples are discarded across menu transitions
instead of replaying stale buffered sound.

Startup prepares/protects the route before playback. Handback waits for the
observed pause and audio tail, restores the route muted, then checks for a
routing-triggered resume before restoring the previous mute state. Existing
manual output/mute changes are not intentionally overwritten.

A successful MPRIS volume write is not an immediate readback confirmation.
Startup waits across ticks for an observed exact zero before issuing Play.
If zero is still unconfirmed after three seconds, capture startup is blocked
until the station is deselected/reselected. Volume restoration is retried at
three-second intervals only while the same Spotify instance still reports zero,
with the journal retained while its readback is pending; that wait does
not restart capture or suppress metadata/cover publication.

New Spotify inputs are muted before moving them into capture; only mutes
applied by the helper are released after routing is observed. Detection is
still polled, so playback before discovery is not covered. Private outputs
from another helper are never accepted as a desktop restoration target.
Unsettled handback Pause retries back off to at most once every 30 seconds;
the deadline still never grants permission to release audio.

An uncertain restoration fails conservatively: Spotify can remain muted or
on a retained virtual output rather than burst through the desktop speakers.
After closing the game, pause Spotify, select your speakers/headphones in the
desktop mixer, and restore Spotify's mute/volume if necessary. SIGKILL,
audio-server restart, newly recreated streams and manual route changes are
not covered by a guarantee of silent recovery.

Before applying the temporary application-volume gate, the helper durably
saves its previous value under `$XDG_STATE_HOME/vi-radio`, or
`$HOME/.local/state/vi-radio`. An exclusive lock prevents concurrent helpers
from sharing this journal. Recovery is tied to Spotify's unique D-Bus owner,
PID, process start time and boot ID; a restarted Spotify is not the same owner.

After an abrupt helper death, volume restoration is **not automatic**: MPRIS
cannot distinguish the helper's zero from a later manual zero. With the game
and helper closed, either restore the volume manually in Spotify, or explicitly
accept that ambiguity using a native helper build:

```sh
vi_radio_host --recover-volume
```

From a source checkout, the equivalent is:

```sh
cargo +1.100.1 run --locked --release --manifest-path tools/linux/host/Cargo.toml -- --recover-volume
```

The command requires the matching Spotify instance, pauses it and observes it
paused before restoring the saved volume. It does not move streams or remove
old sinks. A nonzero volume is left untouched. Restore records are cleared
after successful recovery or an observed volume override, not on a failed
restore. A matching unresolved guard blocks a new capture until resolved.
Journal write/lock failures also block capture before changing volume.

Cover and metadata publication errors are logged without stopping playback.

Logs: `vi_radio.log` beside the ASI and `vi_radio_host.log` under the Linux
data directory. Logged paths hide personal home/profile prefixes and user-name
components; actual paths on disk are unchanged. Controller edge/queue logs
help distinguish input rejection from a failed MPRIS command. Attach relevant
logs to a bug report.

## Build

See [BUILD.md](BUILD.md) for the static-musl helper and ASI cross-build.
The helper does not require the build host's glibc, but still requires the
host's audio utilities and services.
