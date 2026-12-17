fn main() {
    println!("cargo:rerun-if-changed=../tools/linux/host");
    if std::env::var_os("CARGO_FEATURE_LINUX_PROTON").is_none() {
        return;
    }
    if !std::env::var("HOST").unwrap_or_default().starts_with("x86_64-unknown-linux-") {
        panic!("linux-proton must be cross-compiled on x86_64 Linux");
    }

    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let target = out.join("linux-host-build");
    let status = std::process::Command::new(std::env::var_os("CARGO").unwrap())
        .args(["build", "--release", "--locked", "--manifest-path", "../tools/linux/host/Cargo.toml",
               "--target", "x86_64-unknown-linux-gnu"])
        .env("CARGO_TARGET_DIR", &target)
        .status()
        .expect("could not run Cargo for the native Linux bridge");
    assert!(status.success(), "native Linux bridge build failed");
    std::fs::copy(target.join("x86_64-unknown-linux-gnu/release/vi_radio_host"),
                  out.join("vi_radio_host"))
        .expect("could not embed the native Linux bridge");
}
