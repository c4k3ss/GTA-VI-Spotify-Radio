# Upstream v0.3.4 refresh (not released)

## Sources and history

- Previous local main: `303a012de834ff9aa1577198a70e237ec4cf4112`.
- Logger candidate retained: `985feb8b7e664fed48a081d677a2a7de90af5bfe`.
- Official v0.3.4: `e0b16ef32248cdf3d87c071e650545a3bab1a48b`.
- Official main inspected/fetched: `bc7a703e010e544e332cef9e1e28ab7002cb8aa8`.
- Official linux remains `c7c94e487a4c6c56ae03ffbf76f87696c2ba7385`,
  whose tree matches the previous local main.

Integration uses a normal merge on `local/upstream-refresh`, not a replay of
the older duplicated/merged Linux history. Existing branches and commits are
not rewritten. Cargo's v0.3.4 version comes from upstream; no release is made.

## Decisions

The Windows default path includes the upstream in-process close guard,
per-device volume restoration, missing-media-session protection, artist UIA
catch-up, COM decoder MTA lifetime fix and renamed-repository updater.
The upstream documentation and Windows compatibility reports are retained.
Discord release announcements are not imported; the fork workflow is unchanged.

For Linux/Proton:

- Preserve native MPRIS/PipeWire routing, volume-confirmation/retry journal,
  atomic PCM mapping, menu/map pause and controller handling.
- Compile a no-op close adapter instead of Windows window/console hooks.
  Native helper cleanup remains the owner of pause/volume recovery.
- Missing bridge startup stops link/capture rather than trying Windows media,
  volume or WASAPI APIs. The feature build is Linux/Wine-only.
- Preserve the gain-1 S16LE capture safety gate at 2.0; upstream's 8.0 gate
  addresses amplified Windows WASAPI capture, not this native path.
- Auto-update remains disabled. Do not install upstream's Windows binary.

The logger candidate's shared Windows/Wine/Linux path redactor is reused.
Buffered lines are now protected by a mutex across this module's callers,
including retries on short/interrupted writes. This is not a cross-process
or cross-DLL atomic-write promise. The new synthetic concurrent short-writer
test fails if individual fragments can interleave.

## Validation and limits

Rust 1.100.1, locked dependency versions:

- Native GNU helper tests: **119 passed**.
- Static musl helper tests: **119 passed**.
- MSVC-target release test checks: default and `linux-proton` passed.
  These type-check Windows tests; they do not execute them.
- No desktop Spotify, real routing, game or helper session is used by the
  native mocked regression tests.

The private musl compiler cache was missing. It was restored without a system
install from the same v1.2.5 mirror archive used previously:
`https://codeload.github.com/ifduyue/musl/tar.gz/refs/tags/v1.2.5`,
SHA-256 `83ff394502d1c334b040ea9bc66ec48bba453585e25b05f4bde3741d8245d883`.

Full ASI linking still requires the MSVC static CRT/SDK libraries previously
used via xwin. That cache is absent. No MinGW/dynamic CRT substitutions,
custom startup stubs, entry-point overrides or panic/ABI changes are used.
No newly linked ASI or in-game validation is claimed.

The native embedded-helper payload did build as static PIE (no ELF interpreter
or NEEDED entries), SHA-256
`3e973f3e6af8fc4581e453eec32a2d85be6733fa8ca88efaa091cb665c856efc`.
It is not a linked ASI and is not installed separately.

No install, push, PR, release, ZIP, updater activation or account change.
The previously installed ASI and rollback artifacts are not modified.
