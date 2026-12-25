fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "macos" {
        println!("cargo:rerun-if-changed=src/macos/sck_bridge.m");
        println!("cargo:rerun-if-changed=src/macos/background.m");
        println!("cargo:rerun-if-changed=src/macos/overlay.m");
        cc::Build::new()
            .file("src/macos/sck_bridge.m")
            .file("src/macos/background.m")
            .file("src/macos/overlay.m")
            .flag("-fobjc-arc")
            .flag("-Wno-deprecated-declarations")
            .compile("zeroframe_sck_bridge");

        for fw in [
            "ScreenCaptureKit",
            "CoreMedia",
            "CoreVideo",
            "CoreGraphics",
            "CoreFoundation",
            "ImageIO",
            "UniformTypeIdentifiers",
            "Foundation",
            "AppKit",
            "ApplicationServices",
        ] {
            println!("cargo:rustc-link-lib=framework={fw}");
        }
    }
}
