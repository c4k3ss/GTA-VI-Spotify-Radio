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

The missing cross-link cache has now been restored using xwin 0.10.0:
MSVC CRT 14.44 and Windows SDK 10.0.26100, x86-64 desktop only, without debug
runtime/symbol packages. The xwin release archive was verified against
SHA-256 `d870eb4b2f390878af6da1ccd3cf321d22fcb72720984853b4be732ae597fc88`.
No MinGW/dynamic CRT substitutions, custom ASI startup stubs, entry-point
overrides or panic/ABI changes are used.

The `linux-proton` release ASI built successfully from integration commit
`0960da8747e4d8e3000c8483ff469d30e9343818`, with static MSVC CRT:
SHA-256 `eb07167f204132f5754810a0ba76da05792ac2a5f887c422013316285b979caa`.
Linker warnings about unavailable Microsoft CRT debug PDBs are expected; they
do not mean a missing runtime dependency.

A loader smoke test passed under Proton Experimental in an isolated temporary
prefix: LoadLibrary, seven expected exports and FreeLibrary. The harness used
the DLL's existing idle-host guard; no game hooks or native helper were started.
This is not in-game testing and does not establish gameplay compatibility.

The native embedded-helper payload did build as static PIE (no ELF interpreter
or NEEDED entries), SHA-256
`3e973f3e6af8fc4581e453eec32a2d85be6733fa8ca88efaa091cb665c856efc`.
It matches the payload embedded in the ASI and is not installed separately.

With game/helpers closed, only the ASI was installed in the existing LarpCity
mods location, after backing up the previous ASI outside the mods directory.
The installed checksum matches the artifact. Configuration, saves, launcher,
shader cache and Spotify were not modified. Local build details and the
backup/rollback receipt are in the ignored
`artifacts/upstream-refresh-0960da8/` directory.

No push, PR, release, ZIP, updater activation or account change. PR and future
fork-release text are prepared locally; release publication must wait for the
upstream merge and final artifact verification. Gameplay testing is pending.
