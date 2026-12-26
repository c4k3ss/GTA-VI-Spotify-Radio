# Build the Linux / Proton feature

Build on x86-64 Linux with Rust **1.100.1** (pinned in `asi/rust-toolchain.toml`),
an MSVC-compatible linker, Windows SDK/CRT import libraries and a musl C
compiler. `ring` builds C/assembly, so Rust's musl target alone is not enough.

```sh
rustup target add --toolchain 1.100.1 x86_64-pc-windows-msvc x86_64-unknown-linux-musl
```

Put `musl-gcc` on PATH, or set `CC_x86_64_unknown_linux_musl` to its absolute
path. Windows cross-linking can use `lld-link` and import libraries obtained
with xwin. Configure their paths through your Cargo target settings or
`CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER` and
`CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS`; their installation paths are
machine-specific.

From `asi/`:

```sh
cargo +1.100.1 build --locked --release --target x86_64-pc-windows-msvc --features linux-proton
```

`build.rs` builds and embeds the native helper and decodes the PNG icon.
It removes inherited Windows Rust flags from the nested build and selects
static musl with Rust's self-contained linker. Do not substitute static glibc:
NSS/DNS can fail when it loads the host's dynamic resolver modules.

Output: `asi/target/x86_64-pc-windows-msvc/release/vi_radio.dll`.
With the game closed, install it as `Larp/mods/vi_radio.asi`.

## Tests

From the repository root:

```sh
cargo +1.100.1 test --locked --manifest-path tools/linux/host/Cargo.toml
```

For the static helper:

```sh
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS='-C target-feature=+crt-static -C linker=rust-lld -C link-self-contained=yes'
cargo +1.100.1 test --locked --manifest-path tools/linux/host/Cargo.toml --target x86_64-unknown-linux-musl
```

The routing regression tests start a private D-Bus service with mock MPRIS and
fake pactl responses; they do not control desktop Spotify or prove real
PipeWire/game behavior. `dbus-daemon` must be available for these tests.
The same native test command also compiles the ASI's pure pause snapshot
detector, pause policy, Wine path conversion, shared log-path redaction and
serialized log-line tests (including short/interrupted writes) directly from their source modules, plus the
four-line presentation-state parser. No game memory or Windows APIs are used
by those tests.

The live pause reader uses `ReadProcessMemory` on the current process and
rejects failed or partial reads. Startup logs name the failed build identity
or instruction check (using only this build's existing RVAs). Invalid runtime
snapshots keep the bridge paused immediately. Only persistent streaks of 20
consecutive failures (about 3 seconds at the 150 ms tick) are reported, then
at most once per 30 seconds; recovery reports count and age only for a
previously reported streak.
These diagnostics do not establish support for another game build.

From `asi/`, the default Windows path can also be type-checked:

```sh
cargo +1.100.1 check --locked --target x86_64-pc-windows-msvc --no-default-features
```

The native helper's protocol remains compatible with older four/five-field
requests. A sixth request field carries menu pause. Artwork is published
before its token: an 8-byte LE token plus exactly 262144 RGBA bytes.
PCM uses coherent shared file mappings on x86-64 little-endian Linux/Wine.
Both binaries include `asi/src/audio_ring.rs`: counter and PCM words are
atomic, with release/acquire publication and post-copy reuse validation.
The layout is still a 4-byte counter plus 32 × 3840-byte slots; only the newest
31 completed slots are readable. Rejected copies never reach the mixer.
Do not mix a new atomic peer with an old buffered/non-atomic peer.
The helper preserves the counter across capture restarts and never truncates
a pre-existing ring. These native tests do not establish Wine mapping behavior.

Volume-guard tests use private temporary state directories and private D-Bus
services. They cover durable journals, locking, process identity and explicitly
requested recovery; they never read or change desktop Spotify's volume.
MPRIS fixtures also delay volume application across ticks to check both gate
and restoration confirmations. A Set reply alone never grants Play, and
pending restoration must not re-mute or tear down the retained route.
Build/test success does not establish runner or controller compatibility.
