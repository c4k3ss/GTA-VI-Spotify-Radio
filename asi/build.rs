fn main() {
    println!("cargo:rerun-if-changed=../tools/linux/host");
    println!("cargo:rerun-if-changed=../assets/icon.png");
    if std::env::var_os("CARGO_FEATURE_LINUX_PROTON").is_none() {
        return;
    }
    if !std::env::var("HOST").unwrap_or_default().starts_with("x86_64-unknown-linux-") {
        panic!("linux-proton must be cross-compiled on x86_64 Linux");
    }

    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let decoder = png::Decoder::new(std::fs::File::open("../assets/icon.png").expect("built-in icon missing"));
    let mut reader = decoder.read_info().expect("built-in icon is not a PNG");
    let mut pixels = vec![0; reader.output_buffer_size()];
    let image = reader.next_frame(&mut pixels).expect("built-in icon cannot be decoded");
    assert_eq!((image.width, image.height, image.color_type, image.bit_depth),
               (256, 256, png::ColorType::Rgba, png::BitDepth::Eight),
               "built-in icon must be 256x256 RGBA8");
    assert_eq!(image.buffer_size(), 256 * 256 * 4);
    std::fs::write(out.join("icon_rgba.bin"), &pixels[..image.buffer_size()])
        .expect("could not embed the built-in icon as RGBA");
    let target = out.join("linux-host-build");
    let status = std::process::Command::new(std::env::var_os("CARGO").unwrap())
        .args(["build", "--release", "--locked", "--manifest-path", "../tools/linux/host/Cargo.toml",
                "--target", "x86_64-unknown-linux-gnu"])
        .env("CARGO_TARGET_DIR", &target)
        // The outer Windows cross-build may pass +crt-static to build scripts.
        // A static-glibc host helper crashes in NSS during artwork DNS lookup.
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .env("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS", "-C target-feature=-crt-static")
        .status()
        .expect("could not run Cargo for the native Linux bridge");
    assert!(status.success(), "native Linux bridge build failed");
    std::fs::copy(target.join("x86_64-unknown-linux-gnu/release/vi_radio_host"),
                  out.join("vi_radio_host"))
        .expect("could not embed the native Linux bridge");
}
