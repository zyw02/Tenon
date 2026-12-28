//! Let Cargo checks and local tests use the same SDK as kernel build.
use std::{env, fs, os::unix::fs::symlink, path::PathBuf};

fn main() {
    println!("cargo::rerun-if-env-changed=PLUGIN_SDK_HOME");
    println!("cargo::rerun-if-env-changed=PATH");
    let home = env::var_os("PLUGIN_SDK_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::split_paths(&env::var_os("PATH")?)
                .map(|dir| dir.join("kernel"))
                .find(|file| file.is_file())?
                .canonicalize()
                .ok()?
                .parent()
                .map(PathBuf::from)
        })
        .and_then(|dir| dir.canonicalize().ok())
        .filter(|dir| dir.join("metadata/libplugin_author.rlib").is_file())
        .expect("put the prepared kernel on PATH or set PLUGIN_SDK_HOME");
    println!("cargo::rerun-if-changed={}/compiler.json", home.display());
    // Cargo extends the test loader's search path only inside its own
    // target directory. Link the kit there without copying the runtime.
    let link = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("sdk");
    if link.is_symlink() {
        fs::remove_file(&link).unwrap();
    }
    symlink(home, &link).unwrap();
    println!("cargo::rustc-link-search={}", link.display());
    println!("cargo::rustc-link-search={}/metadata", link.display());
}
