//! Build the relocatable SDK from the locked workspace. Local paths are added
//! to rustc, never to Cargo's build identity or the shared ABI's fingerprint.
use super::{
    BIN,
    files::{self, Stage, sha, write_json},
};
use plugin_host::Result;
use serde_json::{Value, json};
use std::{
    env, fs,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub(super) const ABI: &str = "libplugin_abi.so";
pub(super) const SDK: &str = "libplugin_sdk.rlib";
pub(super) const CONTRACT: &str = "libplugin_contracts.rlib";
const ENTRY: &str = "metadata/libplugin_entry.so";
const AUTHOR: &str = "metadata/libplugin_author.rlib";
pub(super) const OPTIMIZE: &str = "-Copt-level=3";
// The dynamic ABI needs an exact compiler, independent of Cargo's minimum version.
pub(super) const TOOLCHAIN: &str = "1.97.1";
const REMAP: &str = "PLUGIN_BUILD_REMAP";
const BIND: &str = "PLUGIN_BUILD_BIND_SDK";

// For a dual-use crate Cargo supplies the resident SDK. The dynamic build
// passes its own --extern last. Never replace the SDK for dependency crates.
pub(super) fn bind_sdk(build: &mut Command, home: &Path) {
    if let Some(prior) = env::var_os("RUSTC_WORKSPACE_WRAPPER").filter(|v| !v.is_empty()) {
        build.env("PLUGIN_BUILD_PRIOR_WRAPPER", prior);
    } else {
        build.env_remove("PLUGIN_BUILD_PRIOR_WRAPPER");
    }
    build
        .env("RUSTC_WORKSPACE_WRAPPER", home.join(BIN))
        .env(BIND, "1");
}

fn bind_externs(args: &mut Vec<std::ffi::OsString>) {
    for key in ["plugin_sdk=", "plugin_contracts="] {
        let mut seen = false;
        for i in (0..args.len().saturating_sub(1)).rev() {
            if args[i] == "--extern" && args[i + 1].as_encoded_bytes().starts_with(key.as_bytes()) {
                if seen {
                    args.drain(i..i + 2);
                }
                seen = true;
            }
        }
    }
}

pub(super) fn rustc_wrapper() -> Result<()> {
    let paths = env::var_os(REMAP);
    let bind = env::var_os(BIND).is_some();
    if paths.is_none() && !bind {
        return Ok(());
    }
    // Cargo forwards wrapper environment variables to build scripts too.
    // A build script may use normal kernel commands, e.g. kernel sdk-id.
    let mut args = env::args_os().skip(1);
    let Some(rustc) = args.next() else {
        return Ok(());
    };
    if bind
        && !Path::new(&rustc).ends_with("rustc")
        && env::var_os("RUSTC").as_ref() != Some(&rustc)
    {
        return Ok(());
    }
    let mut args = args.collect::<Vec<_>>();
    if bind {
        bind_externs(&mut args);
    }
    let mut compiler = match env::var_os("PLUGIN_BUILD_PRIOR_WRAPPER") {
        Some(prior) => {
            let mut cmd = Command::new(prior);
            cmd.arg(rustc);
            cmd
        }
        None => Command::new(rustc),
    };
    compiler
        .env_remove(REMAP)
        .env_remove(BIND)
        .env_remove("PLUGIN_BUILD_PRIOR_WRAPPER")
        .args(args);
    if !bind && env::var("CARGO_CRATE_NAME").as_deref() == Ok("plugin_abi") {
        let script = env::var("PLUGIN_BUILD_ABI_SCRIPT")?;
        compiler.args(["-Clink-arg=-T", &format!("-Clink-arg={script}")]);
    }
    if let Some(spec) = paths {
        let flags: Vec<String> = serde_json::from_str(spec.to_str().ok_or("invalid rustc paths")?)?;
        compiler.args(flags);
    }
    Err(compiler.exec().into())
}

fn query(args: &[&str]) -> Result<String> {
    let output = Command::new("rustc")
        .env("RUSTUP_TOOLCHAIN", TOOLCHAIN)
        .args(args)
        .output()
        .map_err(|e| format!("rustc {TOOLCHAIN} is required to build from source: {e}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

pub(super) fn compiler_dir(name: &str) -> Result<PathBuf> {
    Ok(PathBuf::from(query(&["--print", name])?.trim()))
}

pub(super) fn run(command: &mut Command) -> Result<()> {
    let status = command.status()?;
    if !status.success() {
        return Err(format!(
            "{} failed ({status})",
            command.get_program().to_string_lossy()
        )
        .into());
    }
    Ok(())
}

fn remap(root: &Path, target: &Path) -> Result<Vec<String>> {
    let cargo = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".cargo")))
        .ok_or("set CARGO_HOME")?;
    let mut paths = Vec::new();
    for (path, label) in [
        (root.to_owned(), "kernel"),
        (target.to_owned(), "build"),
        (root.join(cargo), "cargo"),
        (compiler_dir("sysroot")?, "toolchain"),
    ] {
        let real = path.canonicalize()?;
        for entry in [path, real] {
            if !paths.iter().any(|(p, _)| *p == entry) {
                paths.push((entry, label));
            }
        }
    }
    paths.sort_by_key(|(p, _)| p.components().count());
    Ok(paths
        .iter()
        .map(|(p, label)| format!("--remap-path-prefix={}=/rust/{label}", p.display()))
        .collect())
}

struct Build {
    release: PathBuf,
    paths: Vec<String>,
    _guard: fs::File,
}

fn compile_host(examples: bool, portable: bool) -> Result<Build> {
    let root = env::current_dir()?;
    if !root.join("host/Cargo.toml").is_file() || !root.join("sdk/src/lib.rs").is_file() {
        return Err("run this command from the source workspace root".into());
    }
    let mut target =
        root.join(env::var_os("PLUGIN_SDK_TARGET").unwrap_or_else(|| "target/dylib-build".into()));
    if portable {
        target.push("portable-v2");
    }
    fs::create_dir_all(&target)?;
    let target = target.canonicalize()?;
    let guard = files::lock(&target)?;
    let paths = remap(&root, &target)?;
    let stage = Stage::new(&target)?;
    let mut cargo = Command::new("cargo");
    // Select the exact libraries used by this build. The unversioned
    // release paths remain unambiguous when deps/ contains stale hashes.
    cargo
        .args([
            "build",
            "--release",
            "--locked",
            "--offline",
            "--manifest-path",
            "host/Cargo.toml",
            "--package",
            "plugin-host",
            "--package",
            "plugin-entry",
            "--package",
            "serde_json",
            "--lib",
            "--bin",
            BIN,
        ])
        .env("CARGO_TARGET_DIR", &target)
        .env("RUSTUP_TOOLCHAIN", TOOLCHAIN)
        .env("CARGO_INCREMENTAL", "0")
        .env("RUSTFLAGS", "-Cprefer-dynamic")
        .env("PLUGIN_PORTABLE_HOST", "1")
        .env_remove("CARGO_ENCODED_RUSTFLAGS");
    if !cfg!(feature = "bridge") {
        cargo.arg("--no-default-features");
    }
    if examples {
        cargo.args(["--features", "plugin-host/examples"]);
    }
    if portable {
        let script = stage.0.join("abi.ld");
        fs::write(
            &script,
            "SECTIONS { /DISCARD/ : { *(.comment) } } INSERT AFTER .text;\n",
        )?;
        if let Some(prior) = env::var_os("RUSTC_WRAPPER").filter(|v| !v.is_empty()) {
            cargo.env("PLUGIN_BUILD_PRIOR_WRAPPER", prior);
        } else {
            cargo.env_remove("PLUGIN_BUILD_PRIOR_WRAPPER");
        }
        // A concurrent workspace test can relink the bootstrap executable
        // or replace its unversioned debug ABI between rustc invocations.
        // Pin the current executable and libraries for this one Cargo run.
        let wrapper = stage.0.join(BIN);
        fs::copy("/proc/self/exe", &wrapper)?;
        let current = env::current_exe()?;
        let dir = current.parent().ok_or("invalid executable path")?;
        let abi = dir.join("deps").join(ABI);
        let abi = if abi.is_file() && !dir.join("compiler.json").is_file() {
            abi
        } else {
            dir.join(ABI)
        };
        fs::copy(abi, stage.0.join(ABI))?;
        let std = stdlib(&compiler_dir("target-libdir")?)?;
        fs::copy(&std, stage.0.join(std.file_name().unwrap()))?;
        cargo
            .env("RUSTC_WRAPPER", wrapper)
            .env(REMAP, serde_json::to_string(&paths)?)
            .env("PLUGIN_BUILD_ABI_SCRIPT", script);
    }
    run(&mut cargo)?;
    Ok(Build {
        release: target.join("release"),
        paths,
        _guard: guard,
    })
}

fn stdlib(dir: &Path) -> Result<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path
            .file_name()
            .is_some_and(|s| s.to_string_lossy().starts_with("libstd-"))
            && path.extension().is_some_and(|e| e == "so")
        {
            files.push(path);
        }
    }
    if files.len() != 1 {
        return Err(format!(
            "expected one Rust shared standard library in {}",
            dir.display()
        )
        .into());
    }
    Ok(files.remove(0))
}

