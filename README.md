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
  <a href="#screenshots">Screenshots</a> •
  <a href="#requirements">Requirements</a> •
  <a href="#install">Install</a> •
  <a href="#other-music-apps">Other Music Apps</a> •
  <a href="#tested-layers">Tested Layers</a> •
  <a href="#what-it-touches">What It Touches</a> •
  <a href="#how-it-works">How It Works</a> •
  <a href="#building-from-source">Building From Source</a> •
  <a href="#license">License</a>
</p>

## Features

* **A station on the wheel** - "Spotify", with its own icon, next to the game's stations
* **Other music apps** - Deezer, Spotifast, Apple Music and YouTube Music (through Pear Desktop) too, and Spotify's web
  player or YouTube Music in Chrome, Edge or Firefox (from v0.4.0): the station takes the app's (or site's) name and
  logo, and follows the app you played last
* **Through the game's audio** - Spotify plays from the car's speakers like any station, with the game's radio volume
  and the car's sound
* **As loud as the game's stations** - the game sets every song to its own loudness target; your music is matched to
  it, whatever song the game would have played underneath
* **Local files too** - Spotify plays local files without its loudness normalization (often several dB louder); each
  file is measured beforehand and turned down to the same level
* **Follows the radio** - tune to it (in a car, on headphones, or on a radio like the one in your apartment) and
  Spotify plays, tune away or switch the radio off and it pauses (or, with `continuous_playback = true`, plays on unheard, like a live station)
* **Song and artists on the wheel** - the title and artists of what's playing, live (every artist on Spotify)
* **Album cover (optional)** - the station's icon on the wheel can show the cover of the song that's playing
* **Dances to the beat** - your character's in-car dance follows the real tempo of the song
* **One file** - `vi_radio.asi`, loaded from your runtime's `mods` folder or through an .asi loader
* **Updates itself** - new releases download in the background and load at the next game start (from v0.2.0 on)

## Screenshots

The station on the radio wheel with the song playing, with the Spotify icon:

<p align="center">
  <img src="docs/images/screenshot-1.png" alt="The Spotify station on the radio wheel: No Pole by Don Toliver" width="49%">
  <img src="docs/images/screenshot-2.png" alt="The Spotify station on the radio wheel: Light It Up by Young Thug" width="49%">
</p>

And with `album_art = true`, showing the cover of the song:

<p align="center">
  <img src="docs/images/screenshot-3.png" alt="The station's icon showing the album cover: TMSU by rexv2" width="49%">
  <img src="docs/images/screenshot-4.png" alt="The station's icon showing the album cover: Turbo by Glokk40Spaz" width="49%">
</p>

## Requirements

