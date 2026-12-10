<h1 align="center">
  <br>
  <a href="https://github.com/c4k3ss/GTA-VI-Spotify-Radio"><img src="https://raw.githubusercontent.com/c4k3ss/GTA-VI-Spotify-Radio/main/logo.png" alt="GTA VI Spotify Radio" width="200"></a>
  <br>
  GTA VI Spotify Radio
  <br>
</h1>

<h4 align="center">Your Spotify as a real station on GTA VI's radio wheel, played through the game's own audio</h4>

<p align="center">
  <a href="#features">Features</a> •
  <a href="#requirements">Requirements</a> •
  <a href="#install">Install</a> •
  <a href="#what-it-touches">What It Touches</a> •
  <a href="#how-it-works">How It Works</a> •
  <a href="#building-from-source">Building From Source</a> •
  <a href="#license">License</a>
</p>

## Features

* **A station on the wheel** - "Spotify", with its own icon, next to the game's stations
* **Through the game's audio** - Spotify plays from the car's speakers like any station, with the game's radio volume
  and the car's sound
* **As loud as the game's stations** - the game sets every song to its own loudness target; your music is matched to
  it, whatever song the game would have played underneath
* **Follows the radio** - tune to it and Spotify plays, tune away or switch the radio off and it pauses
* **Song and artists on the wheel** - the title and every artist of what's playing, live
* **Dances to the beat** - your character's in-car dance follows the real tempo of the song
* **One DLL** - no script hook, menu or launcher needed; larp loads it from its `mods` folder
* **Updates itself** - new releases download in the background and load at the next game start (from v0.2.0 on)

## Requirements

* GTA VI, the Xbox Series build **1.0.2.1**, running on PC under **[larp](https://github.com/larpcity/larp)** v1.0.6 or
  newer (tested with v1.3.0). On any other game build the DLL logs it and changes nothing. larp forks that keep
  `larp.exe` and the `mods` folder should work too, untested.
* The **Spotify desktop app** (Free or Premium), not the web player
* **Windows 11**. Windows 10 is untested: capturing one app's audio needs a recent Windows.

## Install

1. Download `vi_radio.zip` from [Releases](../../releases) and check its SHA-256 against `SHA256SUMS.txt`.
2. Close the game.
3. Copy `vi_radio.dll` and `icon_rgba.bin` into larp's `mods` folder: `Larp\mods\`, next to `Larp\bin\` (make it if it
   isn't there).
4. Start the game, get in a car, open the radio wheel and pick **Spotify**. Spotify can be opened before or after.

Keep Spotify's **Normalize volume** on (Settings > Playback, level *Normal*): songs then come out as loud as the
game's. Local files and normalization off play louder.

**Skipping songs:** skip or go back in Spotify or with your keyboard's media keys (Next / Previous Track); the wheel
follows. There are no in-game buttons on purpose: the d-pad is the turn signals and the phone.

**Your own icon:** any square picture works. With Python and Pillow:
`python tools/make_icon.py picture.png icon_rgba.bin`, then replace the file in `mods`.

**Updates:** about a minute into each game, it checks this repository's latest release. A newer `vi_radio.dll` is
downloaded, checked against the size and SHA-256 GitHub reports for it, and put in place for the next game start; the
previous one stays as `vi_radio.dll.old` until the new one has run a minute. If a new version doesn't get going (it
rejects your game build, or a few starts go by without it running a minute), the previous one comes back by itself
and that version is skipped. To turn updates off, put `auto_update = false` in
a `vi_radio.toml` file in `mods`. Your own `icon_rgba.bin` is never replaced.

**Uninstall:** delete `vi_radio.dll` and `icon_rgba.bin` from `mods` (and the `vi_radio*` files it wrote there).

## What It Touches

* **The running game's memory**, while it runs: a copy of a station for the wheel, its name and icon, the song text,
  the dance, and the audio of that one station. No game file is changed, and nothing is left behind when the game
  closes.
* **Spotify's volume in the Windows volume mixer**: while the station plays, Spotify's own output is turned down to
  -80 dB, so you only hear it through the game, and it is put back when you tune away or close the game. The old
  volume is kept in `vi_radio_spotify_volume.txt` until then, so after a crash the next start puts it back (or raise
  Spotify in the volume mixer yourself).
* **Spotify's playback**: it plays and pauses Spotify through Windows' media controls (the ones your keyboard's media
  keys use), and reads the song from them and the artists from Spotify's window (UI Automation, read-only). No
  Spotify account or keys.
* **Spotify's mute**: muting Spotify in the volume mixer would silence it in the game too, so it is unmuted while the
  station plays and muted again afterwards.
* **The internet, for updates only**: once per game start it asks GitHub's API for this repository's latest release
  and, if there is a newer one, downloads its `vi_radio.dll` from GitHub. Nothing else is fetched, and nothing is sent but a plain
  HTTPS request (user agent `vi_radio/<version>`). Turned off with `auto_update = false` in `vi_radio.toml`.
* **Files next to the DLL**: `vi_radio.log` (what it did; look here if something is off), `vi_radio_state.json`,
  `vi_radio_spotify_volume.txt`; after an update `vi_radio.dll.old` and `vi_radio_update.txt` for a while.

## How It Works

* **The station** is a copy of one of the game's stations, made at start-up and added to the wheel with its own name
  and icon.
* **The audio:** the game still streams one of its own songs for the copy (the "carrier"). The DLL hooks the game's
  wave player, and each mixer tick (256 samples) it overwrites the carrier's freshly decoded audio with Spotify's,
  captured from the Spotify process. Everything after that is the game's own mixing: car, distance, volume, effects.
* **The loudness:** every song the game plays has a headroom value in its audio header, and the game plays it at
  minus that headroom (its songs are mastered so that this lands on -14 LUFS). The carrier's headroom would apply to
  your music too, so the DLL raises each block by it. Spotify normalizes to -14 LUFS as well, so they match.
* **Song text:** the wheel's title and artist text lookups for this station are answered with the current song.
* **The dance:** the dance reads a beat clock from the station's stream; the DLL gives it one, timed from the tempo it
  measures in Spotify's audio.

Code comments mention research scripts (`tools/*.py` other than `make_icon.py`) and dev notes that are not part of
this repository; every address they refer to is in the source.

## Building From Source

Needs Rust (stable, MSVC toolchain).

```
cd asi
cargo build --release
```

The DLL is `asi/target/release/vi_radio.dll`. `--features dev` adds research exports (memory dumps, text logs,
watchpoints, a mixer recorder) for poking at the game; the normal build leaves them out.

## Credits

* **[VI-Patch](https://github.com/ZiZc3/VI-Patch)** (PS5): the custom radio's wave player method, found again on the
  Xbox build
* **[larp](https://github.com/larpcity/larp)**: runs the game on PC and loads the `mods` folder

## License

[MIT](LICENSE). Not affiliated with Rockstar Games, Take-Two Interactive or Spotify. Contains no game files or game
code.
