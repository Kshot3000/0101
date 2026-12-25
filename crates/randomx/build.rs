//! Compiles the bundled RandomX library and our addition to it.

use std::{env, path::Path};

fn main() {
    let source = "vendor/RandomX";
    println!("cargo::rerun-if-changed={source}");
    println!("cargo::rerun-if-changed=src/signed_hash.cpp");

    // First, because it uses the library and must be linked before it.
    cc::Build::new()
        .cpp(true)
        .std("c++14")
        .opt_level(3)
        .include(format!("{source}/src"))
        .file("src/signed_hash.cpp")
        .compile("zero1_signed_hash");

    // Always optimized: a debug build of RandomX is unusably slow.
    let out = cmake::Config::new(source).profile("Release").build_target("randomx").build();
    let build = Path::new(&out).join("build");
    println!("cargo::rustc-link-search=native={}", build.display());
    // Visual Studio puts its output one folder deeper.
    println!("cargo::rustc-link-search=native={}", build.join("Release").display());
    println!("cargo::rustc-link-lib=static=randomx");

    match env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("windows") => println!("cargo::rustc-link-lib=advapi32"),
        Ok("macos") => println!("cargo::rustc-link-lib=c++"),
        _ => println!("cargo::rustc-link-lib=stdc++"),
    }
}
