# Local Linux/Proton v0.3.3 rebase

Date: 2026-12-19. Initial source/build report, followed by a player-confirmed
game test below. No new binary release.

## Branches and replay

Repository: `/home/vanta/Projects/GTA-VI-Spotify-Radio-linux-proton-v0.3.2`.
The original `linux-proton-v0.3.2` branch remains at
`048b81d26609996670b460275d27a9c0536bf10f`.

Commands from the repository root:

```sh
git switch -c linux-proton-v0.3.3
git rebase --onto v0.3.3 59c79203791330a388bffd995239c33d7457f0af
```

All four Linux commits were replayed onto upstream v0.3.3 (`aeba247`):

| Original | Replayed | Change |
| --- | --- | --- |
| `96c1986` | `611a2d0` | Optional MPRIS/PipeWire integration |
| `b53ab3a` | `87634bb` | Embedded native helper/ASI bootstrap |
| `c9dee64` | `46c8b22` | Build-time icon and asynchronous covers |
| `048b81d` | `853e71c` | Historical preview release documentation |

The only textual conflict was `asi/src/link.rs` in the first replay.
Resolution retained upstream's wheel-based own-radio credit, including
`WHEEL_AWAY` and `OWN_BY_WHEEL`, with a committing tick for the Linux controller.
The follow-up uses one `WHEEL` snapshot for both evaluation and commit, avoiding
consumption of a newer event that has not been evaluated.

## Integration review

- Upstream `setup.rs`, `songs.rs`, `hook.rs` and `art.rs` are unchanged. The
  independent station row, name lookup and owned icon-slot architecture remain.
  `icon.rs` adds only the feature-gated build-time RGBA fallback; the old donor
  station row and Vault icon-slot manipulation were not brought back.
- Upstream Windows capture layout, capture-session volume compensation,
  discontinuity-aware DSP, and link/hand-back/continuous-playback behavior remain.
  The Linux path retains 48 kHz stereo PCM from its shared ring and feeds the
  updated upstream DSP/mixer rather than Windows loopback capture.
- Linux now applies upstream's `volume_db` output setting and song diagnostics.
  The native controller's historical pause-on-connect/tune-away behavior remains;
  Windows continuous playback and playing hand-back were not ported.
- ASI bootstrap, native MPRIS helper, asynchronous HTTPS cover worker and
  token-matched cover publications remain. Windows self-update is disabled
  under `linux-proton`; the default non-feature Windows path remains available.
- `asi/build.rs` retains removal of `CARGO_ENCODED_RUSTFLAGS` and `RUSTFLAGS`
  before nested Cargo, plus Linux `-C target-feature=-crt-static`. The generated
  helper actually embedded in the release DLL was inspected as dynamically
  linked ELF, with `/lib64/ld-linux-x86-64.so.2` and `libc.so.6`. The generated
  262144-byte icon RGBA blob was also verified present in the DLL.
- Linux docs now identify v0.3.3 as untested in-game. Historical v0.3.2 release
  notes are unchanged. No installed mod, game launcher or game process was used.

## Validation commands and results

From the repository root:

```sh
cargo +1.100.1 test --locked --manifest-path tools/linux/host/Cargo.toml
```

Exit 0: **4 passed**, 0 failed/ignored (HTTPS URL rules, RGBA crop/alpha,
asynchronous cover identity/token publication, request parsing).

From `asi/`, using the environment's default Cargo/Rust 1.97.0:

```sh
CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER=lld-link CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS='-C target-feature=+crt-static -L native=/home/vanta/.cache/cargo-xwin/xwin/crt/lib/x86_64 -L native=/home/vanta/.cache/cargo-xwin/xwin/sdk/lib/um/x86_64 -L native=/home/vanta/.cache/cargo-xwin/xwin/sdk/lib/ucrt/x86_64' cargo build --locked --release --target x86_64-pc-windows-msvc --features linux-proton
```

Exit 0: release DLL built, including nested native host. Two warning categories:
unused WinRT `decode_icon` in the Linux feature, and `lld-link` LNK4099 missing
Microsoft CRT debug PDBs. No compile/link errors.

```sh
cargo check --locked --target x86_64-pc-windows-msvc --no-default-features
cargo check --locked --tests --target x86_64-pc-windows-msvc --no-default-features
CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER=lld-link CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS='-C target-feature=+crt-static -L native=/home/vanta/.cache/cargo-xwin/xwin/crt/lib/x86_64 -L native=/home/vanta/.cache/cargo-xwin/xwin/sdk/lib/um/x86_64 -L native=/home/vanta/.cache/cargo-xwin/xwin/sdk/lib/ucrt/x86_64' cargo check --locked --tests --target x86_64-pc-windows-msvc --features linux-proton
```

All exit 0. These Windows-target checks type-check tests; they do **not** execute
Windows/ASI tests or prove game/runtime behavior.

`git diff --check` passes. `git range-diff` confirms the four-commit replay;
the original Linux release-notes file and upstream architecture files listed
above compare unchanged.

Build output remains local in
`asi/target/x86_64-pc-windows-msvc/release/vi_radio.dll` (and `.pdb`).
Nothing was installed, pushed, force-updated, tagged or released.

## Remaining manual game tests

- ASI/helper startup under Proton/Steam Runtime, without the Python wrapper.
- Wheel name/icon, unrelated stations, song/artist text, and rapid cover changes.
- Tune-in/out, grace period, car exit, house/world radio ownership and controller skips.
- In-game audio level/`volume_db`, beat tracking and capture interruption recovery.
- Save/world reloads and icon-slot lifetime.
- Helper/MPRIS failure, heartbeat timeout, normal unload/exit and desktop-output restoration.

The rebase/build phase did not launch the game.

## Subsequent LarpCity game test — 2026-12-19

With the game closed, the built ASI was installed after backing up the old
ASI/config to `~/Projects/vi-radio-pre-v033-20261219-qLsvF2/`.
Configuration was preserved. Installed SHA-256:
`898a64f97fd369769f0f9ff3859cf4d8a3637e5d0dd20adcfe66e1f39954dc63`.

The player reported it working. Session `vi_radio.log` records:

```text
91093 icon: texture 0x971889ae0 over pixels 0x62530000 in our slot 0x98d
91361 link: album cover -> token 2
91361 icon: cover -> texture 0x9727ea720 (buffer 0)
91366 PipeWire: packets=251 peak=0.966
```

This supports initial audio/icon/metadata/cover operation on the player's
CachyOS/LarpCity/Proton setup. It does not establish the remaining reload,
controller, world-radio, recovery, volume calibration or long-session tests,
nor pengVin compatibility.
