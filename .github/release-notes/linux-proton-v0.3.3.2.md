# Spotify Radio — Linux/Proton v0.3.3.2

Linux/Proton update based on upstream **v0.3.3**. These changes were merged
into the official `linux` branch in
[PR #37](https://github.com/c4k3ss/GTA-VI-Spotify-Radio/pull/37).
This is not upstream v0.3.4 and does not include its Windows release-candidate fixes.

## Changes since the previous Linux release

- Pause Spotify when opening the game menu/map.
- Prevent brief desktop audio bursts when capturing Spotify, turning the
  radio off or closing the game with Alt+F4.
- Pause shortly after the game stops playing the selected radio, rather than
  letting Spotify advance silently for the previous five-second grace period.
  A car that keeps its radio playing can still be heard outside.
- Fix B/X next/previous controls on LarpCity. Observe already-open SDL3 pads
  alongside XInput/HID and deduplicate mirrored inputs.
- Embed a static-musl helper instead of depending on the build host's glibc.
- Detect Wine through its API and convert paths through Wine's path APIs.
- Separate confirmed Linux compatibility from upstream Windows test reports
  in the documentation.

Automatic helper startup, song metadata, the Spotify icon and optional album
covers remain included. No Python wrapper or separate Spotify launcher script.

## Install / update

1. Close the game and back up the previous ASI.
2. Download `vi_radio.zip` and check it against `SHA256SUMS.txt`.
3. Replace `Larp/mods/vi_radio.asi` beside ViceHook. Keep only one copy:
   the separate `vi_radio.dll` download is the identical binary under
   another filename, not a second plugin to install.
4. Keep your existing `vi_radio.toml`, normal game launcher and save/session
   protections. Do not run the old Python bridge.
5. Use native desktop Spotify and PipeWire's PulseAudio compatibility service,
   with `pactl` and `parec` installed (`pipewire-pulse` and `libpulse` on CachyOS).
   Load a song in Spotify, start the game normally and select Spotify.

For covers: `album_art = true`. For skipping: hold d-pad left and tap B/Circle
for next, X/Square for previous. Linux updates remain manual.

The ZIP contains the ASI, project license and Linux instructions. No matching
PDB symbols were retained for this tested build, so none are attached.

## Testing and known limitations

Player-confirmed on **CachyOS, Proton Experimental, LarpCity v1.3.1-linux,
ViceHook, GTA VI Xbox Series 1.0.2.1 and native Spotify**: audio, metadata,
icons/covers, menu pause, B/X controls, capture/radio-off/Alt+F4 without brief
desktop bursts. The packaged ASI is byte-for-byte the installed player-tested
build, SHA-256:

`dc9ddd7ae8edb1b833e1c581df8b8ce498b59ad7589eec37c9a75a7f9e1689ff`

**Known issue:** playback can take a little while to return after closing a
menu/map. Resume behavior is still being investigated.

The host regression suite passed 38 tests and the rewritten detector passed
six fixture tests. Mocks/fixtures do not establish behavior on other systems.
VODKA, Larp-More-Better, other distributions, Steam Deck and Flatpak Spotify
remain unverified. Static musl removes the helper's glibc dependency, not its
need for host audio utilities and desktop-session access.

Forced termination/audio-server failure may leave Spotify muted or routed
to the virtual output. With the game closed, pause Spotify and restore its
output/mute in the desktop mixer if needed. Long-session and failure-recovery
coverage remains limited.

Upstream's optional silent `continuous_playback`, playing handback for
`pause_on_start = false`, Windows local-file normalization and accessibility
artist enrichment are not implemented in the Linux controller.

The previous release remains available for rollback. Thanks to c4k3ss and
upstream contributors.
