//! Configure the native Lua module's linkage.

// Rust guideline compliant 2026-10-07

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        // Lua supplies the API symbols when it loads the installed module.
        println!("cargo:rustc-cdylib-link-arg=-undefined");
        println!("cargo:rustc-cdylib-link-arg=dynamic_lookup");
        println!("cargo:rustc-cdylib-link-arg=-Wl,-install_name,@rpath/vivid_sdk.so");
    }
}
