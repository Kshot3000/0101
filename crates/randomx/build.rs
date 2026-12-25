//! Compiles the bundled RandomX library.

use std::{env, path::Path};

fn main() {
    let source = "vendor/RandomX";
    println!("cargo::rerun-if-changed={source}");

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
