fn main() {
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rerun-if-changed=src/permission_guide.m");
        println!("cargo:rerun-if-changed=src/audio_tap.m");
        println!("cargo:rustc-link-lib=framework=CoreAudio");
        // The standalone Command Line Tools keep Swift compatibility archives
        // outside the default linker search path on Intel.
        if let Ok(swift) = std::process::Command::new("xcrun")
            .args(["--find", "swiftc"])
            .output()
        {
            let path = String::from_utf8_lossy(&swift.stdout);
            if let Some(usr) = std::path::Path::new(path.trim()).ancestors().nth(2) {
                let libs = usr.join("lib/swift/macosx");
                if libs.is_dir() {
                    println!("cargo:rustc-link-search=native={}", libs.display());
                }
            }
        }
        cc::Build::new()
            .file("src/audio_tap.m")
            .file("src/permission_guide.m")
            .flag("-fobjc-arc")
            .compile("permission_guide");
        println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
        println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path/../Frameworks");
    }
    tauri_build::build()
}
