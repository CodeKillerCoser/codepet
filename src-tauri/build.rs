fn main() {
    #[cfg(target_os = "macos")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=src/platform/window_drawer");
        println!("cargo:rerun-if-changed=src/platform/main_window_anchor.m");
        cc::Build::new()
            .file("src/platform/main_window_anchor.m")
            .flag("-fno-objc-arc")
            .compile("main_window_anchor");
        cc::Build::new()
            .files(["src/platform/window_drawer/macos.m", "src/platform/window_drawer/watch.m"])
            .flag("-fobjc-arc")
            .compile("pet_window_drawer");
        println!("cargo:rustc-link-lib=framework=ApplicationServices");
        println!("cargo:rustc-link-lib=framework=ImageIO");
    }
    tauri_build::build()
}
