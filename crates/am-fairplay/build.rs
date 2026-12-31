fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo::rerun-if-changed=src/android/guard.c");
        cc::Build::new()
            .file("src/android/guard.c")
            .warnings(true)
            .extra_warnings(true)
            .compile("am_fairplay_guard");
    }
}
