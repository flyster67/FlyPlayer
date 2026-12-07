fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-env-changed=MPV_LIB_DIR");
        if let Ok(dir) = std::env::var("MPV_LIB_DIR") {
            if !dir.is_empty() {
                println!("cargo:rustc-link-search=native={dir}");
            }
        }
        println!("cargo:rerun-if-changed=assets/flyplayer.rc");
        println!("cargo:rerun-if-changed=assets/flyplayer_icon.ico");
        let res_path =
            std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR not set"))
                .join("flyplayer.res");
        let status = std::process::Command::new("rc.exe")
            .current_dir("assets")
            .args(["/nologo", "/fo"])
            .arg(&res_path)
            .arg("flyplayer.rc")
            .status()
            .expect("Failed to run rc.exe; use an MSVC developer environment");
        assert!(status.success(), "rc.exe failed to compile FlyPlayer icon");
        println!("cargo:rustc-link-arg-bin=flyplayer={}", res_path.display());
    }
    println!("cargo:rustc-link-lib=mpv");
    println!("cargo:rerun-if-changed=ui/app.slint");
    slint_build::compile("ui/app.slint").expect("Slint compilation failed");
}
