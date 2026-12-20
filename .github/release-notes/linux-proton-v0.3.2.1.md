# Spotify Radio — Linux/Proton v0.3.2.1 (experimental)

First packaged Linux/Proton build of this fork, based on upstream **v0.3.2**.
This is not upstream v0.3.3 and does not include its release-candidate changes.
Rebasing will wait for the next upstream stable release.

## What's included

- Spotify audio through the game's car speakers using native MPRIS/PipeWire.
- A native Linux helper embedded in and started by the ASI: no Python wrapper,
  PyGObject, or separate Spotify launcher script.
- Live song title and artist metadata.
- The built-in Spotify icon decoded at build time, avoiding Proton's WinRT
  image decoder failure (`0x80040154`).
- Optional live album covers from Spotify MPRIS: `album_art = true`.
- Windows self-update disabled so it cannot overwrite this Linux build.

## Install / update

1. Close the game. Download `vi_radio.zip` and check `SHA256SUMS.txt`.
2. Extract `vi_radio.asi` into `Larp/mods` beside ViceHook, replacing the old
   copy. Load only one copy; the separately downloadable DLL is the same binary.
3. Keep your existing `vi_radio.toml`, normal game launcher, and save/session
   protections. Remove an old `vi_radio.py` wrapper if you still use one.
4. Install PipeWire's PulseAudio compatibility service, `pactl` and `parec`
   (`pipewire-pulse` and `libpulse` on CachyOS). Start native desktop Spotify,
   load a song, then start the game normally and select Spotify.
5. For covers, set `album_art = true` in `Larp/mods/vi_radio.toml`.

The helper needs access to the desktop session bus and PulseAudio socket, and
Wine's Z: drive must see the Linux data directory. No Spotify API key is needed.
See [Linux setup](https://github.com/vantajem/GTA-VI-Spotify-Radio-Linux/blob/linux-proton-v0.3.2/tools/linux/README.md).

## Tested and not tested

Audio and native-helper startup were confirmed in-game on **CachyOS,
LarpCity v1.3.1-linux, ViceHook, Proton Experimental, GTA VI Xbox Series
1.0.2.1 and native Spotify (spotify-launcher)**. The player also confirmed
album covers in-game; logs recorded the base icon installation and two
successive cover textures. The packaged ASI is byte-for-byte the tested ASI.
The helper's four unit tests pass. This does not establish long-session,
controller, save-reload or cross-distribution reliability.

The helper was built with **glibc 2.44**; older systems may need a source
build. Other runners, Steam Deck, Flatpak Spotify and controllers have not
been validated for this fork. Windows local-file normalization and Windows
accessibility artist enrichment are not ported. Artwork requires HTTPS
PNG/JPEG and may take a few seconds to appear.

If the game/helper is killed abruptly, Spotify's output may need to be moved
back to your speakers in the desktop mixer. Updates are manual.

Assets follow upstream's layout: ZIP (ASI only), ASI, identical DLL, optional
PDB symbols, and SHA-256 checksums. Upstream work and credits remain intact.
