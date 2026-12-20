# Spotify Radio on Proton (experimental)

This branch is based on upstream **v0.3.3**. It still builds a **Windows x64 DLL**
for the runner. The `linux-proton` build embeds a native Linux helper and starts it
automatically through Wine when the ASI loads. Under Steam Runtime it uses
`steam-runtime-launch-client --host` so host PipeWire utilities remain available.
No Python launcher wrapper or PyGObject is required. The upstream Windows
release does not include this.

The player confirmed **v0.3.3 working in-game on CachyOS/LarpCity** on
2026-12-19. The session log records the new icon slot, song metadata, cover
textures and PipeWire audio with nonzero peaks. This is an initial test, not
validation of every feature or runner. Download `linux-proton-v0.3.3.1`
for this version; the v0.3.2 preview is retained only as an older fallback.
See the [local rebase/build report](../../docs/linux-proton-v0.3.3-rebase.md)
for exact validation commands and conflict decisions.

The ASI is still loaded by ViceHook from `Larp/mods`. The game launcher (for
example LarpCity's `jogar.sh`) still starts LarpCity/Proton and may mount shared
saves or prevent two game sessions; it no longer has to run a Spotify script.
If an older launcher wraps the game with `tools/linux/vi_radio.py`, remove only
that wrapper when switching to the self-starting ASI. Do not run both bridges.

## Install

### Prebuilt Linux/Proton release

For the historical v0.3.2 preview, download `vi_radio.zip` from this fork's
[releases](https://github.com/vantajem/GTA-VI-Spotify-Radio-Linux/releases)
and verify it against `SHA256SUMS.txt`. With the game closed, extract
`vi_radio.asi` into `Larp/mods` next to ViceHook. Keep only one copy of the mod.
Keep your existing configuration and launcher. Do not run the old Python bridge.
The ASI contains the native helper; there is no separate helper to install.
Install `pipewire-pulse` and `libpulse` on CachyOS (`pactl` and `parec` must
be available), and use the native Spotify desktop client in the same session.
See steps 3–4 below for session access and playback details.

For changing covers, add `album_art = true` to `vi_radio.toml`; it is off
by default. The release's `vi_radio.dll` is an alternative filename of the
same binary, **not** a second plugin to install alongside the ASI.
`vi_radio.pdb` is optional debugging information, not required to play.
Updates are manual in this build.

The first binary release was built on CachyOS with glibc 2.44. It is not a
portable, all-distribution Linux build: older glibc versions may require a
source build. Other runners, Flatpak Spotify and Steam Deck remain unverified.

### Build from source

1. On x86-64 Linux, from `asi/`, using the project's Rust toolchain and the
   Windows MSVC SDK, run:

   ```sh
   cargo build --locked --release --target x86_64-pc-windows-msvc --features linux-proton
   ```

   This also builds and embeds `tools/linux/host` for x86-64 Linux. Cross-compiling
   the ASI requires an MSVC-compatible linker and Windows SDK/CRT import
   libraries. A local build used `lld-link`, `xwin` libraries and
   `-C target-feature=+crt-static`. The nested native-helper build clears
   `CARGO_ENCODED_RUSTFLAGS` and `RUSTFLAGS` and explicitly uses
   `-C target-feature=-crt-static` for Linux: statically linking glibc can crash
   artwork DNS resolution.
2. With the game closed, copy `target/x86_64-pc-windows-msvc/release/vi_radio.dll`
   to `Larp/mods/vi_radio.asi` for LarpCity with ViceHook. Load only one copy.
   Self-update is disabled in this feature build so a Windows release cannot
   replace the Linux/Proton ASI.
3. On the Linux host install PipeWire with its PulseAudio compatibility service,
   `pactl` and `parec`. On CachyOS these are provided by `pipewire-pulse` and
   `libpulse`. Start the native Spotify client and load a song, then start the
   game normally. The ASI starts its embedded host helper itself. The Wine `Z:`
   drive must see `LARP_LINUX_DATA` (or `$HOME/.local/share/larp` if unset);
   the runner must preserve access to the session bus and PulseAudio socket.
   Keep any unrelated save-mount and session-lock rules.
4. Select **Spotify** on the radio wheel. The helper pauses Spotify on initial
   connection if the station isn't selected, plays it when tuned in, and pauses
   it when tuned away after the station grace period.

## How it works

The native helper talks to `org.mpris.MediaPlayer2.spotify` on the session bus.
It routes Spotify playback streams to a temporary virtual output and reads
the monitor at 48 kHz, stereo, signed 16-bit PCM. The private `audio` file
contains a little-endian u32 block counter and 32 circular slots of 960 frames
each. The host writes a slot before publishing the incremented counter.
The ASI converts the samples to floats for the existing game mixer and beat
tracker. The helper restores the previous output on normal shutdown. A stalled
request stops audio after three seconds; the helper waits up to 30 seconds for
the ASI to resume before cleaning up. A normal unload stops it immediately.

Check `vi_radio.log` for `Linux bridge: native helper ready`, `Linux MPRIS`,
`PipeWire: ready` and a nonzero `peak`. Host errors are appended to
`vi_radio_host.log` under the Linux data directory.
If routing fails, the helper tries to return the stream to the desktop.
If the game or helper is killed abruptly, use the desktop mixer to move Spotify
back to your speakers. The helper needs no Spotify API key.

### Historical v0.3.2 testing and current limitations

In the v0.3.2 preview, the self-starting native helper and in-car audio were
confirmed on CachyOS with LarpCity v1.3.1-linux, ViceHook, Proton Experimental and Spotify via
spotify-launcher. The Linux feature build embeds the built-in icon as RGBA
pixels at compile time instead of using Proton's unavailable WinRT decoder
(`0x80040154`). Set `album_art = true` in `Larp/mods/vi_radio.toml` to show the
current song's cover in the wheel; the default remains `false`. The helper
obtains `mpris:artUrl` from Spotify, downloads HTTPS PNG/JPEG artwork, and
publishes a 256×256 image to the ASI. Covers may take a few seconds to appear.
The v0.3.2 icon and changing covers were confirmed in-game on the tested LarpCity
setup. Windows local-file normalization and Windows accessibility lookups are
not ported. Other runners,
controllers, Flatpak clients and Steam Deck are unverified. The native helper
is built for x86-64 Linux with the build host's GNU libc; older distributions
may need a build on that system.

The Linux controller uses the upstream v0.3.3 wheel-based own-radio tracking
and `volume_db` game-output gain, while keeping the native 48 kHz stereo PCM
path (Windows capture-session volume compensation and 7.1 capture are not
needed for that path). Covers still use asynchronous HTTPS fetching and
token-matched RGBA publications. The new upstream station row and independently
owned icon slot are retained; no donor row or Vault icon slot is restored.
`continuous_playback` and `pause_on_start = false` / playing hand-back remain
Windows-only: the Linux helper retains its pause-on-connect and five-second
tune-away grace behavior. Self-update remains disabled for `linux-proton`.

For broader v0.3.3 validation, manually test ASI/helper startup,
wheel name/icon and other stations, song/artist updates, tune-in/out and car exit,
house/world radios, controller skip, in-game audio levels/beat tracking,
rapid cover changes, save/world reloads, helper failure recovery and normal
shutdown/output restoration. No game was launched for this source rebase.
