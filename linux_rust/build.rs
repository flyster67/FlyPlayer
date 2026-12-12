fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let out_dir = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR not set"));
    let source = "vendor/miniaudio/miniaudio_shim.c";
    println!("cargo:rerun-if-changed=vendor/miniaudio/miniaudio.h");
    println!("cargo:rerun-if-changed=vendor/miniaudio/miniaudio_shim.c");

    if target_os == "windows" && target_env == "msvc" {
        let object = out_dir.join("miniaudio_shim.obj");
        let status = std::process::Command::new("cl.exe")
            .args(["/nologo", "/O2", "/MD", "/c"])
            .arg(format!("/Fo{}", object.display()))
            .arg(source)
            .status()
            .expect("Failed to run cl.exe; use an MSVC developer environment");
        assert!(status.success(), "cl.exe failed to compile miniaudio");
        let status = std::process::Command::new("lib.exe")
            .arg("/nologo")
            .arg(format!(
                "/OUT:{}",
                out_dir.join("miniaudio_shim.lib").display()
            ))
            .arg(&object)
            .status()
            .expect("Failed to run lib.exe; use an MSVC developer environment");
        assert!(status.success(), "lib.exe failed to archive miniaudio");
        println!("cargo:rustc-link-lib=ole32");
    } else {
        println!("cargo:rerun-if-env-changed=CC");
        let object = out_dir.join("miniaudio_shim.o");
        let status =
            std::process::Command::new(std::env::var("CC").unwrap_or_else(|_| "cc".into()))
                .args(["-O2", "-fPIC", "-c", "-o"])
                .arg(&object)
                .arg(source)
                .status()
                .expect("Failed to run C compiler for miniaudio");
        assert!(status.success(), "C compiler failed to compile miniaudio");
        let status = std::process::Command::new("ar")
            .arg("rcs")
            .arg(out_dir.join("libminiaudio_shim.a"))
            .arg(&object)
            .status()
            .expect("Failed to run ar for miniaudio");
        assert!(status.success(), "ar failed to archive miniaudio");
        if target_os == "linux" {
            for library in ["dl", "pthread", "m"] {
                println!("cargo:rustc-link-lib={library}");
            }
        }
    }
    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=miniaudio_shim");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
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
    println!("cargo:rerun-if-changed=ui/app.slint");
    slint_build::compile("ui/app.slint").expect("Slint compilation failed");
}
