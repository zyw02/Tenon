//! Cargo adds the build destination to LD_LIBRARY_PATH when invoking rustc.
//! Our CLI also acts as the rustc wrapper. Always load its own ABI first,
//! even while Cargo is compiling a different host in a different profile.
use std::{env, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=PLUGIN_PORTABLE_HOST");
    let mut paths = String::from("$ORIGIN");
    if env::var_os("PLUGIN_PORTABLE_HOST").is_none() {
        // An ordinary cargo build stores the ABI in deps and std in rustup.
        // Prepared kits instead ship both libraries next to the executable.
        let libs = Command::new(env::var_os("RUSTC").unwrap())
            .args([
                "--print",
                "target-libdir",
                "--target",
                &env::var("TARGET").unwrap(),
            ])
            .output()
            .expect("query Rust standard library");
        assert!(libs.status.success());
        paths = String::from("$ORIGIN/deps:$ORIGIN:");
        paths.push_str(String::from_utf8(libs.stdout).unwrap().trim());
    }
    println!("cargo:rustc-link-arg-bins=-Wl,--disable-new-dtags,-rpath,{paths}");
}
