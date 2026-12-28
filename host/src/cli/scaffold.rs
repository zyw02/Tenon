//! Keep a generated plugin portable. The Cargo adapter finds the kit on
//! each developer's machine and never embeds a path from the creator's host.
use super::{BIN, files, package};
use plugin_host::Result;
use std::{fs, path::Path};

pub(super) fn create(name: &str) -> Result<()> {
    package::artifact(name)?;
    if matches!(name, "plugin-sdk" | "plugin_sdk") {
        return Err("the name plugin-sdk is reserved by the plugin's SDK dependency".into());
    }
    let plugins = Path::new("plugins");
    let dir = plugins.join(name);
    let stage = files::Stage::new(plugins)?;
    let root = &stage.0;
    let toolchain = super::compiler::TOOLCHAIN;
    fs::write(
        root.join("rust-toolchain.toml"),
        format!("[toolchain]\nchannel = \"{toolchain}\"\nprofile = \"minimal\"\n"),
    )?;
    fs::create_dir(root.join("src"))?;
    fs::create_dir(root.join(".sdk"))?;
    fs::write(root.join(".gitignore"), "/target/\n")?;
    fs::write(
        root.join("Cargo.toml"),
        format!(
            r#"[package]
name = "{name}"
version = "0.1.0"
edition = "2024"
rust-version = "{toolchain}"
publish = false

[dependencies]
plugin-sdk = {{ path = ".sdk" }}

[workspace]
"#
        ),
    )?;
    fs::write(
        root.join("src/lib.rs"),
        include_str!("scaffold/greeting.rs").replace("greeting", name),
    )?;
    fs::write(
        root.join(".sdk/Cargo.toml"),
        r#"[package]
name = "plugin-sdk"
version = "0.4.0"
edition = "2024"
publish = false

[lib]
path = "lib.rs"
doctest = false
"#,
    )?;
    fs::write(
        root.join(".sdk/build.rs"),
        include_str!("scaffold/build.rs"),
    )?;
    fs::write(
        root.join(".sdk/lib.rs"),
        "extern crate plugin_author;\npub use plugin_author::*;\n",
    )?;
    let _guard = files::lock(plugins)?;
    if dir.symlink_metadata().is_ok() {
        return Err(format!("{} already exists", dir.display()).into());
    }
    fs::rename(root, &dir)?;
    println!(
        "Created {}/src/lib.rs\n{BIN} dev {name}\n{BIN} call {name} greet '\"Ada\"' --dev",
        dir.display()
    );
    Ok(())
}
