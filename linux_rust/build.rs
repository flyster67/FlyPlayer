fn main() {
    println!("cargo:rustc-link-lib=mpv");
    println!("cargo:rerun-if-changed=ui/app.slint");
    slint_build::compile("ui/app.slint").expect("Slint compilation failed");
}
