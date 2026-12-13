fn main() {
    // The Cheip OS version: the release workflow writes it into Cargo.toml;
    // a build from the source tree (version 0.0.0 there) takes it from the
    // RELEASE file, so ports built from main show the real version
    let pkg = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let ver = if pkg != "0.0.0" {
        pkg
    } else {
        std::fs::read_to_string("../RELEASE").map(|s| s.trim().to_string()).unwrap_or_else(|_| "0.0.0".into())
    };
    println!("cargo:rustc-env=CHEIP_VERSION={ver}");
    println!("cargo:rerun-if-changed=../RELEASE");
    let ui_dir = std::env::var("CHEIP_UI_DIR").unwrap_or_else(|_| "ui".into());
    println!("cargo:rerun-if-env-changed=CHEIP_UI_DIR");
    println!("cargo:rustc-check-cfg=cfg(cheip_classic2008)");
    if ui_dir.contains("classic2008") {
        println!("cargo:rustc-cfg=cheip_classic2008");
    }
    let config = slint_build::CompilerConfiguration::new()
        .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles);
    let entry = format!("{ui_dir}/main.slint");
    slint_build::compile_with_config(&entry, config).expect("compilazione UI Slint fallita");
}
