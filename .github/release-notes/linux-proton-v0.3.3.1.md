# Spotify Radio — Linux/Proton v0.3.3.1

Updates this fork's Linux/Proton build to upstream **v0.3.3**. Replaces the
v0.3.2-based preview as the current download. Linux support remains experimental.

## Changes

- Upstream's independent station row, name and icon slot: no longer borrows
  another station's identity.
- Updated upstream song lookup, radio ownership tracking and audio processing.
- Linux station volume setting: `volume_db` (−20 to +10 dB).
- Preserves the embedded native MPRIS/PipeWire helper, automatic startup from
  the ASI, built-in RGBA icon and optional dynamic album covers.
- No Python wrapper or extra Spotify startup script. Windows auto-update
  remains disabled so it cannot overwrite this build.

**Not every upstream Windows feature is ported:** Linux continuous playback
and Windows playback hand-back behavior remain unported, as do Windows
local-file normalization and accessibility-based artist enrichment.

## Installation / update

1. Close the game and back up your current ASI.
2. Download `vi_radio.zip`, verify `SHA256SUMS.txt`, and extract its
   `vi_radio.asi` into `Larp/mods` beside ViceHook, replacing the previous ASI.
3. Keep `vi_radio.toml`, your normal launcher and its save/session protections.
   Only load one copy. Do not run the old Python bridge.
4. Keep PipeWire's PulseAudio compatibility service, `pactl` and `parec`
   installed (`pipewire-pulse` and `libpulse` on CachyOS).
5. Open native desktop Spotify, load a song, start the game normally and tune
   to Spotify. For covers, set `album_art = true` in `vi_radio.toml`.

`vi_radio.dll` is identical to the ASI under another filename; do not install
both. `vi_radio.pdb` contains optional debugging symbols.
Updates are manual. The older release remains available for rollback.

## Validation

The player confirmed this build working in-game on **CachyOS, LarpCity
v1.3.1-linux, ViceHook, Proton Experimental, GTA VI Xbox Series 1.0.2.1
and native Spotify**. Logs show the independent icon slot, song metadata,
cover textures and audio peaks. The packaged ASI is identical to the
installed/tested ASI (SHA-256
`898a64f97fd369769f0f9ff3859cf4d8a3637e5d0dd20adcfe66e1f39954dc63`).
Four native-helper tests pass; the ASI cross-build and default Windows
type-check also passed. This is not a native Windows game test.

Still unverified for this build: long sessions, save/world reloads, controller
skipping, world/apartment radios, volume calibration and failure recovery.
pengVin is not supported by this ASI; it uses a separate native `.so` mod ABI.
Other runners, Steam Deck and Flatpak Spotify are unverified.

The embedded helper is dynamically linked, built on CachyOS/glibc 2.44;
older distributions may need a source build. The desktop session bus,
PulseAudio socket and Wine Z: access to the Linux data directory are required.
Abrupt termination may require moving Spotify back to the speakers in the
desktop mixer.

Build and test report:
https://github.com/vantajem/GTA-VI-Spotify-Radio-Linux/blob/linux-proton-v0.3.2/docs/linux-proton-v0.3.3-rebase.md

Thanks to c4k3ss and upstream contributors for v0.3.3. This is the Linux fork's
package, not an upstream Windows release.
