//! Bind the development SDK to its build inputs. The host separately pins
//! every approved plugin's bytes. This fingerprint is not an attestation.
use ring::digest::{Context, SHA256};
use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rustc-check-cfg=cfg(plugin_sdk_runtime)");
    let rustc = env::var("RUSTC").unwrap();
    let target = env::var("TARGET").unwrap();
    let query = |args: &[&str]| {
        let out = Command::new(&rustc).args(args).output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    let version = query(&["-vV"]);
    let dir = query(&["--print", "target-libdir", "--target", &target]);
    let libs: Vec<_> = fs::read_dir(dir.trim())
        .unwrap()
        .flatten()
        .map(|f| f.path())
        .filter(|f| {
            f.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("libstd-")
                && f.extension().is_some_and(|ext| ext == "so")
        })
        .collect();
    assert_eq!(libs.len(), 1, "expected exactly one dynamic Rust std");
    let std = &libs[0];
    println!(
        "cargo:rustc-env=SDK_STD={}",
        std.file_name().unwrap().to_str().unwrap()
    );
    let mut hash = Context::new(&SHA256);
    for input in [
        version,
        target,
        env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default(),
        env::var("CARGO_CFG_PANIC").unwrap(),
        env::var("OPT_LEVEL").unwrap(),
        env::var("CARGO_FEATURE_SERVICES").unwrap_or_default(),
    ] {
        hash.update(input.as_bytes());
        hash.update(&[0]);
    }
    let mut inputs = vec![
        std.clone(),
        PathBuf::from("src/lib.rs"),
        PathBuf::from("Cargo.toml"),
        PathBuf::from("build.rs"),
    ];
    if env::var_os("CARGO_FEATURE_SERVICES").is_some() {
        println!("cargo:rerun-if-env-changed=PLUGIN_PORTABLE_HOST");
        if env::var_os("PLUGIN_PORTABLE_HOST").is_some() {
            println!("cargo:rustc-cfg=plugin_sdk_runtime");
            hash.update(b"prepared-runtime\0");
        } else {
            // Direct ABI consumers still get the entry macro from this crate.
            for file in ["lib.rs", "plugin.rs", "calls.rs"] {
                inputs.push(PathBuf::from("../../../sdk/macros/entry/src").join(file));
            }
        }
        inputs.push(PathBuf::from("src/services.rs"));
        inputs.push(PathBuf::from("src/receipt.rs"));
        inputs.push(PathBuf::from("src/routing.rs"));
        inputs.push(PathBuf::from("src/events.rs"));
        inputs.push(PathBuf::from("src/scope.rs"));
        inputs.push(PathBuf::from("src/config.rs"));
        inputs.push(PathBuf::from("src/view.rs"));
        inputs.push(PathBuf::from("src/alarm.rs"));
        inputs.push(PathBuf::from("src/task.rs"));
        inputs.push(PathBuf::from("src/child.rs"));
        inputs.push(PathBuf::from("src/accessor.rs"));
        inputs.push(PathBuf::from("src/cleanup.rs"));
        inputs.push(PathBuf::from("../../../sdk/src/property.rs"));
        inputs.push(PathBuf::from("../../../sdk/src/logging.rs"));
        inputs.push(PathBuf::from("../../../sdk/src/routing_values.rs"));
        inputs.push(PathBuf::from("../../../sdk/src/affinity_rules.rs"));
        inputs.push(PathBuf::from("../../../sdk/src/affinity_values.rs"));
        inputs.push(PathBuf::from("src/provision.rs"));
        inputs.push(PathBuf::from("src/effects.rs"));
        inputs.push(PathBuf::from("../../../sdk/macros/src/lib.rs"));
        inputs.push(PathBuf::from("../../../sdk/macros/src/image.rs"));
        inputs.push(PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("../Cargo.lock"));
    }
    for file in inputs {
        println!("cargo:rerun-if-changed={}", file.display());
        hash.update(&fs::read(file).unwrap());
    }
    let hex: String = hash
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    println!("cargo:rustc-env=SDK_ID={hex}");
}