fn copy_profiles(from: &Path, to: &Path) -> Result<()> {
    if from.is_dir() {
        for entry in fs::read_dir(from)? {
            let folder = entry?.path();
            let file = folder.join("profile.json");
            if file.is_file() {
                let dest = to.join(folder.file_name().unwrap());
                fs::create_dir_all(&dest)?;
                fs::copy(file, dest.join("profile.json"))?;
            }
        }
    }
    fs::create_dir_all(to.join("default"))?;
    write_json(&to.join("default/profile.json"), &json!([]))
}

/// Ship audited source with the author kit. Preparing a kit must not build
/// optional plugin dependencies or install, authorize or start a plugin.
#[cfg(feature = "bridge")]
fn standard_sources(root: &Path, home: &Path) -> Result<()> {
    use std::path::Component;
    let source = root.join("bridge/plugins");
    let dest = home.join("standard");
    for line in fs::read_to_string(source.join("sources.txt"))?.lines() {
        let file = Path::new(line);
        if line.is_empty() || !file.components().all(|c| matches!(c, Component::Normal(_))) {
            return Err("invalid standard plugin source path".into());
        }
        let to = dest.join(file);
        fs::create_dir_all(to.parent().unwrap())?;
        let mut output = fs::File::create_new(to)?;
        std::io::copy(&mut files::regular(&source.join(file))?, &mut output)?;
    }
    Ok(())
}