* GTA VI, the Xbox Series build **1.0.2.1**, running on PC under a runtime that loads .asi files, from its own `mods`
  folder or through an .asi loader (see Install). [Tested Layers](#tested-layers) lists the ones tried so far.
  The DLL finds the game by its code; on any other game build it logs it and changes nothing.
* The **Spotify desktop app** (Free or Premium), with Settings > Display > "Show desktop overlay when using media
  keys" on: the mod finds and controls Spotify through Windows' media controls, which that setting turns off. Or
  **Deezer**, **Spotifast**, **Apple Music**, **YouTube Music** (Pear Desktop), or **Spotify's web player** or
  **YouTube Music** in Chrome, Edge or Firefox: see [Other Music Apps](#other-music-apps).
* **Windows 11**. Windows 10 is untested: capturing one app's audio needs a recent Windows.

## Install

1. Download `vi_radio.zip` from [Releases](../../releases) and check its SHA-256 against `SHA256SUMS.txt`.
2. Close the game.
3. Copy `vi_radio.asi` into the folder your runtime loads .asi files from:
   * **A runtime with its own `mods` folder**: that folder (make it if it isn't there).
     With America's Launcher, VODKA's is `<game folder>\Runners\sources\vodka\target\release\mods`, not
     `%LOCALAPPDATA%\larp\mods` (its **System > Logs** shows the folder in the "mod loaded" lines).
   * **Other runtimes** (see [Tested Layers](#tested-layers)): an .asi loader such as [VISE](https://github.com/letilav0/VISE) (its `plugins\`
     folder) or [ViceASI](https://github.com/PEVsufferer/ViceASI) (its own folder, `plugins\` or `scripts\`).
   An older install as `vi_radio.dll` keeps working and updating; delete it if you switch to the .asi.
4. Start the game, get in a car, open the radio wheel and pick **Spotify** (named after your app if you use another
   one, see [Other Music Apps](#other-music-apps)). Spotify can be opened before or after.

Close the game window (its X or Alt+F4): Spotify then gets its volume back at once. After a crash, a forced end of the
process, or the game ending or restarting itself from its own menu, Spotify stays turned down until the next game
start; raise it in Windows' volume mixer meanwhile.

Settings go in a `vi_radio.toml` text file next to `vi_radio.asi`, one per line, e.g. `album_art = true`. All are
optional; the ones below are explained where they matter. If there's no such file, the mod makes one at the first
start that lists every setting with a `#` in front (a line starting with `#` does nothing): remove the `#` to use one.
Edit it in Notepad, for example (UTF-8 and UTF-16 both work); if it can't be read, `vi_radio.log` says so, the defaults
are used and nothing updates. VISE can move `vi_radio.asi` from `mods` to its
`plugins` folder; move `vi_radio.toml` there with it.

Keep Spotify's **Normalize volume** on (Settings > Playback, level *Normal*): songs then come out as loud as the
game's. With normalization off everything plays louder.

Keep Spotify's own **volume slider** (bottom right in the app) at 100%: the station plays what Spotify puts out, and
the slider is steep (at 70% Spotify is already about 13 dB quieter). Windows' volume and the game's entry in the volume
mixer turn the game and the station down together, and the mod handles Spotify's own entry in the mixer itself.

**Station volume:** the station plays as loud as the game's own stations (-14 LUFS). To change that for the Spotify
station alone, put `volume_db = 4` in `vi_radio.toml` for 4 dB louder (about -10 LUFS), or a negative number for
quieter. It goes from -20 to +10; much louder than that, the loudest songs would clip.

**Local files:** Spotify doesn't normalize them, so the DLL does. Soon after the game starts it reads Spotify's list of
your local files and measures each file's loudness the way Spotify measures streamed songs (ITU-R BS.1770), in the
background and once per file (about a quarter of a second each). A louder one is turned down to -14 LUFS while it
plays; a quieter one is left as it is. The results are kept in `vi_radio_loudness.txt`. A file it can't read is
measured while it plays instead: then it settles within a few seconds the first time, and starts right after that.
Streamed songs are never changed. In `vi_radio.toml`: `normalize_local_files = false` turns this off, and
`local_files_lufs = -11` (Spotify's *Loud*) or `-19` (*Quiet*) matches another Spotify volume level.

**Skipping songs:** on a controller, hold d-pad left (the radio wheel) and press **B** for the next song or **X** to
go back, while the radio plays the Spotify station (**Circle** and **Square** on a DualSense or DualShock 4). Or skip in Spotify or
with your keyboard's media keys (Next / Previous Track). The wheel follows. `controller_skip = false` in
`vi_radio.toml` turns the controller buttons off.

**Spotify already playing when the game starts:** it is paused once the game world has loaded, so your music only
plays through the station. To keep it playing on your PC instead, put `pause_on_start = false` in `vi_radio.toml`;
the station then takes it over while you listen and gives it back playing when you tune away.

**Radios in the world:** only your own radio plays Spotify: the car you're in, headphones, or a radio you tune to the
station yourself with its wheel (the one in your apartment, say). It keeps playing when you get out of the car, walk
away from that radio or a cutscene starts, for as long as the game keeps that radio playing; when you tune it to
another station, or the game stops playing it (you're far enough away), Spotify pauses. With `world_radios = true` in
`vi_radio.toml`, a radio elsewhere that the game tunes to the station (a shop's, another car's) plays it too; Spotify then also runs while such a radio plays out of earshot, so
songs can move on unheard.

**Continuous playback:** with `continuous_playback = true` in `vi_radio.toml`, the station behaves like the game's
own: once you have tuned to it, Spotify never pauses for you leaving it. It plays on unheard while you're on another
station or out of the car, and coming back you hear whatever is playing now. When the game window is closed, Spotify is
paused (unless it was already playing before the station took it and `pause_on_start = false`). While the game runs,
Spotify then plays only through the station.

**Pause in menus:** with `pause_in_menus = true` in `vi_radio.toml`, Spotify pauses while the game's pause menu or map
is open, and plays on where it was when you're back in the game. The radio and weapon wheels and the phone don't pause
it. Without it (the default), Spotify keeps playing unheard while the game is paused.

**Album cover:** `album_art = true` in `vi_radio.toml` shows the cover of the song that's playing as the station's icon
(the one Spotify gives Windows for its media controls, cropped square). A song without a cover shows the app's logo.

**Your own icon:** the Spotify icon is built into `vi_radio.asi`; no separate icon file is needed. An optional
`icon_rgba.bin` next to it overrides the built-in icon, so existing icons keep working; it then stays the same
whichever app the station plays. Any square picture works:
with Python and Pillow, run `python tools/make_icon.py picture.png icon_rgba.bin`, then put the file next to
`vi_radio.asi`. A missing, unreadable or incorrectly sized override falls back to the built-in icon.

**Updates:** when the game starts, it checks this repository's latest release. A newer `vi_radio.asi` (or
`vi_radio.dll`, for a copy installed under that name) is downloaded, checked against the size and SHA-256 GitHub
reports for it, and put in place for the next game start; the previous one stays as `vi_radio.asi.old` until the new
one has run a minute. If a new version doesn't get going (it rejects your game build, or a few starts go by without it
running a minute), the previous one comes back by itself and that version is skipped. Your own `icon_rgba.bin` is
never replaced. Two settings in `vi_radio.toml` choose what happens:

* `auto_update = on` (the default) updates by itself, `ask` asks you first in a Yes / No box when the game starts,
  and `off` never checks (`true` / `false` work too).
* `auto_update_rc = off` (the default) leaves release candidates (test versions before a release) alone; `on` or
  `ask` takes them as well. It is never freer than `auto_update`: with `auto_update = off` nothing updates.

A version that was only just installed checks for updates once it has run a minute instead; then `ask` waits for the
next game start, so no box comes up while you play.

**Uninstall:** delete `vi_radio.asi`, any optional `icon_rgba.bin`, and the `vi_radio*` files it wrote next to them.

**Something wrong?** [Open a bug report](../../issues/new?template=bug_report.yml) and attach `vi_radio.log` (next to
`vi_radio.asi`); it says what the mod did.

## Other Music Apps

From v0.4.0 the station also plays **Deezer** (its desktop app), **Spotifast** (an open-source Spotify client, Premium
only), **Apple Music** (its Windows app from the Microsoft Store) and **YouTube Music** through
[Pear Desktop](https://github.com/pear-devs/pear-desktop) (an open-source desktop app for YouTube Music), with that
app's name and logo on the wheel (YouTube Music's for Pear Desktop).
Everything above works the same way for them unless it says Spotify only: the music through the game, the song and
artist on the wheel, the album cover, skipping, following the radio, `continuous_playback`, `pause_in_menus`, `pause_on_start`,
`volume_db`, the dancing, and the volume put back when you close the game.

**Which app it plays:** by default (`player = auto`) the station follows the app you played last. Start a song in
another app and about a second later the station moves to it: the app you left is paused and gets its volume back. An
app only takes over once it plays and is heard on your PC, so a paused app, or one that only shows what plays on
another device, never takes the station. If the app the station follows is closed, the station moves to the one
playing, or else to the first one open (Spotify, Spotifast, Apple Music, Pear Desktop, Deezer, in that order; a browser
only once it plays music), and starts it when you tune in. To keep the station on one app whatever else plays, put
`player = spotify`, `deezer`, `spotifast`, `applemusic`, `pear`, `chrome`, `edge` or `firefox` in `vi_radio.toml`.

**Spotify only:** every artist of a song, in the Spotify app and in Spotify's web player (the other apps show the
artist they give Windows' media controls), and the loudness matching of local files, in the Spotify app. For now the
other apps play songs as they send them; in our tests they came out within about 2 dB of the game's own stations
(Apple Music a little quieter). If one has a setting that evens out song loudness, turn it on.

**In a browser:** Spotify's web player (open.spotify.com) and YouTube Music (music.youtube.com) in **Chrome**, **Edge**
or **Firefox** play on the station too, with Spotify's or YouTube Music's name and logo on the wheel. Only those two
sites count: a video or any other tab never takes the station. The mod tells which tab plays the music from the names
in the browser's tab bar (it never reads a page).

* **The station plays the whole browser.** A browser sends every tab's sound out as one, so a video playing in another
  tab of the same browser is heard on the station too, and is turned down on your PC while the station plays. If you
  also watch videos, play the music in a different browser or app (the Spotify app, Pear Desktop): a second window of
  the same browser doesn't keep the sound apart.
* **A video started after the music** can take over the browser's media controls (Chrome and Edge give them to the tab
  that started playing last). Then the station shows the song from the music tab's name, with the logo instead of the
  cover, and doesn't play, pause or skip (that would act on the video) until the media controls show the music again.
  YouTube Music's tab names only the song, so the artist is missing then; Spotify's names every artist.
* **A cover that doesn't load:** a browser can keep the picture of what played before (Firefox kept a YouTube video's
  for Spotify's web player on one PC). The station shows the logo instead when the picture can't be the song's: a
  Spotify picture that isn't square (its covers all are), or the other site's picture still there after a switch
  between YouTube Music and Spotify.
* Other browsers (Brave, Opera GX, Vivaldi) and YouTube Music installed as an app from Chrome or Edge aren't supported
  yet: use it in a tab of one of the three.

**Good to know:**

* **Spotify and Spotifast together** share playback (Spotify Connect): one of them plays the music and the other only
  shows it. The station follows the one that plays. With `player = spotify` or `player = spotifast`, the music has to
  play in that app (pick it in the other one's device list).
* **The station's name** on the radio wheel changes the next time you open the wheel; the logo, the cover and the song
  change at once.
* Tested with Deezer's desktop app, Spotifast 0.19, Apple Music 1.1795, Pear Desktop 3.12.1, Chrome 159, Edge 159 and
  Firefox Developer Edition 163. If another version doesn't work,
  [open a bug report](../../issues/new?template=bug_report.yml) with your `vi_radio.log`.

## Tested Layers

The runtimes (the compatibility layers that run the Xbox game on PC) all run the same game build, and the mod finds the
game by its code, so it should work on any of them. Only a real run shows it does, and so far only Coroq, Darner, larp,
Larp-More-Better, Tequila, VODKA, VODKA continued and YOTIKZ have been tried.

| Runtime | Runtime version | Mod version | Result | Report |
| --- | --- | --- | --- | --- |
| Coroq | not given | v0.3.5-rc.1 | Works; v0.3.4 had no song text, station name or icon there, since Coroq loads the game at the top of memory (fixed in v0.3.5-rc.1) | [victorsousazor91-svg](../../issues/47) |
| Darner | 2026.12.24.02 Native | v0.3.4 | Works; controller skips tested with a DualShock 4 over Bluetooth | [A6uh](../../issues/46) |
| larp | 1.3.0 | v0.3.2 | Works (short session) | c4k3ss (maintainer) |
| larp | 1.3.0 | v0.3.1 | Works; can crash the game after a long session (fixed in v0.3.2-rc.1) | c4k3ss (maintainer) |
| Larp-More-Better | 0.8.1 | v0.3.3 | Works | [hoeangg](../../issues/41) |
| Larp-More-Better | 0.6.2 | v0.3.3-rc.2 | Works; boomboxes and portable radios showed the wrong song name (should be fixed in v0.3.3-rc.3) | [A6uh](../../issues/26) |
| Tequila | 1.0.0 | v0.4.0-rc.2 | Works (loaded by VISE, from its `plugins` folder) | [RBSyukri](../../issues/60) |
| Tequila | 0.7.2 | v0.3.5 | Works (loaded by ViceASI, with BetterSettings) | [RBSyukri](../../issues/51) |
| VODKA | 0.9.1 | v0.4.0-rc.1 | Works with Spotify, Deezer, Spotifast and Apple Music; switching between Spotify, Apple Music and Deezer | c4k3ss (maintainer) |
| VODKA continued | 1.1.4 | v0.4.0-rc.3 | Works on the Native renderer (from the `mods` folder); before rc.3, covers past the 32nd in a session could show an older one first | c4k3ss (maintainer) |
| VODKA continued | 1.1.3 | v0.4.0-rc.1 | Works with Spotify (loaded by VISE, and from the `mods` folder); Apple Music wasn't found where Windows lists it as AppleMusic.exe (to be fixed in rc.2) | [brandymarx21](../../issues/55) |
| VODKA | 0.9.1 | v0.3.4-rc.2 | Works | c4k3ss (maintainer) |
| VODKA | 0.9.0 | v0.3.4-rc.2 | Works | c4k3ss (maintainer) |
| VODKA | 0.8.1 | v0.3.4-rc.1 | Works | c4k3ss (maintainer) |
| VODKA | 0.8.1 | v0.3.3-rc.3 | Works; Windows Defender flagged the exit guard on Windows 10 (#30, fixed in v0.3.4-rc.1) | [Robberyguy2000](../../issues/30) |
| VODKA | 0.7.6 | v0.3.3-rc.3 | Works | c4k3ss (maintainer) |
| VODKA | 0.7.0 | v0.3.2 | Works; no song names and a slow first start (fixed in v0.3.3-rc.1), the apartment radio silent (fixed in v0.3.3-rc.3) | [killimren](../../issues/18) |
| VODKA + VISE | 0.7.0 + VISE 0.5.0 | v0.3.2-rc.4 | Works | c4k3ss (maintainer) |
| VODKA | 0.6.3 | v0.3.2-rc.2 | Works | c4k3ss (maintainer) |
| YOTIKZ | 3.1 | v0.3.3 | Works | [yp6brb42vn-web](../../issues/35) |

**Tried it on another runtime, or a newer version of one?** [Send a test report](../../issues/new?template=layer_report.yml)
with your `vi_radio.log`. A working run helps as much as a broken one. The first report for each runtime or runtime
version gets a row here, with your GitHub name and a link to your report.

**Linux** (through Proton): this build doesn't work there, since it finds Spotify through Windows' own media controls
and the Windows Spotify app. A Linux/Proton version lives on the [`linux`](../../tree/linux) branch, made, maintained
and tested by [vantajem](../../issues/21). We can't test it ourselves.

## What It Touches

* **The running game's memory**, while it runs: a copy of a station for the wheel, its name and icon, the song text,
  the dance, and the audio of that one station. No game file is changed, and nothing is left behind when the game
  closes.
* **Spotify's volume in the Windows volume mixer**: while the station plays, Spotify's own output is turned down to
  -80 dB, so you only hear it through the game, and it is put back when you tune away or close the game window. The old
  volume is kept in `vi_radio_spotify_volume.txt` until then. Windows keeps that volume per sound device, so only the
  device Spotify plays on is turned down, and `vi_radio_spotify_devices.txt` lists it until its volume is back. That
  works for a headset that was switched off meanwhile too: it has its old volume when it is back. If the game ends any
  other way (a crash, a forced end of the process, the game ending or restarting itself), or Spotify has no
  sound output at that moment, the next game start puts it back (or raise Spotify in the volume mixer yourself). With
  another music app it is that app's volume, kept in its own `vi_radio_<app>_volume.txt` and
  `vi_radio_<app>_devices.txt` (`deezer`, `spotifast`, `applemusic`, `pear`, `chrome`, `edge`, `firefox`); a
  browser's is the whole browser's.
* **The game window's messages**: it watches the thread that owns the game window for the window being closed
  (two Windows message hooks on that one thread; nothing in other programs). While Spotify is turned down, the close
  waits about half a second, so Spotify can be paused and get its volume back first. A console handler does the same
  when the console the game was started from is closed or gets Ctrl+C.
* **Spotify's sound**: it records what Spotify plays, using Windows' per-app audio capture (Spotify's own process only,
  never your microphone or any other app), to play it through the station and to follow its beat for the dancing. Some
  antivirus programs, Kaspersky for one, count any audio recording as microphone access, so they may ask whether the
  game's runtime may use the microphone. That's this capture: allow it, or the station can't play
  Spotify. Another music app's sound is recorded the same way: Deezer's processes, Spotifast's player processes
  (`soloist.exe`), Apple Music's audio helper (`AMPLibraryAgent.exe`) or Pear Desktop's processes (`YouTube Music.exe`).
  A browser's is all of its sound (Chrome's and Edge's audio process, Firefox's main process), every tab's.
* **Which music app you're playing** (`player = auto`): it reads each supported app's play state from Windows' media
  controls, and how loud each one is through Windows' audio meters (read-only), to see which one you play.
* **A browser's tab bar**, read-only, while that browser plays: the tabs' names and which tab plays sound (UI
  Automation, the browser's own tab bar only, never a page), to find Spotify's web player or YouTube Music. Firefox
  turns on its accessibility support when a program reads it this way. For Firefox it also reads Firefox's install
  list in the registry (`Software\Mozilla\Firefox\TaskBarIDs`), which names Firefox in Windows' media controls.
* **Spotify's playback**: it plays and pauses Spotify through Windows' media controls (the ones your keyboard's media
  keys use), pauses a Spotify that was already playing when the game world loads (unless `pause_on_start = false`), and
  reads the song from them and the artists (and whether it is a local file) from Spotify's window (UI Automation,
  read-only). With `album_art = true` it also reads the song's cover from those media controls. It reads Spotify's
  settings file to see whether its loudness normalization is on. No Spotify account or keys.
* **Your local files**, read-only: it reads Spotify's list of them (`local-files.bnk` in Spotify's folder) and decodes
  each file once, with Windows' own decoders at background priority, to measure its loudness. Nothing is written to
  them.
* **Your controller**, read-only: while the game window is in front it reads the buttons through XInput (Windows'
  controller API) to see d-pad left + X / B. A DualSense or DualShock 4 is not an XInput device, so when no
  XInput controller is connected it opens that pad's HID device (shared, read-only, USB or Bluetooth) and reads
  its input reports for d-pad left + Circle / Square. Nothing is sent to the controller.
* **Spotify's mute**: muting Spotify in the volume mixer would silence it in the game too, so it is unmuted while the
  station plays and muted again afterwards.
* **The internet, for updates only**: once per game start it asks GitHub's API for this repository's latest release
  (and, with `auto_update_rc` on, its list of recent releases) and, if there is a newer one, downloads its
  `vi_radio.asi` (or `vi_radio.dll`) from GitHub. Nothing else is fetched, and nothing is sent but a plain HTTPS
  request (user agent `vi_radio/<version>`). Turned off with `auto_update = off` in `vi_radio.toml`.
* **A message box**, only with `auto_update = ask` (or `auto_update_rc = ask`) and only when an update is out: it
  asks at game start whether to update, and says when the update is in place.
* **Files next to the DLL**: `vi_radio.log` (what it did; look here if something is off), `vi_radio_state.json`,
  `vi_radio_spotify_volume.txt`, `vi_radio_spotify_devices.txt`, `vi_radio_loudness.txt` (local files measured), the
  same two volume files for another music app you use; after an update `vi_radio.asi.old` and `vi_radio_update.txt` for a while.

## How It Works

* **The station** is a copy of one of the game's stations, made at start-up and added to the wheel with its own name
  and icon.
* **The audio:** the game still streams one of its own songs for the copy (the "carrier"). The DLL hooks the game's
  wave player, and each mixer tick (256 samples) it overwrites the carrier's freshly decoded audio with Spotify's,
  captured from the Spotify process. Everything after that is the game's own mixing: car, distance, volume, effects.
* **The loudness:** every song the game plays has a headroom value in its audio header, and the game plays it at
  minus that headroom (its songs are mastered so that this lands on -14 LUFS). The carrier's headroom would apply to
  your music too, so the DLL raises each block by it. Spotify normalizes to -14 LUFS as well, so they match. Local
  files, which Spotify doesn't normalize, are measured from the files themselves (or from the captured audio, if a
  file can't be read) and turned down to -14 LUFS by the DLL.
* **Song text:** the wheel's title and artist text lookups for this station, on any radio tuned to it, are answered
  with the current song.
* **The icon:** a texture the DLL makes with the game's own texture function, put in place of an off-wheel station's
  icon; a cover is a new texture over a second picture buffer.
* **The dance:** the dance reads a beat clock from the station's stream; the DLL gives it one, timed from the tempo it
  measures in Spotify's audio.

Code comments mention research scripts (`tools/*.py` other than `make_icon.py`) and dev notes that are not part of
this repository; every address they refer to is in the source.

Also by me: [GTA VI RPC](https://github.com/c4k3ss/GTA-VI-RPC), a Discord presence that shows where you are in the
game.

## Building From Source

Needs Rust (MSVC toolchain) installed through rustup. `asi/rust-toolchain.toml` pins the compiler the releases are
built and tested with (rustc 1.100.1), and rustup uses it in `asi/`. A standalone Rust install ignores that file and
builds with whatever version it is.

```
cd asi
cargo build --release
```

The DLL is `asi/target/release/vi_radio.dll`; rename it to `vi_radio.asi` for an .asi loader. `--features dev` adds
research exports (memory dumps, text logs, watchpoints, a mixer recorder) for poking at the game; the normal build leaves
them out.

## Credits

* **[VI-Patch](https://github.com/ZiZc3/VI-Patch)** (PS5): the custom radio's wave player method, found again on the
  Xbox build
* **[SrCapuchino](https://github.com/SrCapuchino)** ([#16](../../pull/16)): Deezer
* **[iamRJANO](https://github.com/iamRJANO)** ([#17](../../pull/17)): Spotifast, and following the app that plays
* **[sebastianv66](https://github.com/sebastianv66)** ([#15](../../pull/15)): Apple Music
* **[vantajem](https://github.com/vantajem)**: the Linux/Proton version on the [`linux`](../../tree/linux) branch

## License

From v0.4.0-rc.1 on, the [Wavestar Noncommercial License 1.0](LICENSE). In short (the license text is what counts):

- **Free for noncommercial use:** use the mod, change it, and share it, changed or not.
- **Nobody may sell it or charge for it**, changed or not: no paid downloads, no paid memberships or packs that
  include it, no links that pay per download, and no ad walls in front of the download.
- **Videos and streams are fine, monetized ones too** (ads, sponsorships, affiliate links, memberships), as long as
  the mod itself isn't sold or put behind a paid tier.
- **Sharing it for free is fine even if you earn money elsewhere** (a monetized channel, tips, donations), as long
  as everyone gets it the same way, getting it never needs a payment, a tip, or a follow or subscription, and you
  aren't sharing it to advertise or sell another product or service. Promoting your own videos, streams and similar
  content is fine.
- **Whoever shares it** includes the license (or its link) and its `Required Notice` line.
- **A changed version needs its own name**, and its own logo if it has one, and must not pose as the original. It
  may say it's based on, or works with, this mod ([BRANDING.md](BRANDING.md)).

Releases up to v0.3.5 stay under the [MIT License](LICENSE-MIT), and so does code contributed under it
([NOTICE.md](NOTICE.md)). How contributions are licensed: [CONTRIBUTING.md](CONTRIBUTING.md). [NOTICE.md](NOTICE.md)
also lists the logos and images the license doesn't cover.

Not affiliated with Rockstar Games, Take-Two Interactive, Spotify, Deezer or Apple. Contains no game files or game
code.
