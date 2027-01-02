use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        // Unoptimized GPUI rendering can exhaust the default main-thread stack.
        // Match nianova-app's 8 MiB virtual stack reservation.
        println!("cargo:rustc-link-arg-bin=nianova-release=/STACK:8388608");
    }
}
