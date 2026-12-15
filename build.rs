fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=assets/zet.ico");
        println!("cargo:rerun-if-changed=packaging/zet.rc");
        let version = concat!(
            "ZET_VERSION=",
            env!("CARGO_PKG_VERSION_MAJOR"),
            ",",
            env!("CARGO_PKG_VERSION_MINOR"),
            ",",
            env!("CARGO_PKG_VERSION_PATCH"),
            ",0"
        );
        embed_resource::compile("packaging/zet.rc", [version])
            .manifest_required()
            .expect("Windows application resources");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    println!("cargo:rerun-if-changed=mac-client/native/NativeError.h");
    let mut sources = cc::Build::new();
    if std::env::var_os("CARGO_FEATURE_QA").is_some() {
        println!("cargo:rerun-if-changed=mac-client/native/tests/CaptureFixture.inc");
        println!("cargo:rerun-if-changed=mac-client/native/tests/CameraFixture.inc");
        println!("cargo:rerun-if-changed=mac-client/native/tests/DesktopCaptureFixture.inc");
        sources.define("NUVION_CAPTURE_TEST", None);
    }
    for name in [
        "GameInput",
        "FrameGeneration",
        "Player",
        "Capture",
        "Camera",
        "DesktopCapture",
        "SystemAudio",
    ] {
        let path = format!("mac-client/native/{name}");
        println!("cargo:rerun-if-changed={path}.h");
        println!("cargo:rerun-if-changed={path}.m");
        sources.file(format!("{path}.m"));
    }
    sources
        .flag("-fobjc-arc")
        .flag("-fblocks")
        .compile("nuvion_apple");
    for framework in [
        "AppKit",
        "AVFoundation",
        "Foundation",
        "VideoToolbox",
        "CoreMedia",
        "CoreVideo",
        "Metal",
        "MetalFX",
        "QuartzCore",
        "CoreGraphics",
        "CoreImage",
        "ScreenCaptureKit",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
