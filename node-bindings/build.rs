// Rust guideline compliant 2026-10-07

fn main() {
    napi_build::setup();

    // The LLVM-MinGW toolchain also ships a DLL that stock Node does not carry.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu")
        && std::env::var("CARGO_CFG_TARGET_ABI").as_deref() == Ok("llvm")
    {
        println!("cargo::rustc-link-lib=static=unwind");
    }
}
