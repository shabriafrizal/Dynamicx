fn main() {
    println!("cargo:rerun-if-changed=assets/App.ico");
    println!("cargo:rerun-if-changed=assets/app.manifest");
    // Mirrors the target condition on the deep_filter dependency in Cargo.toml.
    println!("cargo::rustc-check-cfg=cfg(deepfilter)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if !(os == "windows" && arch == "aarch64") {
        println!("cargo:rustc-cfg=deepfilter");
    }
    if os == "windows" {
        let mut res = winresource::WindowsResource::new();
        res.set_language(0x0409); // English (US) so Explorer/PowerShell read VersionInfo cleanly.
        res.set_icon("assets/App.ico")
            .set("ProductName", "Dynamicx")
            .set("FileDescription", "Dynamicx Microphone Processor")
            .set("CompanyName", "Dynamicx Contributors")
            .set("LegalCopyright", "MIT OR Apache-2.0");
        // MinGW already links a default manifest; adding a second causes an .rsrc merge warning.
        if !cfg!(target_env = "gnu") {
            res.set_manifest_file("assets/app.manifest");
        }
        if let Err(e) = res.compile() {
            println!("cargo:warning=failed to embed Windows resources: {e}");
        } else if cfg!(target_env = "gnu") {
            if let Ok(out_dir) = std::env::var("OUT_DIR") {
                let obj = std::path::Path::new(&out_dir).join("resource.o");
                if obj.is_file() {
                    // GNU ld ignores unreferenced .a archives containing only .rsrc; link .o directly.
                    println!("cargo:rustc-link-arg={}", obj.display());
                }
            }
        }
    }
}
