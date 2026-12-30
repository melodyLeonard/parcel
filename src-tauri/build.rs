fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        println!("cargo:rustc-link-arg-cdylib=-Wl,-z,max-page-size=16384");
    }
    if std::env::var("CARGO_CFG_TARGET_VENDOR").as_deref() == Ok("apple") {
        println!("cargo:rerun-if-changed=src/apple.m");
        println!("cargo:rerun-if-changed=src/scan.m");
        println!("cargo:rustc-link-lib=framework=Vision");
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("ios") {
            println!("cargo:rustc-link-lib=framework=PhotosUI");
        }
        cc::Build::new()
            .file("src/apple.m")
            .file("src/scan.m")
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .flag("-fmodules")
            .flag(format!(
                "-fmodules-cache-path={}/modules",
                std::env::var("OUT_DIR").unwrap()
            ))
            .compile("parcel_apple");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        assert!(std::process::Command::new("bash")
            .args(["system/Controls/build-macos.sh", "host"])
            .status()
            .expect("Compile Control Center intent")
            .success());
    }
    tauri_build::build()
}
