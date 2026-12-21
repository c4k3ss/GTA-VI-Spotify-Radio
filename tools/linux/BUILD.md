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

From `asi/`, the default Windows path can also be type-checked:

```sh
cargo +1.100.1 check --locked --target x86_64-pc-windows-msvc --no-default-features
```

The native helper's protocol remains compatible with older four/five-field
requests. A sixth request field carries menu pause. Artwork is published
before its token: an 8-byte LE token plus exactly 262144 RGBA bytes.
Build/test success does not establish runner or controller compatibility.
