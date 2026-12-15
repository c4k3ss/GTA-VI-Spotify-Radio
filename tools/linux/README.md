# Spotify Radio on Proton (experimental)

This branch is based on v0.3.2. It still builds a **Windows x64 DLL** for the
runner. The optional helper runs on the Linux host. The upstream Windows release
does not include this integration.

## Install

1. From `asi/`, using the project's Rust toolchain and the Windows MSVC SDK, run:

   ```sh
   cargo build --locked --release --target x86_64-pc-windows-msvc --features linux-proton
   ```

   Cross-compiling on Linux also requires an MSVC-compatible linker and the
   Windows SDK and CRT import libraries. The tested build used `lld-link` and
   `xwin` with `-C target-feature=+crt-static`.
2. With the game closed, copy `target/x86_64-pc-windows-msvc/release/vi_radio.dll`
   to `Larp/mods/vi_radio.asi` for LarpCity with ViceHook. Load only one copy.
   Set `auto_update = off` in `vi_radio.toml` beside it to prevent a Windows
   release replacing the custom build.
3. On the Linux host install Python 3 with PyGObject, PipeWire with its PulseAudio
   compatibility service, `pactl` and `parec`. On CachyOS these are provided by
   `python-gobject`, `pipewire-pulse` and `libpulse`. Start the native Spotify
   client and load a song. Run your **existing** game command through the helper:

   ```sh
   python3 /path/to/tools/linux/vi_radio.py /path/to/Larp/linux/run.sh /path/to/game.exe -- --console series-s
   ```

   The launcher must stay running for the game session and pass through
   `LARP_SPOTIFY_BRIDGE`. The default Wine Z: drive must see the temporary
   directory under `LARP_LINUX_DATA` (default `~/.local/share/larp`).
4. Select **Spotify** on the radio wheel. The helper pauses Spotify on initial
   connection if the station isn't selected, plays it when tuned in, and pauses
   it when tuned away after the station grace period.

## How it works

The helper talks to `org.mpris.MediaPlayer2.spotify` on the session bus.
It routes Spotify playback streams to a temporary virtual output and reads
the monitor at 48 kHz, stereo, signed 16-bit PCM. The private `audio` file
contains a little-endian u32 block counter and 32 circular slots of 960 frames
each. The host writes a slot before publishing the incremented counter.
The ASI converts the samples to floats for the existing game mixer and beat
tracker. The helper restores the previous output on normal shutdown.

Check `vi_radio.log` for `Linux MPRIS`, `PipeWire: ready` and a nonzero `peak`.
If routing fails, the helper tries to return the stream to the desktop.
If the launcher is killed abruptly, use the desktop mixer to move Spotify
back to your speakers. The helper needs no Spotify API key.

In-car audio was confirmed on CachyOS with LarpCity v1.3.1-linux, ViceHook,
Proton Experimental and Spotify via spotify-launcher. Album art, Windows local
file normalization and Windows accessibility lookups aren't ported.
Other runners, controllers, Flatpak clients and Steam Deck are unverified.