fn rustc(home: &Path, dep: &str, path: &str) -> Command {
    let mut cmd = Command::new("rustc");
    cmd.env("RUSTUP_TOOLCHAIN", TOOLCHAIN)
        .args(["--edition=2024", "-Cprefer-dynamic", "-Cpanic=unwind"])
        .arg("-L")
        .arg(format!("dependency={}", home.display()))
        .arg("-L")
        .arg(format!("dependency={}", home.join("metadata").display()))
        .arg("--extern")
        .arg(format!("{dep}={}", home.join(path).display()));
    cmd
}

pub(super) fn plugin_compiler(home: &Path) -> Result<(Value, Command)> {
    let spec = check(home, true)?;
    // Only plugin builds need the author tools. Deployment and host
    // rebuilds can use a runtime without the compiler metadata directory.
    let api = if let Some(author) = spec.get("author") {
        if author["entry"] != sha(&home.join(ENTRY))? || author["api"] != sha(&home.join(AUTHOR))? {
            return Err("plugin compiler does not match this SDK, run kernel prepare".into());
        }
        AUTHOR
    } else {
        // Earlier kits exported the entry macro from the SDK itself.
        SDK
    };
    Ok((spec, rustc(home, "plugin_sdk", api)))
}

fn compile_kit(home: &Path, examples: bool) -> Result<()> {
    let build = compile_host(examples, true)?;
    let release = &build.release;
    let deps = release.join("deps");
    let metadata = home.join("metadata");
    fs::create_dir_all(&metadata)?;
    fs::copy(release.join(BIN), home.join(BIN))?;
    fs::copy(deps.join(ABI), home.join(ABI))?;
    let std = stdlib(&compiler_dir("target-libdir")?)?;
    fs::copy(&std, home.join(std.file_name().unwrap()))?;
    for entry in fs::read_dir(&deps)? {
        let entry = entry?;
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if (s.ends_with(".so")
            && ["libplugin_macros-", "libserde_derive-", "libtokio_macros-"]
                .iter()
                .any(|prefix| s.starts_with(prefix)))
            || (s.ends_with(".rmeta")
                && [
                    "libbytes-",
                    "libserde",
                    "libtokio-",
                    "libpin_project_lite-",
                    "libitoa-",
                    "libzmij-",
                    "libmemchr-",
                    "libmio-",
                    "libsocket2-",
                    "libsignal_hook_registry-",
                    "liblibc-",
                    "liberrno-",
                ]
                .iter()
                .any(|prefix| s.starts_with(prefix)))
        {
            fs::copy(entry.path(), metadata.join(&name))?;
        }
    }
    let root = env::current_dir()?;
    let library = |name: &str, dep: &str, path: &str| {
        let mut cmd = rustc(home, dep, path);
        cmd.args([OPTIMIZE, "--crate-name", name, "--crate-type", "rlib"]);
        cmd
    };
    run(library("plugin_sdk", "plugin_abi", ABI)
        .args(["--cfg", "plugin_image"])
        .arg(root.join("sdk/src/lib.rs"))
        .arg("-o")
        .arg(home.join(SDK))
        .args(&build.paths))?;
    let contract = if examples {
        run(library("plugin_contracts", "plugin_sdk", SDK)
            .arg(root.join("sdk/interop/contracts/src/lib.rs"))
            .arg("-o")
            .arg(home.join(CONTRACT))
            .args(&build.paths))?;
        Some(sha(&home.join(CONTRACT))?)
    } else {
        None
    };
    // Build the author facade last. A change to the entry syntax can then
    // change its Rust metadata without changing any shared binary, including
    // the precompiled contracts in a kit prepared with --examples.
    fs::copy(release.join("libplugin_entry.so"), home.join(ENTRY))?;
    // This private extern is the --cfg plugin_image build above. Only
    // plugin authors see the completed facade under the name plugin_sdk.
    run(library("plugin_author", "plugin_image_sdk", SDK)
        .arg("--extern")
        .arg(format!("plugin_entry={}", home.join(ENTRY).display()))
        .arg("--extern")
        .arg(format!(
            "serde_json={}",
            release.join("libserde_json.rlib").display()
        ))
        .arg(root.join("sdk/src/author.rs"))
        .arg("-o")
        .arg(home.join(AUTHOR))
        .args(&build.paths))?;
    write_json(
        &home.join("compiler.json"),
        &json!({
            "rustc":query(&["-vV"])?,"hostBuild":"workspace","pathMapping":1,
            "author":{"entry":sha(&home.join(ENTRY))?,"api":sha(&home.join(AUTHOR))?},
            "std":sha(&std)?,"abi":sha(&home.join(ABI))?,"sdk":sha(&home.join(SDK))?,"contract":contract
        }),
    )?;
    copy_profiles(
        &root.join("sdk/interop/profiles"),
        &home.join("plugins/profiles"),
    )?;
    #[cfg(feature = "bridge")]
    standard_sources(&root, home)?;
    Ok(())
}

