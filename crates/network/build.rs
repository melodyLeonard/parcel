fn main() {
    if std::env::var("CARGO_CFG_TARGET_VENDOR").as_deref() == Ok("apple") {
        println!("cargo:rerun-if-changed=src/direct.m");
        cc::Build::new()
            .file("src/direct.m")
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .compile("parcel_direct");
        println!("cargo:rustc-link-lib=framework=Network");
        println!("cargo:rustc-link-lib=framework=Foundation");
    }
}
