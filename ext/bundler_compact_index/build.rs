fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "macos" {
        // Ruby resolves rb_* symbols from the host process at load time.
        println!("cargo:rustc-link-arg=-Wl,-undefined,dynamic_lookup");
    }
}