pub(super) fn check(home: &Path, building: bool) -> Result<Value> {
    let spec: Value =
        serde_json::from_slice(&fs::read(home.join("compiler.json")).map_err(|e| {
            format!(
                "no SDK in {} ({e}), run {BIN} prepare first",
                home.display()
            )
        })?)?;
    let std = stdlib(home)?;
    if spec["std"] != sha(&std)? {
        return Err("installed Rust shared standard library changed".into());
    }
    if building {
        if spec["rustc"] != query(&["-vV"])? {
            return Err("use the exact Rust toolchain selected by this SDK".into());
        }
        let local = stdlib(&compiler_dir("target-libdir")?)?;
        if std.file_name() != local.file_name() || spec["std"] != sha(&local)? {
            return Err("compiler standard library mismatch".into());
        }
    }
    if spec["abi"] != sha(&home.join(ABI))? || spec["sdk"] != sha(&home.join(SDK))? {
        return Err("SDK build mismatch".into());
    }
    if !spec["contract"].is_null() && spec["contract"] != sha(&home.join(CONTRACT))? {
        return Err("sample contracts do not match the build".into());
    }
    Ok(spec)
}

pub(super) fn compatibility(spec: &Value) -> Result<Value> {
    let version = spec["rustc"].as_str().ok_or("invalid compiler version")?;
    let target = version
        .lines()
        .find_map(|s| s.strip_prefix("host: "))
        .ok_or("invalid compiler target")?;
    Ok(
        json!({"target":target,"rustc":version.lines().next(),"std":spec["std"],"abi":spec["abi"],"sdk":spec["sdk"],"contract":spec["contract"]}),
    )
}

pub(super) fn id(home: &Path) -> Result<String> {
    Ok(files::hash(&files::canonical(&compatibility(&check(
        home, false,
    )?)?)?))
}

