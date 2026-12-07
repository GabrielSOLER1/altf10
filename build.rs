fn main() {
    println!("cargo:rerun-if-changed=altf10.manifest");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    // Embed the application manifest when linking natively on Windows MSVC.
    if target_os == "windows" && target_env == "msvc" && cfg!(target_os = "windows") {
        let manifest = std::path::Path::new("altf10.manifest")
            .canonicalize()
            .unwrap_or_else(|_| std::path::PathBuf::from("altf10.manifest"));
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}", manifest.display());
    }
}