/// A deployment needs the SDK fingerprint inputs for offline admission, but
/// never the compiler facade, example sources, profiles or local approvals.
pub(super) fn export_runtime(home: &Path, dest: &Path) -> Result<String> {
    let spec = check(home, false)?;
    let stage = Stage::for_new_dir(dest)?;
    for name in [BIN, "compiler.json", ABI, SDK] {
        fs::copy(home.join(name), stage.0.join(name))?;
    }
    if !spec["contract"].is_null() {
        fs::copy(home.join(CONTRACT), stage.0.join(CONTRACT))?;
    }
    let std = stdlib(home)?;
    fs::copy(&std, stage.0.join(std.file_name().unwrap()))?;
    fs::create_dir(stage.0.join("plugins"))?;
    let fingerprint = id(&stage.0)?;
    stage.publish_new(dest)?;
    Ok(fingerprint)
}

pub(super) fn prepare(home: &Path, examples: bool) -> Result<()> {
    let parent = home.parent().ok_or("expected a private build directory")?;
    let current = if home.try_exists()? {
        if !home.symlink_metadata()?.is_dir()
            || (!home.join("compiler.json").is_file() && fs::read_dir(home)?.next().is_some())
        {
            return Err(format!(
                "destination is not a private runtime directory: {}",
                home.display()
            )
            .into());
        }
        Some(files::lock(home)?)
    } else {
        None
    };
    let stage = Stage::new(parent)?;
    let kit = stage.0.join("runtime");
    compile_kit(&kit, examples)?;
    // Run the staged binary itself to check relocatability and the distributed
    // SDK before touching any existing installation.
    let sdk_id = id(&kit)?;
    run(Command::new(kit.join(BIN))
        .env_clear()
        .arg("sdk-id")
        .stdout(Stdio::null()))?;
    let _guard = files::lock(parent)?;
    let mut backup = None;
    if home.try_exists()? {
        // Concurrent first-time prepares may both start with no directory.
        // Only the first publisher may install without a runtime lock.
        let locked = current
            .as_ref()
            .ok_or("runtime appeared during prepare, retry")?;
        files::check_directory(locked, home)?;
        if !home.symlink_metadata()?.is_dir()
            || (!home.join("compiler.json").is_file() && fs::read_dir(home)?.next().is_some())
        {
            return Err(format!(
                "destination is not a private runtime directory: {}",
                home.display()
            )
            .into());
        }
        let old = Stage::new(parent)?;
        let previous = parent.join(format!(
            "{}-previous-{}",
            home.file_name().unwrap().to_string_lossy(),
            old.0.file_name().unwrap().to_string_lossy()
        ));
        fs::rename(&old.0, &previous)?;
        let dest = previous.join("runtime");
        fs::rename(home, &dest)?;
        backup = Some(dest);
    } else if current.is_some() {
        return Err("runtime disappeared during prepare, retry".into());
    }
    if let Err(err) = fs::rename(&kit, home) {
        if let Some(path) = backup {
            fs::rename(path, home)?;
        }
        return Err(err.into());
    }
    if let Some(path) = backup {
        println!("previous runtime: {}", path.display());
    }
    println!("runtime: {}\nSDK ID: {sdk_id}", home.display());
    Ok(())
}

pub(super) fn rebuild(home: &Path) -> Result<()> {
    let spec = check(home, true)?;
    if spec["hostBuild"] != "workspace" || !matches!(spec["pathMapping"].as_u64(), None | Some(1)) {
        return Err("unsupported SDK build layout, prepare a separate SDK".into());
    }
    let build = compile_host(!spec["contract"].is_null(), !spec["pathMapping"].is_null())?;
    if sha(&build.release.join("deps").join(ABI))? != spec["abi"] {
        return Err(
            "ABI library changed, use a matching SDK or rebuild the plugins separately".into(),
        );
    }
    let stage = Stage::new(home)?;
    let candidate = stage.0.join(BIN);
    fs::copy(build.release.join(BIN), &candidate)?;
    run(Command::new(&candidate)
        .env_clear()
        .env("LD_LIBRARY_PATH", home)
        .arg("--help")
        .stdout(Stdio::null()))?;
    let _guard = files::lock(&home.join("compiler.json"))?;
    if check(home, false)? != spec {
        return Err("SDK changed while rebuilding the host".into());
    }
    fs::rename(candidate, home.join(BIN))?;
    println!("Updated {}. Restart to use it.", home.join(BIN).display());
    Ok(())
}
