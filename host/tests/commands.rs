//! Ordinary tests only need the CLI. The dynamic library suite also runs
//! the ignored tests with a prepared SDK and a compiler on PATH.
#[path = "commands/control.rs"]
mod control;
#[path = "commands/updates.rs"]
mod updates;

use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

const PROGRAM: &str = env!("CARGO_BIN_EXE_kernel");

struct Workspace(PathBuf);
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Resident(Child);
impl Drop for Resident {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn cli(dir: &Path) -> Command {
    let mut cmd = Command::new(PROGRAM);
    cmd.current_dir(dir)
        .env_clear()
        .env("PATH", "")
        .env("PLUGIN_SDK_HOME", Path::new(PROGRAM).parent().unwrap())
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    cmd
}

fn run(dir: &Path, args: &[&str]) -> Value {
    let result = cli(dir)
        .args(args)
        .arg("--plugins")
        .arg(dir)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

fn prepared_kernel() -> Command {
    // Cargo runs tests from host/, including for workspace-relative SDKs.
    let path = PathBuf::from(std::env::var_os("PLUGIN_SDK_HOME").unwrap());
    let home = if path.is_relative() && !path.join("kernel").is_file() {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(path)
    } else {
        path
    };
    let home = home.canonicalize().unwrap();
    let mut cmd = Command::new(home.join("kernel"));
    cmd.env("PLUGIN_SDK_HOME", home);
    cmd
}

fn start(dir: &Path, profile: &str) -> Resident {
    start_with(cli(dir), dir, profile)
}

fn start_with(mut command: Command, dir: &Path, profile: &str) -> Resident {
    let mut server = Resident(
        command
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .args(["serve", "--profile", profile, "--plugins"])
            .arg(dir)
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(server.0.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    let row: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(row["state"], "started");
    assert_eq!(row["pid"], server.0.id());
    server
}

#[test]
fn new_creates_a_portable_plugin_without_overwriting_existing_work() {
    let work = Workspace(std::env::temp_dir().join(format!("new plugin {}", std::process::id())));
    fs::create_dir(&work.0).unwrap();
    let new = |name: &str| cli(&work.0).args(["new", name]).output().unwrap();
    assert!(!new("../escape").status.success());
    assert!(!new("plugin-sdk").status.success());
    assert!(new("my-plugin").status.success());
    let plugin = work.0.join("plugins/my-plugin");
    let manifest = fs::read_to_string(plugin.join("Cargo.toml")).unwrap();
    assert!(manifest.contains(r#"path = ".sdk""#));
    let version = env!("CARGO_PKG_RUST_VERSION");
    let channel = format!(r#"channel = "{version}""#);
    assert!(
        include_str!("../../rust-toolchain.toml")
            .lines()
            .any(|line| line == channel)
    );
    let toolchain = fs::read_to_string(plugin.join("rust-toolchain.toml")).unwrap();
    assert!(toolchain.lines().any(|line| line == channel));
    assert!(manifest.contains(&format!(r#"rust-version = "{version}""#)));
    let entry = plugin.join("src/lib.rs");
    assert!(
        fs::read_to_string(&entry)
            .unwrap()
            .contains(r#"#[service("my-plugin")]"#)
    );
    fs::write(&entry, "work in progress").unwrap();
    assert!(!new("my-plugin").status.success());
    assert_eq!(fs::read_to_string(entry).unwrap(), "work in progress");
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and Cargo on PATH"]
fn cargo_plugin_uses_the_prepared_sdk_and_publishes_only_successful_builds() {
    let work =
        Workspace(std::env::temp_dir().join(format!("cargo project {}", std::process::id())));
    let root = &work.0;
    fs::create_dir(root).unwrap();
    let target = root.join("target");
    let run = |args: &[&str]| {
        prepared_kernel()
            .current_dir(root)
            .env("CARGO_TARGET_DIR", &target)
            .env("CARGO_NET_OFFLINE", "true")
            .args(args)
            .output()
            .unwrap()
    };
    let new = run(&["new", "greeting"]);
    assert!(new.status.success(), "{new:?}");
    // Exercise the quick start before adding a custom target or build script.
    let first = run(&["build", "greeting"]);
    assert!(first.status.success(), "{first:?}");
    assert!(root.join("dist/greeting/greeting.so").is_file());
    assert!(root.join("dist/greeting/plugin.json").is_file());
    let dir = root.join("plugins/greeting");
    let src = dir.join("src/lib.rs");
    let code = fs::read_to_string(&src).unwrap();
    let check = r#"
#[test]
fn identity() {
    let value: plugin_sdk::Value = plugin_sdk::json!({"name": plugin_manifest().name});
    assert_eq!(value["name"], "greeting");
}
"#;
    fs::write(&src, format!("{code}\n{check}")).unwrap();
    let tests = Command::new("cargo")
        .current_dir(&dir)
        .env(
            "PLUGIN_SDK_HOME",
            Path::new(prepared_kernel().get_program()).parent().unwrap(),
        )
        .env("CARGO_TARGET_DIR", &target)
        .args(["test", "--offline", "--lib"])
        .output()
        .unwrap();
    assert!(tests.status.success(), "{tests:?}");
    // A custom lib target wins over a stale src/lib.rs on implicit lookup.
    let manifest = "plugins/greeting/Cargo.toml";
    let config = fs::read_to_string(root.join(manifest)).unwrap();
    fs::write(
        root.join(manifest),
        format!("{config}\n[lib]\npath='src/entry.rs'\n"),
    )
    .unwrap();
    let entry = dir.join("src/entry.rs");
    fs::rename(&src, &entry).unwrap();
    fs::write(&src, "compile_error!(\"wrong library\");").unwrap();
    // Cargo build scripts inherit the compiler wrapper environment. A
    // normal kernel invocation there still needs to dispatch normally.
    fs::write(
        dir.join("build.rs"),
        r#"
fn main() {
    let kit = std::env::var_os("PLUGIN_SDK_HOME").unwrap();
    let kernel = std::path::Path::new(&kit).join("kernel");
    let id = std::process::Command::new(kernel).arg("sdk-id").output().unwrap();
    assert!(id.status.success());
}
"#,
    )
    .unwrap();
    let built = run(&["build", "greeting"]);
    assert!(built.status.success(), "{built:?}");
    let build = || run(&["build", "next", "--src", manifest]);
    let second = build();
    assert!(second.status.success(), "{second:?}");
    let package = root.join("dist/next");
    let read = || fs::read(package.join("plugin.json")).unwrap();
    let good = read();
    let doc: Value = serde_json::from_slice(&good).unwrap();
    assert_eq!(doc["id"], "greeting");
    assert_eq!(doc["package"], "next");
    let image = fs::read(package.join("next.so")).unwrap();
    fs::write(&entry, "compile_error!(\"broken edit\");").unwrap();
    let failure = build();
    assert!(!failure.status.success());
    assert!(String::from_utf8_lossy(&failure.stderr).contains("broken edit"));
    assert!(!String::from_utf8_lossy(&failure.stdout).contains("broken edit"));
    assert_eq!(read(), good);
    assert!(fs::read(package.join("next.so")).unwrap() == image);
}

#[test]
fn admission_respects_discovery_grants_and_legacy_allowlists() {
    use plugin_host::{PluginSource, ServiceDescription};
    use serde_json::json;

    let work =
        Workspace(std::env::temp_dir().join(format!("kernel grants {}", std::process::id())));
    let profile = work.0.join("profiles/lab");
    fs::create_dir_all(&profile).unwrap();
    let shape = |version: &str| ServiceDescription {
        affinity: Default::default(),
        key: "memory".into(),
        version: version.into(),
        methods: [("search".into(), 1)].into(),
        signatures: [("search".into(), "String -> Result<String>".into())].into(),
    };
    let compiled = [shape("1.0"), shape("2.0")];
    let check = |spec: &Value| PluginSource::check_contracts(&work.0, "lab", spec, &compiled);
    let implicit = json!({"name": "reader", "inject": [], "optional": [], "provide": []});
    let mut explicit = implicit.clone();
    explicit["optional"] = json!([compiled[0]]);

    fs::write(profile.join("allowed-plugins.json"), r#"["reader"]"#).unwrap();
    check(&implicit).unwrap();
    let legacy = profile.join("cordis.json");
    fs::write(&legacy, r#"[{"name":"reader","id":"reader"}]"#).unwrap();
    check(&implicit).unwrap();
    fs::write(
        &legacy,
        r#"[{"name":"reader","id":"reader","discover":["memory"]}]"#,
    )
    .unwrap();
    assert!(check(&implicit).is_err());
    let path = profile.join("profile.json");
    for grant in [r#","discover":[]"#, r#","discover":["other.*"]"#] {
        fs::write(
            &path,
            format!(r#"[{{"name":"reader","id":"reader"{grant}}}]"#),
        )
        .unwrap();
        check(&implicit).unwrap();
        let error = check(&explicit).unwrap_err().to_string();
        assert!(error.contains("compiled contract mismatch"), "{error}");
    }
    for grant in ["", r#","discover":["memory"]"#] {
        fs::write(
            &path,
            format!(r#"[{{"name":"reader","id":"reader"{grant}}}]"#),
        )
        .unwrap();
        let error = check(&implicit).unwrap_err().to_string();
        assert!(
            error.contains("ambiguous service contract memory"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn reloading_a_legacy_approval_cannot_silently_grant_discovery() -> plugin_host::Result<()> {
    use plugin_host::{Host, PluginSource};
    use serde_json::json;

    let root = std::env::temp_dir().join(format!("kernel grants reload {}", std::process::id()));
    fs::create_dir(&root)?;
    let work = Workspace(root);
    let profile = work.0.join("profiles/lab");
    fs::create_dir_all(&profile)?;
    // The disabled parent keeps the reader selected without mapping an image.
    let mut rows = json!([
        {"id":"parent","name":"parent","disabled":true},
        {"id":"reader","name":"reader","owner":"parent"}
    ]);
    let path = profile.join("profile.json");
    fs::write(&path, rows.to_string())?;
    let record = work.0.join("reader.approved.json");
    let mut approval = json!({
        "description":{"name":"reader","inject":[],"optional":[],"provide":[]},
        "digest":"00".repeat(32),"shared":false
    });
    fs::write(&record, approval.to_string())?;
    // SAFETY: this test controls the entire profile and supplies no native code.
    let source = unsafe { PluginSource::trusted(&work.0, "lab")? };
    let mut host = Host::start(Some(source)).await?;
    host.command("manifest reader").await?;
    assert!(!host.load("reader").await?.replaced);

    // Reinstalling even a contract-free image uses the new default. A
    // hot swap must compare effective grants before treating it as a no-op.
    approval["contracts"] = json!([]);
    fs::write(&record, approval.to_string())?;
    let error = host.load("reader").await.unwrap_err();
    assert!(error.to_string().contains("discovery grants changed"));
    rows[1]["discover"] = json!([]);
    fs::write(&path, rows.to_string())?;
    assert!(!host.load("reader").await?.replaced);

    host.remove("reader").await?;
    rows[1]["discover"] = json!(["memory"]);
    fs::write(&path, rows.to_string())?;
    host.load("reader").await?;
    approval.as_object_mut().unwrap().remove("contracts");
    fs::write(&record, approval.to_string())?;
    assert!(!host.load("reader").await?.replaced);
    approval["contracts"] = Value::Null;
    fs::write(&record, approval.to_string())?;
    assert!(host.command("manifest reader").await.is_err());
    host.shutdown().await
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn linked_sdk_contracts_follow_the_manifest_even_with_type_aliases() {
    let work =
        Workspace(std::env::temp_dir().join(format!("kernel records {}", std::process::id())));
    let dir = &work.0;
    fs::create_dir(dir).unwrap();
    // Build through the stock SDK, including linker collection. Looking at the
    // public JSON alone would miss stray records retained in the shared rlib.
    for (fields, expected) in [
        ("", vec![]),
        ("provide(Source)", vec!["ctx.node-source"]),
        (
            "provide(Store, plugin_sdk::affinity::BindingHandoffService)",
            vec!["ctx.binding-handoff", "ctx.binding-store"],
        ),
        (
            "optional(plugin_sdk::affinity::BindingStoreService)",
            vec!["ctx.binding-store"],
        ),
        (
            r#"inject_named(Source, "first"), inject_named(plugin_sdk::routing::NodeSourceService, "second")"#,
            vec!["ctx.node-source"],
        ),
        (
            "provide(Source, Store)",
            vec!["ctx.binding-store", "ctx.node-source"],
        ),
    ] {
        let source = format!(
            r#"
            use plugin_sdk::prelude::*;
            type Source = plugin_sdk::routing::NodeSourceService;
            type Store = plugin_sdk::affinity::BindingStoreService;
            #[plugin(name = "records", {fields})]
            pub fn apply(_ctx: &mut Ctx<'_, Setup>) -> StartResult {{ Ok(()) }}
        "#
        );
        fs::write(dir.join("records.rs"), source).unwrap();
        let output = prepared_kernel()
            .current_dir(dir)
            .args(["build", "records", "--src", "records.rs"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{fields}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let file = fs::File::open(dir.join("dist/records/records.so")).unwrap();
        let mut shapes = dylib_loader::services::read_contracts(&file).unwrap();
        shapes.sort_by(|a, b| a.key.cmp(&b.key));
        assert_eq!(
            shapes.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(),
            expected,
            "{fields}"
        );
        for shape in shapes {
            let methods = match shape.key.as_str() {
                "ctx.node-source" => vec![("next", 1)],
                "ctx.binding-store" => vec![("claim", 2), ("close", 1), ("lookup", 1)],
                "ctx.binding-handoff" => vec![("advance", 2), ("seal", 1)],
                _ => unreachable!(),
            };
            assert_eq!(
                shape
                    .methods
                    .iter()
                    .map(|(k, v)| (k.as_str(), *v))
                    .collect::<Vec<_>>(),
                methods
            );
            assert!(shape.affinity.is_empty());
        }
    }
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn admission_checks_the_locked_profile_and_preserves_compiled_contracts() {
    let work =
        Workspace(std::env::temp_dir().join(format!("kernel admission {}", std::process::id())));
    let dir = &work.0;
    fs::create_dir(dir).unwrap();
    const PROFILE: &str = "admission";
    let profile = |grants: &[&str]| {
        let rows = serde_json::json!([{"id":"reader","name":"reader","discover":grants}]);
        fs::write(dir.join("profile.json"), rows.to_string()).unwrap();
        run(dir, &["profile", PROFILE, "--file", "profile.json"]);
    };
    let execute = |args: &[&str]| {
        prepared_kernel()
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap()
    };
    let build = |source: &str| {
        fs::write(dir.join("reader.rs"), source).unwrap();
        let output = execute(&["build", "reader", "--src", "reader.rs"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = fs::read(dir.join("dist/reader/plugin.json")).unwrap();
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        doc["dylib"]["sha256"].as_str().unwrap().to_owned()
    };
    let admit = |action: &str, sha: &str| {
        execute(&[
            action,
            "reader",
            "--profile",
            PROFILE,
            "--plugins",
            ".",
            "--sha256",
            sha,
        ])
    };
    let source = r#"
        use plugin_sdk::prelude::*;
        #[service(key = "memory", version = "1.0", wire)]
        pub trait Memory { async fn search(&self, query: String) -> Result<String>; }
        #[service(key = "cache", version = "1.0", wire)]
        pub trait Cache { async fn clear(&self) -> Result<()>; }
        #[accessor(key = "enabled", version = "2.0", value = bool, writable)]
        pub struct Enabled;
        #[accessor(key = "fixed", version = "1.0", value = bool)]
        pub struct Fixed;
        #[plugin(name = "reader", optional(MemoryService))]
        pub fn apply(_ctx: &mut Ctx<'_, Setup>) -> StartResult {
            std::fs::write("reader-started", "ready").unwrap();
            Ok(())
        }
    "#;
    profile(&["cache"]);
    let digest = build(source);
    let package = || {
        ["reader.so", "plugin.json"]
            .map(|name| fs::read(dir.join("dist/reader").join(name)).unwrap())
    };
    let good = package();
    let reject_build = |candidate: String, expected: &str| {
        fs::write(dir.join("reader.rs"), candidate).unwrap();
        let rejected = execute(&["build", "reader", "--src", "reader.rs"]);
        let err = String::from_utf8_lossy(&rejected.stderr);
        assert!(
            !rejected.status.success() && err.contains(expected),
            "{err}"
        );
        assert!(package() == good);
    };
    reject_build(
        source.replace(
            "Ok(())",
            r#"
        thread_local! { static SLOT: std::cell::Cell<u8> = const { std::cell::Cell::new(0) }; }
        SLOT.with(|p| std::hint::black_box(p).set(1));
        Ok(())"#,
        ),
        "plugin TLS",
    );
    // Unused contracts still count toward the method limit.
    let methods: String = (0..129)
        .map(|n| format!("async fn read{n}(&self) -> Result<()>;\n"))
        .collect();
    reject_build(
        format!(
            r#"{source}
        #[service(key = "unused", version = "1.0", wire)]
        pub trait Unused {{ {methods} }}"#
        ),
        "unused exceeds 128 methods",
    );
    let reader = fs::File::open(dir).unwrap();
    reader.try_lock().unwrap();
    for action in ["check", "install"] {
        let rejected = admit(action, &digest);
        let err = String::from_utf8_lossy(&rejected.stderr);
        assert!(
            !rejected.status.success() && err.contains("busy"),
            "{action}: {err}"
        );
    }
    reader.unlock().unwrap();
    reader.try_lock_shared().unwrap();
    assert!(admit("check", &digest).status.success());
    assert!(!admit("install", &digest).status.success());
    assert!(!dir.join("reader.approved.json").exists());
    drop(reader);
    let ok = admit("install", &digest);
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let read = || {
        ["reader.so", "reader.plugin.json", "reader.approved.json"]
            .map(|name| fs::read(dir.join(name)).unwrap())
    };
    let original = read();
    // Linker collection must preserve even unused contracts.
    let file = fs::File::open(dir.join("reader.so")).unwrap();
    let compiled = dylib_loader::services::read_contracts(&file).unwrap();
    let mut keys: Vec<_> = compiled.iter().map(|shape| shape.key.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["cache", "enabled", "fixed", "memory"]);
    let property = |key: &str| compiled.iter().find(|s| s.key == key).unwrap();
    assert_eq!(property("enabled").version, "2.0");
    assert_eq!(property("enabled").methods["set"], 1);
    assert_eq!(property("fixed").methods["get"], 0);
    assert!(!property("fixed").methods.contains_key("set"));

    let empty = build(
        r#"use plugin_sdk::prelude::*;
        #[plugin(name = "reader")]
        pub fn apply(_ctx: &mut Ctx<'_, Setup>) -> StartResult { Ok(()) }"#,
    );
    assert!(admit("check", &empty).status.success());
    let unchanged = |sha: &str, expected: &str| {
        for action in ["check", "install"] {
            let output = admit(action, sha);
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success() && error.contains(expected),
                "{action}: {error}"
            );
            assert!(read() == original, "{action} changed the approved package");
        }
    };
    // Directly deployed profiles bypass the CLI's import validation.
    fs::write(
        dir.join("profiles").join(PROFILE).join("profile.json"),
        r#"[{"id":"reader","name":"reader","discover":["*"]}]"#,
    )
    .unwrap();
    unchanged(&empty, "expected an exact service name");
    profile(&["cache"]);

    // Load directly, independently of the installed package.
    let direct = dir.join("direct");
    let settings = Path::new("profiles").join(PROFILE).join("profile.json");
    fs::create_dir_all(direct.join(&settings).parent().unwrap()).unwrap();
    fs::copy(dir.join(&settings), direct.join(&settings)).unwrap();
    let load = |bytes: &[u8], sha: &str| {
        let mut approval: Value = serde_json::from_slice(&original[2]).unwrap();
        approval["digest"] = serde_json::json!(sha);
        fs::write(direct.join("reader.approved.json"), approval.to_string()).unwrap();
        fs::write(direct.join("reader.so"), bytes).unwrap();
        prepared_kernel()
            .current_dir(&direct)
            .args(["console", "--profile", PROFILE, "--plugins", "."])
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let started = direct.join("reader-started");
    use object::{Object, ObjectSection, ObjectSymbol, read::elf::ElfFile64};
    use ring::digest;
    let [image, manifest] = good;
    let elf = ElfFile64::<object::LittleEndian, _>::parse(&image[..]).unwrap();
    let section = elf.section_by_name(".aios.contracts").unwrap();
    let change = |field: &[u8], byte: u8, error: &str| {
        let offset = field.as_ptr() as usize - image.as_ptr() as usize;
        let mut changed = image.clone();
        changed[offset] = byte;
        let sha = digest::digest(&digest::SHA256, &changed)
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let mut doc: Value = serde_json::from_slice(&manifest).unwrap();
        doc["dylib"]["sha256"] = serde_json::json!(sha);
        fs::write(dir.join("dist/reader/reader.so"), &changed).unwrap();
        fs::write(dir.join("dist/reader/plugin.json"), doc.to_string()).unwrap();
        unchanged(&sha, error);
        let output = load(&changed, &sha);
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success() && err.contains(error), "{err}");
        assert!(!started.exists());
    };
    let entry = elf
        .dynamic_symbols()
        .find(|s| s.name().ok() == Some("aios_describe_v1"))
        .unwrap();
    change(
        entry.name_bytes().unwrap(),
        b'_',
        "expected a service image",
    );
    change(
        section.name_bytes().unwrap(),
        b'_',
        "missing service contract section",
    );
    let clear = section
        .data()
        .unwrap()
        .windows(6)
        .find(|s| *s == b"clear\0")
        .unwrap();
    change(clear, 0, "invalid compiled service contract cache");
    let output = load(&image, &digest);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read_to_string(started).unwrap(), "ready");

    // A local grant authorizes a lookup, not a portable dependency.
    let public: Value = serde_json::from_slice(&original[1]).unwrap();
    let imports = public["contracts"]["inject"].as_array().unwrap();
    assert_eq!(imports.len(), 1);
    assert_eq!(imports[0]["key"], "memory");
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn admission_rejects_mixed_image_before_replacing_an_approved_package() {
    let work =
        Workspace(std::env::temp_dir().join(format!("kernel admission {}", std::process::id())));
    let dir = &work.0;
    fs::create_dir(dir).unwrap();
    const PROFILE: &str = "admission";
    let profile = |grants: &[&str]| {
        let rows = serde_json::json!([{"id":"reader","name":"reader","discover":grants}]);
        fs::write(dir.join("profile.json"), rows.to_string()).unwrap();
        run(dir, &["profile", PROFILE, "--file", "profile.json"]);
    };
    let execute = |args: &[&str]| {
        prepared_kernel()
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap()
    };
    let build = |source: &str| {
        fs::write(dir.join("reader.rs"), source).unwrap();
        let output = execute(&["build", "reader", "--src", "reader.rs"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = fs::read(dir.join("dist/reader/plugin.json")).unwrap();
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        doc["dylib"]["sha256"].as_str().unwrap().to_owned()
    };
    let admit = |action: &str, sha: &str| {
        execute(&[
            action,
            "reader",
            "--profile",
            PROFILE,
            "--plugins",
            ".",
            "--sha256",
            sha,
        ])
    };
    let source = r#"
        use plugin_sdk::prelude::*;
        #[service(key = "memory", version = "1.0", wire)]
        pub trait Memory { async fn search(&self, query: String) -> Result<String>; }
        #[service(key = "cache", version = "1.0", wire)]
        pub trait Cache { async fn clear(&self) -> Result<()>; }
        #[accessor(key = "enabled", version = "2.0", value = bool, writable)]
        pub struct Enabled;
        #[accessor(key = "fixed", version = "1.0", value = bool)]
        pub struct Fixed;
        #[plugin(name = "reader", optional(MemoryService))]
        pub fn apply(_ctx: &mut Ctx<'_, Setup>) -> StartResult {
            std::fs::write("reader-started", "ready").unwrap();
            Ok(())
        }
    "#;
    profile(&["cache"]);
    let digest = build(source);
    let package = || {
        ["reader.so", "plugin.json"]
            .map(|name| fs::read(dir.join("dist/reader").join(name)).unwrap())
    };
    let good = package();
    let reject_build = |candidate: String, expected: &str| {
        fs::write(dir.join("reader.rs"), candidate).unwrap();
        let rejected = execute(&["build", "reader", "--src", "reader.rs"]);
        let err = String::from_utf8_lossy(&rejected.stderr);
        assert!(
            !rejected.status.success() && err.contains(expected),
            "{err}"
        );
        assert!(package() == good);
    };
    reject_build(
        source.replace(
            "Ok(())",
            r#"
        thread_local! { static SLOT: std::cell::Cell<u8> = const { std::cell::Cell::new(0) }; }
        SLOT.with(|p| std::hint::black_box(p).set(1));
        Ok(())"#,
        ),
        "plugin TLS",
    );
    // Unused contracts still count toward the method limit.
    let methods: String = (0..129)
        .map(|n| format!("async fn read{n}(&self) -> Result<()>;\n"))
        .collect();
    reject_build(
        format!(
            r#"{source}
        #[service(key = "unused", version = "1.0", wire)]
        pub trait Unused {{ {methods} }}"#
        ),
        "unused exceeds 128 methods",
    );
    let reader = fs::File::open(dir).unwrap();
    reader.try_lock().unwrap();
    for action in ["check", "install"] {
        let rejected = admit(action, &digest);
        let err = String::from_utf8_lossy(&rejected.stderr);
        assert!(
            !rejected.status.success() && err.contains("busy"),
            "{action}: {err}"
        );
    }
    reader.unlock().unwrap();
    reader.try_lock_shared().unwrap();
    assert!(admit("check", &digest).status.success());
    assert!(!admit("install", &digest).status.success());
    assert!(!dir.join("reader.approved.json").exists());
    drop(reader);
    let ok = admit("install", &digest);
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let read = || {
        ["reader.so", "reader.plugin.json", "reader.approved.json"]
            .map(|name| fs::read(dir.join(name)).unwrap())
    };
    let original = read();
    // Linker collection must preserve even unused contracts.
    let file = fs::File::open(dir.join("reader.so")).unwrap();
    let compiled = dylib_loader::services::read_contracts(&file).unwrap();
    let mut keys: Vec<_> = compiled.iter().map(|shape| shape.key.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["cache", "enabled", "fixed", "memory"]);
    let property = |key: &str| compiled.iter().find(|s| s.key == key).unwrap();
    assert_eq!(property("enabled").version, "2.0");
    assert_eq!(property("enabled").methods["set"], 1);
    assert_eq!(property("fixed").methods["get"], 0);
    assert!(!property("fixed").methods.contains_key("set"));

    let empty = build(
        r#"use plugin_sdk::prelude::*;
        #[plugin(name = "reader")]
        pub fn apply(_ctx: &mut Ctx<'_, Setup>) -> StartResult { Ok(()) }"#,
    );
    assert!(admit("check", &empty).status.success());
    let unchanged = |sha: &str, expected: &str| {
        for action in ["check", "install"] {
            let output = admit(action, sha);
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success() && error.contains(expected),
                "{action}: {error}"
            );
            assert!(read() == original, "{action} changed the approved package");
        }
    };
    // Directly deployed profiles bypass the CLI's import validation.
    fs::write(
        dir.join("profiles").join(PROFILE).join("profile.json"),
        r#"[{"id":"reader","name":"reader","discover":["*"]}]"#,
    )
    .unwrap();
    unchanged(&empty, "expected an exact service name");
    profile(&["cache"]);

    // Load directly, independently of the installed package.
    let direct = dir.join("direct");
    let settings = Path::new("profiles").join(PROFILE).join("profile.json");
    fs::create_dir_all(direct.join(&settings).parent().unwrap()).unwrap();
    fs::copy(dir.join(&settings), direct.join(&settings)).unwrap();
    let load = |bytes: &[u8], sha: &str| {
        let mut approval: Value = serde_json::from_slice(&original[2]).unwrap();
        approval["digest"] = serde_json::json!(sha);
        fs::write(direct.join("reader.approved.json"), approval.to_string()).unwrap();
        fs::write(direct.join("reader.so"), bytes).unwrap();
        prepared_kernel()
            .current_dir(&direct)
            .args(["console", "--profile", PROFILE, "--plugins", "."])
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let started = direct.join("reader-started");
    use object::{Object, ObjectSection, ObjectSymbol, read::elf::ElfFile64};
    use ring::digest;
    let [image, manifest] = good;
    let elf = ElfFile64::<object::LittleEndian, _>::parse(&image[..]).unwrap();
    let section = elf.section_by_name(".aios.contracts").unwrap();
    let change = |field: &[u8], byte: u8, error: &str| {
        let offset = field.as_ptr() as usize - image.as_ptr() as usize;
        let mut changed = image.clone();
        changed[offset] = byte;
        let sha = digest::digest(&digest::SHA256, &changed)
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let mut doc: Value = serde_json::from_slice(&manifest).unwrap();
        doc["dylib"]["sha256"] = serde_json::json!(sha);
        fs::write(dir.join("dist/reader/reader.so"), &changed).unwrap();
        fs::write(dir.join("dist/reader/plugin.json"), doc.to_string()).unwrap();
        unchanged(&sha, error);
        let output = load(&changed, &sha);
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success() && err.contains(error), "{err}");
        assert!(!started.exists());
    };
    let entry = elf
        .dynamic_symbols()
        .find(|s| s.name().ok() == Some("aios_describe_v1"))
        .unwrap();
    change(
        entry.name_bytes().unwrap(),
        b'_',
        "expected a service image",
    );
    change(
        section.name_bytes().unwrap(),
        b'_',
        "missing service contract section",
    );
    let clear = section
        .data()
        .unwrap()
        .windows(6)
        .find(|s| *s == b"clear\0")
        .unwrap();
    change(clear, 0, "invalid compiled service contract cache");
    let output = load(&image, &digest);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read_to_string(started).unwrap(), "ready");

    // A local grant authorizes a lookup, not a portable dependency.
    let public: Value = serde_json::from_slice(&original[1]).unwrap();
    let imports = public["contracts"]["inject"].as_array().unwrap();
    assert_eq!(imports.len(), 1);
    assert_eq!(imports[0]["key"], "memory");
    profile(&[]);
    let mixed = build(&format!(
        r#"{source}
        #[service(key = "memory", version = "2.0", accessor = "next", wire)]
        pub trait Next {{ async fn search(&self, query: String) -> Result<String>; }}
    "#
    ));
    for action in ["check", "install"] {
        let result = admit(action, &mixed);
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success(),
            "{action} accepted the mixed image"
        );
        assert!(
            error.contains("compiled contract mismatch"),
            "{action}: {error}"
        );
        assert!(read() == original, "{action} changed the approved package");
    }
}

#[test]
fn commands_target_a_specific_running_profile() {
    let work =
        Workspace(std::env::temp_dir().join(format!("kernel test {} 运行", std::process::id())));
    fs::create_dir(&work.0).unwrap();
    let dir = work.0.as_path();
    fs::write(dir.join("empty.json"), "[]").unwrap();
    for profile in ["first", "second"] {
        let config = run(dir, &["profile", profile, "--file", "empty.json"]);
        assert_eq!(config, serde_json::json!([]));
    }
    let mut first = start(dir, "first");
    let mut second = start(dir, "second");
    assert_eq!(
        run(dir, &["status", "--profile", "first"])["pid"],
        first.0.id()
    );
    assert_eq!(
        run(dir, &["status", "--profile", "second"])["pid"],
        second.0.id()
    );
    assert_eq!(
        run(dir, &["stop", "--profile", "first"])["state"],
        "stopped"
    );
    assert!(first.0.wait().unwrap().success());
    let offline = cli(dir)
        .args(["status", "--profile", "first", "--plugins"])
        .arg(dir)
        .output()
        .unwrap();
    assert!(!offline.status.success());
    assert!(String::from_utf8_lossy(&offline.stderr).contains("no running"));
    assert_eq!(
        run(dir, &["status", "--profile", "second"])["pid"],
        second.0.id()
    );
    assert_eq!(run(dir, &["stop", "--profile", "second"])["loaded"], 0);
    assert!(second.0.wait().unwrap().success());
}

fn install_source(dir: &Path, profile: &str, name: &str, source: &Path) {
    let package = |args: &[&str]| {
        let output = prepared_kernel()
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    package(&["build", name, "--src", source.to_str().unwrap()]);
    let file = dir.join("dist").join(name).join("plugin.json");
    let doc: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    let sha = doc["dylib"]["sha256"].as_str().unwrap();
    package(&[
        "install",
        name,
        "--profile",
        profile,
        "--plugins",
        ".",
        "--sha256",
        sha,
    ]);
}

fn denied_request(dir: &Path, profile: &str, cmd: &[&str], reason: &str) {
    let out = cli(dir)
        .args(cmd)
        .args(["--profile", profile, "--plugins", "."])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && err.contains(reason),
        "{cmd:?}: {err}"
    );
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn plugin_callbacks_resolve_across_files_without_a_prelude_import() {
    let work =
        Workspace(std::env::temp_dir().join(format!("kernel callbacks {}", std::process::id())));
    let dir = &work.0;
    fs::create_dir(dir).unwrap();
    fs::write(
        dir.join("rows.json"),
        r#"[{"id":"greeter","name":"greeter","disabled":true}]"#,
    )
    .unwrap();
    run(dir, &["profile", "named", "--file", "rows.json"]);
    fs::write(dir.join("plugin.rs"), r#"
use plugin_sdk::{event, service, plugin, Call, Ctx, Result, StartResult};
mod callbacks;
#[event("named/hello")]
pub struct Hello;
#[event(topic = "named/hello", version = "1.0", dispatch = "emit", payload = (), wire)]
pub struct LegacyHello;
#[event(topic = "named/format", version = "1.0", dispatch = "serial", payload = String, result = String, wire)]
pub struct Format;
#[service("greeter")]
pub trait Greeter {
    async fn greet(&self, ctx: &Ctx<'_, Call>, name: String) -> Result<String>;
}
#[service(key = "greeter", version = "1.0", wire)]
pub trait LegacyGreeter {
    async fn greet(&self, ctx: &Ctx<'_, Call>, name: String) -> Result<String>;
}
#[plugin(name = "greeter", provide(LegacyGreeterService), hook_phase(Format, "before"))]
mod greeter {
    use super::*;
    struct Greeting;
    fn apply(ctx: _) {
        ctx.provide(GreeterService, Greeting)?;
        ctx.plugin(callbacks::sync)?;
        ctx.plugin(callbacks::zero)?;
        ctx.inject([], callbacks::zero_async)?;
        ctx.defer(callbacks::zero);
        ctx.defer(callbacks::zero_async);
        ctx.plugin(callbacks::sync_config, 11i32)?;
        ctx.inject([], callbacks::child)?;
        ctx.inject([], callbacks::child_config, 12i32)?;
        ctx.defer(callbacks::closing);
        ctx.defer(callbacks::closed);
        ctx.once(Hello, callbacks::first, true)?;
        let old: fn(&()) -> StartResult = callbacks::always;
        ctx.on::<LegacyHello>(old)?;
        ctx.on(Hello, callbacks::zero)?;
        ctx.on::<Format>(callbacks::boxed)?;
        ctx.on(Format, callbacks::boxed)?;
        ctx.on(Format, callbacks::format)?;
    }
    impl Greeter for Greeting {
        async fn greet(&self, ctx: &Ctx<'_, Call>, name: String) -> Result<String> {
            ctx.emit(Hello)?;
            let greeting = ctx.serial(Format, name).await?.unwrap();
            ctx.inject([], callbacks::child).await?;
            Ok(greeting)
        }
    }
}
"#).unwrap();
    fs::write(
        dir.join("callbacks.rs"),
        r#"
use plugin_sdk::{Call, Cleanup, Ctx, Setup, Result, ServiceFuture, StartResult};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
static COUNT: AtomicUsize = AtomicUsize::new(0);
pub fn sync(_: &mut Ctx<'_, Setup>) -> StartResult { Ok(()) }
pub fn sync_config(_: &mut Ctx<'_, Setup>, n: &i32) -> StartResult {
    assert_eq!(*n, 11);
    Ok(())
}
pub async fn child(_: Ctx<'_, Setup>) -> StartResult { Ok(()) }
pub async fn child_config(_: Ctx<'_, Setup>, n: std::sync::Arc<i32>) -> StartResult {
    assert_eq!(*n, 12);
    Ok(())
}
pub fn closing(_: &Ctx<'_, Cleanup>) -> StartResult {
    std::fs::write("closing", "").map_err(|e| e.to_string())
}
pub async fn closed(_: Ctx<'_, Cleanup>) -> StartResult {
    std::fs::write("closed", "").map_err(|e| e.to_string())
}
pub fn first(_: &Ctx<'_, Call>, _: &()) -> StartResult {
    COUNT.fetch_add(10, Relaxed);
    Ok(())
}
pub fn always(_: &()) -> StartResult {
    COUNT.fetch_add(1, Relaxed);
    Ok(())
}
pub fn zero() -> StartResult { Ok(()) }
pub async fn zero_async() -> StartResult { Ok(()) }
pub fn boxed(_: &String) -> ServiceFuture<'_, Result<Option<String>>> {
    Box::pin(async {
        COUNT.fetch_add(1, Relaxed);
        Ok(None)
    })
}
pub async fn format(_: &Ctx<'_, Call>, name: &String) -> Result<Option<String>> {
    std::future::ready(()).await;
    Ok(Some(format!("{name} {}", COUNT.load(Relaxed))))
}
"#,
    )
    .unwrap();

    install_source(dir, "named", "greeter", &dir.join("plugin.rs"));
    let metadata: Value =
        serde_json::from_slice(&fs::read(dir.join("dist/greeter/plugin.json")).unwrap()).unwrap();
    // kernel build must expand both spellings through the image SDK. Each
    // legacy declaration and its shorthand must describe the same contract.
    assert_eq!(
        metadata["contracts"]["provide"],
        serde_json::json!([{"key":"greeter","version":"1.0","methods":["greet"]}])
    );
    assert_eq!(
        metadata["observes"],
        serde_json::json!([{"topic":"named/hello","version":"1.0"}])
    );
    assert_eq!(
        metadata["hooks"],
        serde_json::json!([{"hook":"named/format","version":"1.0","phase":"before"}])
    );
    let mut host = start_with(prepared_kernel(), dir, "named");
    let request = |cmd: &[&str]| run(dir, &[cmd, &["--profile", "named"]].concat());
    request(&["load", "greeter"]);
    let greet = |name| request(&["call", "greeter", "greet", name])["result"].clone();
    // One once-only listener (+10), one sync and both pre-boxed listeners (+3).
    assert_eq!(greet(r#""Ada""#), "Ada 13");
    assert_eq!(greet(r#""Eve""#), "Eve 16");
    request(&["remove", "greeter"]);
    request(&["stop"]);
    assert!(host.0.wait().unwrap().success());
    assert!(dir.join("closing").is_file() && dir.join("closed").is_file());
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn handbook_recall_hook_tracks_memory_without_restarting_the_reader() {
    use serde_json::json;

    const PROFILE: &str = "memory";
    let work =
        Workspace(std::env::temp_dir().join(format!("kernel recall {}", std::process::id())));
    let dir = &work.0;
    fs::create_dir(dir).unwrap();
    let rows = json!([
        {"id":"memory","name":"memory","disabled":true},
        {"id":"reader","name":"reader","disabled":true}
    ]);
    fs::write(dir.join("rows.json"), rows.to_string()).unwrap();
    run(dir, &["profile", PROFILE, "--file", "rows.json"]);
    let basic = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sdk/interop/basic");
    install_source(dir, PROFILE, "memory", &basic.join("memory.rs"));
    install_source(dir, PROFILE, "scoped-reader", &basic.join("recall.rs"));
    let approval: Value =
        serde_json::from_slice(&fs::read(dir.join("scoped-reader.approved.json")).unwrap())
            .unwrap();
    assert_eq!(approval["description"]["inject"], json!([]));
    assert_eq!(approval["description"]["optional"], json!([]));

    let mut host = start_with(prepared_kernel(), dir, PROFILE);
    let request = |cmd: &[&str]| run(dir, &[cmd, &["--profile", PROFILE]].concat());
    request(&["load", "scoped-reader"]);
    let reader = || {
        let status = request(&["status"]);
        status["mapped"]
            .as_array()
            .unwrap()
            .iter()
            .find(|image| image["id"] == "reader")
            .unwrap()["serial"]
            .as_u64()
            .unwrap()
    };
    let original = reader();
    let read = || request(&["call", "reader", "run", r#""project""#])["result"].clone();
    assert_eq!(read(), "basic");
    for (command, expected) in [("load", "AIOS"), ("remove", "basic"), ("load", "AIOS")] {
        request(&[command, "memory"]);
        assert_eq!(read(), expected);
        assert_eq!(reader(), original);
    }
    request(&["stop"]);
    assert!(host.0.wait().unwrap().success());
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn a_service_name_from_config_resolves_in_call_without_an_ambient_startup_grant() {
    use serde_json::json;

    const PROFILE: &str = "lookup";
    let work =
        Workspace(std::env::temp_dir().join(format!("kernel lookup {}", std::process::id())));
    let dir = &work.0;
    fs::create_dir(dir).unwrap();
    let mut rows = json!([
        {"id":"memory","name":"memory"},
        {"id":"relay","name":"relay","disabled":true,"config":{"key":"memory"}}
    ]);
    let profile = |rows: &Value| {
        fs::write(dir.join("rows.json"), rows.to_string()).unwrap();
        run(dir, &["profile", PROFILE, "--file", "rows.json"]);
    };
    profile(&rows);
    let basic = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sdk/interop/basic");
    install_source(dir, PROFILE, "memory", &basic.join("memory.rs"));
    let source = dir.join("relay.rs");
    fs::write(
        &source,
        r#"
        use plugin_sdk::{Value, prelude::*};
        #[config]
        struct Settings { key: String }
        #[service("relay")]
        pub trait Relay {
            async fn read(&self, ctx: &Ctx<'_, Call>) -> Result<Value>;
        }
        impl Relay for Settings {
            async fn read(&self, ctx: &Ctx<'_, Call>) -> Result<Value> {
                let Some(service) = ctx.get(&self.key)? else { return Ok(Value::Null) };
                service.call("search", plugin_sdk::json!("project")).await
            }
        }
        #[plugin]
        fn apply(ctx: _, config: Settings) {
            if ctx.get(&config.key)?.is_some() {
                return Err("unexpected discovery in apply".into());
            }
            ctx.provide(RelayService, config)?;
        }
    "#,
    )
    .unwrap();
    install_source(dir, PROFILE, "relay", &source);
    let mut host = start_with(prepared_kernel(), dir, PROFILE);
    let request = |cmd: &[&str]| run(dir, &[cmd, &["--profile", PROFILE]].concat());
    let read = || request(&["call", "relay", "read", "null"])["result"].clone();
    let expected = request(&["call", "memory", "search", r#""project""#])["result"].clone();
    assert!(expected.is_string());
    request(&["load", "relay"]);
    assert_eq!(read(), expected);
    request(&["remove", "memory"]);
    assert_eq!(read(), Value::Null);
    request(&["load", "memory"]);
    assert_eq!(read(), expected);

    request(&["remove", "relay"]);
    rows[1]["discover"] = json!([]);
    profile(&rows);
    request(&["load", "relay"]);
    assert_eq!(read(), Value::Null);
    request(&["stop"]);
    assert!(host.0.wait().unwrap().success());
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn startup_uses_approved_clients_and_rejects_an_incompatible_replacement() {
    use serde_json::json;

    const PROFILE: &str = "startup";
    let work =
        Workspace(std::env::temp_dir().join(format!("kernel startup {}", std::process::id())));
    let dir = &work.0;
    fs::create_dir(dir).unwrap();
    let profile = |grants: &[&str]| {
        let rows = json!([
            {"id":"memory","name":"memory"},
            {"id":"preview","name":"preview","disabled":true,"discover":grants}
        ]);
        fs::write(dir.join("rows.json"), rows.to_string()).unwrap();
        run(dir, &["profile", PROFILE, "--file", "rows.json"]);
    };
    profile(&[]);
    let sources = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sdk/interop");
    install_source(dir, PROFILE, "memory", &sources.join("basic/memory.rs"));
    let caller = sources.join("tests/optional_init.rs");
    install_source(dir, PROFILE, "preview", &caller);
    let record: Value =
        serde_json::from_slice(&fs::read(dir.join("preview.approved.json")).unwrap()).unwrap();
    assert_eq!(record["description"]["optional"], json!([]));
    assert_eq!(record["description"]["inject"], json!([]));

    // The provider is already ready. The caller reads it once in async
    // apply using both the typed marker and the name, then caches the reply.
    let mut host = start_with(prepared_kernel(), dir, PROFILE);
    let request = |cmd: &[&str]| run(dir, &[cmd, &["--profile", PROFILE]].concat());
    let read = || request(&["call", "preview", "read", "null"])["result"].clone();
    request(&["load", "preview"]);
    assert_eq!(read(), "absent");
    request(&["remove", "preview"]);
    profile(&["memory"]);
    request(&["manifest", "preview"]);
    request(&["load", "preview"]);
    assert_eq!(read(), "AIOS");

    // The exported service is unchanged. Only the client's version changed.
    let changed = dir.join("changed.rs");
    let source = fs::read_to_string(caller).unwrap();
    let v2 = source.replacen(
        r#"key = "memory", version = "1.0""#,
        r#"key = "memory", version = "2.0""#,
        1,
    );
    assert_ne!(v2, source);
    fs::write(&changed, v2).unwrap();
    install_source(dir, PROFILE, "preview", &changed);
    denied_request(
        dir,
        PROFILE,
        &["manifest", "preview"],
        "incompatible incremental service contract",
    );
    denied_request(
        dir,
        PROFILE,
        &["load", "preview"],
        "compiled service bindings changed",
    );
    assert_eq!(read(), "AIOS");
    request(&["stop"]);
    assert!(host.0.wait().unwrap().success());
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn legacy_discovery_stays_closed_until_an_explicit_grant_is_applied() {
    use serde_json::json;
    const PROFILE: &str = "legacy";
    let work = Workspace(
        std::env::temp_dir().join(format!("kernel legacy grants {}", std::process::id())),
    );
    let dir = &work.0;
    fs::create_dir(dir).unwrap();
    let profile = |grants: Option<Value>| {
        let mut rows = json!([{"id":"echo","name":"echo"}, {"id":"browser","name":"browser"}]);
        if let Some(grants) = grants {
            rows[1]["discover"] = grants;
        }
        fs::write(dir.join("rows.json"), rows.to_string()).unwrap();
        run(dir, &["profile", PROFILE, "--file", "rows.json"]);
    };
    profile(None);
    let basic = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sdk/interop/basic");
    // Use one caller and one image for both lookup forms. A legacy grant
    // must still admit the named call without creating a typed import.
    fs::copy(basic.join("api.rs"), dir.join("api.rs")).unwrap();
    fs::write(
        dir.join("browser.rs"),
        r#"
        mod api;
        use plugin_sdk::{prelude::*, Value};
        #[service(key = "demo.browser", version = "1.0", wire)]
        pub trait Browser {
            async fn probe(&self, ctx: &Ctx<'_, Call>, typed: bool) -> Result<Value>;
        }
        struct Client;
        impl Browser for Client {
            async fn probe(&self, ctx: &Ctx<'_, Call>, typed: bool) -> Result<Value> {
                if typed {
                    let echo = ctx.get(api::EchoService)?.ok_or("service unavailable")?;
                    return echo.send("seen".into()).await.map(Value::String);
                }
                let echo = ctx.get("example.echo")?.ok_or("service unavailable")?;
                echo.call("send", Value::String("seen".into())).await
            }
        }
        #[plugin(name = "browser", provide(BrowserService))]
        pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
            ctx.provide::<BrowserService>(Client)
        }
    "#,
    )
    .unwrap();
    for (name, source) in [
        ("echo", basic.join("echo.rs")),
        ("browser", dir.join("browser.rs")),
    ] {
        install_source(dir, PROFILE, name, &source);
    }
    let path = dir.join("browser.approved.json");
    let approval: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let legacy = json!({
        "description": approval["description"],
        "digest": approval["digest"],
        "shared": approval["shared"],
    });
    fs::write(&path, legacy.to_string()).unwrap();
    let mut host = start_with(prepared_kernel(), dir, PROFILE);
    let request = |cmd: &[&str]| run(dir, &[cmd, &["--profile", PROFILE]].concat());
    let invoke = ["call", "demo.browser", "probe", "false"];
    let typed = ["call", "demo.browser", "probe", "true"];
    let denied = |cmd: &[&str], reason: &str| denied_request(dir, PROFILE, cmd, reason);
    denied(&invoke, "service unavailable");
    denied(&typed, "service unavailable");
    for grants in [Some(json!([])), None] {
        profile(grants);
        assert_eq!(request(&["load", "browser"])["replaced"], false);
        denied(&invoke, "service unavailable");
    }
    // Recording metadata for the same image changes no import when the
    // only grant matches an export, even with an unrelated client type.
    profile(Some(json!(["demo.browser"])));
    request(&["remove", "browser"]);
    request(&["load", "browser"]);
    fs::write(&path, approval.to_string()).unwrap();
    assert_eq!(request(&["load", "browser"])["replaced"], false);
    denied(&typed, "service unavailable");
    let mut changed = approval.clone();
    changed["config"] = json!("updated");
    fs::write(&path, changed.to_string()).unwrap();
    assert_eq!(request(&["load", "browser"])["replaced"], true);
    denied(&typed, "service unavailable");
    fs::write(&path, legacy.to_string()).unwrap();
    profile(Some(json!(["example.echo"])));
    request(&["remove", "browser"]);
    request(&["load", "browser"]);
    assert_eq!(request(&invoke)["result"], "seen");
    denied(&typed, "service unavailable");
    fs::write(&path, approval.to_string()).unwrap();
    denied(&["load", "browser"], "compiled service bindings changed");
    assert_eq!(request(&invoke)["result"], "seen");
    denied(&typed, "service unavailable");
    // Forged metadata cannot suppress the check on the actual replacement.
    changed["contracts"] = json!([]);
    fs::write(&path, changed.to_string()).unwrap();
    denied(&["load", "browser"], "compiled service bindings changed");
    assert_eq!(request(&invoke)["result"], "seen");
    denied(&typed, "service unavailable");
    request(&["remove", "browser"]);
    fs::write(&path, legacy.to_string()).unwrap();
    profile(None);
    request(&["load", "browser"]);
    // A new approval under the same omitted setting enables scoped lookup.
    // Neither granting nor revoking access may silently alter a live caller.
    assert!(
        approval["contracts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["key"] == "example.echo")
    );
    fs::write(&path, approval.to_string()).unwrap();
    denied(&["load", "browser"], "discovery grants changed");
    denied(&invoke, "service unavailable");
    request(&["remove", "browser"]);
    request(&["load", "browser"]);
    assert_eq!(request(&invoke)["result"], "seen");
    assert_eq!(request(&typed)["result"], "seen");
    profile(Some(json!([])));
    denied(&["load", "browser"], "discovery grants changed");
    assert_eq!(request(&invoke)["result"], "seen");
    assert_eq!(request(&typed)["result"], "seen");
    request(&["remove", "browser"]);
    request(&["load", "browser"]);
    denied(&invoke, "service unavailable");
    denied(&typed, "service unavailable");
    profile(Some(json!(["example.echo", "other.*"])));
    denied(&["load", "browser"], "discovery grants changed");
    denied(&invoke, "service unavailable");
    request(&["remove", "browser"]);
    request(&["load", "browser"]);
    for grants in [
        json!(["other.*", "example.echo"]),
        json!(["example.echo", "other.*", "example.echo"]),
    ] {
        profile(Some(grants));
        assert_eq!(request(&["load", "browser"])["replaced"], false);
    }
    profile(Some(json!(["other.*"])));
    denied(&["load", "browser"], "discovery grants changed");
    assert_eq!(request(&invoke)["result"], "seen");
    assert_eq!(request(&typed)["result"], "seen");
    request(&["stop"]);
    assert!(host.0.wait().unwrap().success());
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn root_config_reload_distinguishes_types_with_identical_legacy_text() {
    use serde_json::json;
    const PROFILE: &str = "typed";
    let work =
        Workspace(std::env::temp_dir().join(format!("kernel reload {}", std::process::id())));
    let dir = &work.0;
    fs::create_dir(dir).unwrap();
    fs::write(
        dir.join("settings.rs"),
        r#"
        use plugin_sdk::{Value, prelude::*};
        #[service(key = "settings", version = "1.0", wire)]
        pub trait Settings { async fn read(&self) -> Result<Value>; }
        struct Snapshot(Value);
        impl Settings for Snapshot {
            async fn read(&self) -> Result<Value> { Ok(self.0.clone()) }
        }
        #[plugin(name = "settings", provide(SettingsService))]
        pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
            let value = ctx.config_as::<Value>()?;
            if value.is_array() {
                return Err("settings reject arrays".into());
            }
            let text = Value::String(ctx.config_text());
            ctx.provide::<SettingsService>(Snapshot(Value::Array(vec![value, text])))
        }
    "#,
    )
    .unwrap();
    let package = |args: &[&str]| {
        let output = prepared_kernel()
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let read = |path: &str| -> Value {
        serde_json::from_slice(&fs::read(dir.join(path)).unwrap()).unwrap()
    };
    let profile = |value: Option<Value>| {
        let mut row = json!({"name": "settings", "id": "settings"});
        if let Some(config) = value {
            row["config"] = config;
        }
        fs::write(dir.join("input.json"), json!([row]).to_string()).unwrap();
        run(dir, &["profile", PROFILE, "--file", "input.json"]);
    };
    // Build and approve exactly once. Only the profile changes after startup.
    profile(Some(json!("123")));
    package(&["build", "settings", "--src", "settings.rs"]);
    let manifest = read("dist/settings/plugin.json");
    let digest = manifest["dylib"]["sha256"].as_str().unwrap();
    package(&[
        "install",
        "settings",
        "--sha256",
        digest,
        "--plugins",
        ".",
        "--profile",
        PROFILE,
    ]);
    let record = "settings.approved.json";
    let mut approval = read(record);
    let fallback = r#"{"fallback":true}"#;
    approval["config"] = json!(fallback);
    fs::write(dir.join(record), approval.to_string()).unwrap();
    let mut host = start_with(prepared_kernel(), dir, PROFILE);
    let snapshot = |typed: Value, text: &str| {
        let status = run(dir, &["status", "--profile", PROFILE]);
        assert_eq!(status["pid"], host.0.id());
        assert_eq!(status["selected"], json!({"settings":"settings"}));
        // This singleton has no in-flight calls. After load returns, verify
        // retirement before treating a mapping's serial as the current one.
        let [current] = status["mapped"].as_array().unwrap().as_slice() else {
            panic!("expected exactly one live settings image: {status}");
        };
        assert_eq!(current["id"], "settings");
        assert_eq!(current.get("quarantine"), Some(&Value::Null));
        assert_eq!(
            run(
                dir,
                &["call", "settings", "read", "null", "--profile", PROFILE]
            )["result"],
            json!([typed, text])
        );
        current["serial"].as_u64().unwrap()
    };
    let mut serial = snapshot(json!("123"), "123");
    for (input, typed, text) in [
        (Some(json!(123)), json!(123), "123"),
        (Some(json!("")), json!(""), ""),
        (Some(Value::Null), Value::Null, fallback),
        (None, json!({"fallback": true}), fallback),
    ] {
        profile(input);
        assert_eq!(
            run(dir, &["load", "settings", "--profile", PROFILE])["replaced"],
            true
        );
        let next = snapshot(typed, text);
        assert_ne!(serial, next);
        serial = next;
    }
    // A candidate that fails during apply must leave the previous image
    // callable. Restoring its configuration must then be a no-op.
    profile(Some(json!([])));
    let rejected = cli(dir)
        .args(["load", "settings", "--profile", PROFILE, "--plugins"])
        .arg(dir)
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    let error = String::from_utf8_lossy(&rejected.stderr);
    assert!(error.contains("settings reject arrays"), "{error}");
    assert_eq!(serial, snapshot(json!({"fallback": true}), fallback));
    profile(None);
    assert_eq!(
        run(dir, &["load", "settings", "--profile", PROFILE])["replaced"],
        false
    );
    assert_eq!(serial, snapshot(json!({"fallback": true}), fallback));
    run(dir, &["stop", "--profile", PROFILE]);
    assert!(host.0.wait().unwrap().success());
}

#[tokio::test]
async fn preview_does_not_reserve_service_names() -> plugin_host::Result<()> {
    use plugin_host::{Host, PluginSource, ServiceDescription};
    use serde_json::json;
    let work = Workspace(std::env::temp_dir().join(format!("preview {}", std::process::id())));
    let profile = work.0.join("profiles/lab");
    fs::create_dir_all(&profile)?;
    fs::write(
        profile.join("profile.json"),
        r#"[{"id":"parent","name":"parent","disabled":true},{"id":"reader","name":"reader","discover":["demo.*"],"owner":"parent","disabled":true}]"#,
    )?;
    // SAFETY: only this test writes the directory. The disabled parent
    // lets the final load register a contract without executing any image.
    let source = unsafe { PluginSource::trusted(&work.0, "lab")? };
    let mut host = Host::start(Some(source)).await?;
    let spec = json!({"name":"reader","inject":[],"optional":[],"provide":[]});
    let record = work.0.join("reader.approved.json");
    let shape = |n| ServiceDescription {
        affinity: Default::default(),
        key: format!("demo.item{n}"),
        version: "1.0".into(),
        methods: [("read".into(), 0)].into(),
        signatures: [("read".into(), "read()".into())].into(),
    };
    let write = |spec: &Value, compiled: &[ServiceDescription]| {
        fs::write(
            &record,
            json!({"description":spec,"contracts":compiled,
            "digest":"00".repeat(32),"shared":false})
            .to_string(),
        )
    };
    let mut other = shape(0);
    other.version = "2.0".into();
    write(&spec, &[shape(0), other])?;
    assert!(
        host.command("manifest reader")
            .await
            .unwrap_err()
            .to_string()
            .contains("ambiguous service contract")
    );
    let expected = Host::package_manifest("reader", spec.clone())?;
    for start in [0, 512] {
        let compiled: Vec<_> = (start..start + 512).map(shape).collect();
        write(&spec, &compiled)?;
        assert_eq!(host.command("manifest reader").await?, expected);
        PluginSource::check_contracts(&work.0, "lab", &spec, &compiled)?;
        let mut declared = spec.clone();
        declared["optional"] = json!(compiled);
        write(&declared, &compiled)?;
        let manifest = host.command("manifest reader").await?;
        assert_eq!(
            manifest["contracts"]["inject"].as_array().unwrap().len(),
            compiled.len()
        );
    }
    let mut provider = spec;
    provider["provide"] = json!([shape(1024)]);
    write(&provider, &[shape(1024)])?;
    let public = host.command("manifest reader").await?;
    assert_eq!(public["provide"], "demo.item1024");
    assert!(!host.load("reader").await?.replaced);
    let mut incompatible = shape(1024);
    incompatible.version = "2.0".into();
    provider["provide"] = json!([incompatible]);
    write(&provider, &[incompatible])?;
    assert!(
        host.command("manifest reader")
            .await
            .unwrap_err()
            .to_string()
            .contains("incompatible incremental service contract")
    );
    host.shutdown().await
}

#[test]
fn invalid_profile_cannot_overwrite_the_active_config() {
    let work =
        Workspace(std::env::temp_dir().join(format!("kernel config {}", std::process::id())));
    fs::create_dir(&work.0).unwrap();
    let dir = work.0.as_path();
    fs::write(
        dir.join("ok.json"),
        r#"[{"name":"v1","id":"p","disabled":true}]"#,
    )
    .unwrap();
    fs::write(dir.join("bad.json"), r#"[{"name":"v2","id":"p","id":"q"}]"#).unwrap();
    let before = run(dir, &["profile", "app", "--file", "ok.json"]);
    let result = cli(dir)
        .args(["profile", "app", "--file", "bad.json", "--plugins"])
        .arg(dir)
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("duplicate JSON field"));
    assert_eq!(run(dir, &["profile", "app"]), before);
}

#[test]
fn preparing_a_runtime_excludes_package_operations() {
    let work =
        Workspace(std::env::temp_dir().join(format!("kernel-kit-lock-{}", std::process::id())));
    fs::create_dir(&work.0).unwrap();
    std::os::unix::fs::symlink(PROGRAM, work.0.join("kernel")).unwrap();
    let guard = fs::File::open(&work.0).unwrap();
    guard.try_lock().unwrap();
    for command in ["build", "dev", "check", "install"] {
        let mut child = cli(&work.0);
        child
            .env("PLUGIN_SDK_HOME", &work.0)
            .args([command, "demo"]);
        if matches!(command, "check" | "install") {
            child.arg("--sha256").arg("0".repeat(64));
        }
        let result = child.output().unwrap();
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success() && error.contains("is busy"),
            "{command}: {error}"
        );
    }
    assert!(!work.0.join("dist").exists());
    assert!(!work.0.join("plugins").exists());
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn compiler_metadata_only_gates_plugin_builds() {
    use std::os::unix::fs::symlink;

    let work = Workspace(std::env::temp_dir().join(format!("kernel-tools-{}", std::process::id())));
    let dir = &work.0;
    fs::create_dir(dir).unwrap();
    let kernel = prepared_kernel();
    let home = Path::new(kernel.get_program()).parent().unwrap();
    // Keep the installed kit untouched, including its compiler metadata.
    for entry in fs::read_dir(home).unwrap() {
        let entry = entry.unwrap();
        if entry.path().is_file() {
            symlink(entry.path(), dir.join(entry.file_name())).unwrap();
        }
    }
    let execute = |args: &[&str]| {
        prepared_kernel()
            .current_dir(dir)
            .env("PLUGIN_SDK_HOME", dir)
            .args(args)
            .output()
            .unwrap()
    };
    let original = execute(&["sdk-id"]);
    assert!(original.status.success());
    fs::create_dir(dir.join("metadata")).unwrap();
    fs::write(dir.join("demo.rs"), "").unwrap();
    let tools = ["libplugin_entry.so", "libplugin_author.rlib"];
    for name in tools {
        let path = Path::new("metadata").join(name);
        fs::copy(home.join(&path), dir.join(&path)).unwrap();
    }
    for name in tools {
        let path = Path::new("metadata").join(name);
        fs::write(dir.join(&path), "different compiler").unwrap();
        let result = execute(&["build", "demo", "--src", "demo.rs"]);
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success() && error.contains("plugin compiler does not match"),
            "{error}"
        );
        assert_eq!(execute(&["sdk-id"]).stdout, original.stdout);
        fs::copy(home.join(&path), dir.join(&path)).unwrap();
    }
    assert!(!dir.join("dist").exists());
    assert!(!dir.join("dev").exists());
}

#[test]
fn dev_rejects_duplicate_config_keys_before_compilation() {
    let result = cli(&std::env::temp_dir())
        .args([
            "dev",
            "greeter",
            "--src",
            "missing.rs",
            "--config",
            r#"{"options":{"a":1,"\u0061":2}}"#,
        ])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(!result.status.success());
    assert!(
        error.contains("--config") && error.contains("duplicate JSON field"),
        "{error}"
    );
}

#[test]
fn dev_is_an_explicit_control_target_only() {
    let work = Workspace(std::env::temp_dir().join(format!("dev targets {}", std::process::id())));
    fs::create_dir(&work.0).unwrap();
    for args in [
        &["stop", "--plugins", ".", "--dev"][..],
        &["services", "--dev", "--profile", "default"],
        &["status", "--dev", "--dev"],
        &["serve", "--dev"],
        &["profile", "default", "--dev"],
        &["install", "memory", "--dev", "--sha256", "abc"],
        &["dev", "reader", "--dev"],
    ] {
        let reply = cli(&work.0).args(args).output().unwrap();
        let error = String::from_utf8_lossy(&reply.stderr);
        assert!(
            !reply.status.success()
                && (error.contains("--dev") || error.contains("invalid arguments")),
            "{args:?}: {error}"
        );
    }
    // A missing dev session cannot redirect stop to the default host.
    let installed = work.0.join("plugins");
    let profile = installed.join("profiles/default");
    fs::create_dir_all(&profile).unwrap();
    fs::write(profile.join("profile.json"), "[]").unwrap();
    let mut host = start(&installed, "default");
    let stop = cli(&work.0)
        .env("PLUGIN_SDK_HOME", &work.0)
        .args(["stop", "--dev"])
        .output()
        .unwrap();
    assert!(!stop.status.success());
    assert_eq!(run(&installed, &["status"])["pid"], host.0.id());
    run(&installed, &["stop"]);
    assert!(host.0.wait().unwrap().success());
}

#[test]
fn missing_plugin_sources_report_the_path_and_option() {
    let work =
        Workspace(std::env::temp_dir().join(format!("kernel missing {}", std::process::id())));
    fs::create_dir(&work.0).unwrap();
    for command in ["build", "dev"] {
        let result = cli(&work.0)
            .args([command, "greeter", "--src", "missing.rs"])
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(!result.status.success());
        assert!(
            error.contains("missing.rs") && error.contains("--src FILE"),
            "{error}"
        );
    }
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn dev_stop_during_the_first_build_does_not_retry_after_shutdown() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../sdk/interop/basic/dev.rs")
        .canonicalize()
        .unwrap();
    let mut server = Resident(
        prepared_kernel()
            .args(["dev", "greeter", "--src"])
            .arg(source)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut output = BufReader::new(server.0.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    let header: Value = serde_json::from_str(&line).unwrap();
    let dir = Path::new(header["plugins"].as_str().unwrap());
    assert_eq!(run(dir, &["stop"])["state"], "stopped");
    let log = std::io::read_to_string(server.0.stderr.take().unwrap()).unwrap();
    assert!(server.0.wait().unwrap().success(), "{log}");
    assert!(!log.contains("waiting for changes"), "{log}");
    assert!(!dir.exists());
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and Cargo on PATH"]
fn dev_watches_two_plugins_and_keeps_the_reader_running_across_provider_edits() {
    use std::time::{Duration, Instant};
    let work = Workspace(std::env::temp_dir().join(format!("dev pair {}", std::process::id())));
    let dir = &work.0;
    let basic = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sdk/interop/basic");
    for (plugin, file) in [("reader", "recall.rs"), ("memory", "memory.rs")] {
        let src = dir.join("plugins").join(plugin).join("src");
        fs::create_dir_all(&src).unwrap();
        fs::copy(basic.join("memory_api.rs"), src.join("memory_api.rs")).unwrap();
        fs::copy(basic.join(file), src.join("lib.rs")).unwrap();
    }
    // Mix a standalone consumer and a Cargo provider. Edits to the latter
    // are entirely outside the plugin directory, in a transitive source file.
    let memory = dir.join("plugins/memory");
    fs::write(
        memory.join("Cargo.toml"),
        r#"[package]
name = "memory"
version = "0.1.0"
edition = "2024"
[dependencies]
labels = { path = "../../labels" }
"#,
    )
    .unwrap();
    let entry = memory.join("src/lib.rs");
    let code = fs::read_to_string(&entry).unwrap();
    fs::write(entry, code.replace(r#""AIOS""#, "labels::PROJECT")).unwrap();
    let labels = dir.join("labels");
    fs::create_dir_all(labels.join("src")).unwrap();
    fs::write(
        labels.join("Cargo.toml"),
        "[package]\nname='labels'\nversion='0.1.0'\nedition='2024'\n",
    )
    .unwrap();
    fs::write(
        labels.join("src/lib.rs"),
        "mod data; pub use data::PROJECT;",
    )
    .unwrap();
    let source = labels.join("src/data.rs");
    fs::write(&source, r#"pub const PROJECT: &str = "first";"#).unwrap();
    let errors = dir.join("errors.log");
    let mut server = Resident(
        prepared_kernel()
            .current_dir(dir)
            .env("CARGO_TARGET_DIR", dir.join("target"))
            .env("CARGO_NET_OFFLINE", "true")
            .args(["dev", "reader", "memory"])
            .stderr(fs::File::create(&errors).unwrap())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(server.0.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    let header: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(header["sources"].as_object().unwrap().len(), 2);
    let request = |args: &[&str]| {
        prepared_kernel()
            .current_dir(dir)
            .args(args)
            .arg("--dev")
            .output()
            .unwrap()
    };
    let reader_serial = || {
        let status: Value = serde_json::from_slice(&request(&["status"]).stdout).unwrap();
        assert_eq!(status["pid"], server.0.id());
        status["mapped"]
            .as_array()
            .unwrap()
            .iter()
            .find(|image| image["id"] == "reader")
            .unwrap()["serial"]
            .as_u64()
            .unwrap()
    };
    let wait = |expected: &str, message: &str| {
        let start = Instant::now();
        loop {
            let reply = request(&["call", "reader", "run", r#""project""#]);
            let log = fs::read_to_string(&errors).unwrap();
            if reply.status.success()
                && log.contains(message)
                && serde_json::from_slice::<Value>(&reply.stdout).unwrap()["result"] == expected
            {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(45), "{log} {reply:?}");
            std::thread::sleep(Duration::from_millis(150));
        }
    };
    wait("first", "");
    let original = reader_serial();
    fs::write(&source, r#"compile_error!("bad provider");"#).unwrap();
    wait("first", "dev memory:");
    // A failed dependency must surface its diagnostic as well as the
    // plugin name, while the previous generation is still answering.
    let log = fs::read_to_string(&errors).unwrap();
    assert!(log.contains("bad provider"), "{log}");
    fs::write(&source, r#"pub const PROJECT: &str = "updated";"#).unwrap();
    wait("updated", "");
    assert!(request(&["remove", "memory"]).status.success());
    wait("basic", "");
    assert!(request(&["load", "memory"]).status.success());
    wait("updated", "");
    assert_eq!(reader_serial(), original);
    let elsewhere = prepared_kernel()
        .current_dir(dir.join("plugins"))
        .args(["status", "--dev"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&elsewhere.stderr).contains("no active dev session"));
    assert!(request(&["stop"]).status.success());
    assert!(server.0.wait().unwrap().success());
    assert!(!Path::new(header["plugins"].as_str().unwrap()).exists());
    assert!(!request(&["status"]).status.success());
}

/// Run against the actual prepared kernel, including the compiler and loader.
#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn dev_reloads_dependencies_and_recovers_without_losing_the_last_generation() {
    use std::time::{Duration, Instant};
    let work = Workspace(std::env::temp_dir().join(format!("kernel dev {}", std::process::id())));
    fs::create_dir(&work.0).unwrap();
    let source = work.0.join("main.rs");
    let parts = work.0.join("parts");
    fs::create_dir(&parts).unwrap();
    let body = parts.join("body.inc");
    let errors = work.0.join("errors.txt");
    let example = include_str!("../../sdk/interop/basic/dev.rs");
    fs::write(work.0.join("original.rs"), "mod parts;").unwrap();
    std::os::unix::fs::symlink("original.rs", &source).unwrap();
    fs::write(parts.join("mod.rs"), "include!(\"body.inc\");").unwrap();
    let example = example.lines().skip(1).collect::<Vec<_>>().join("\n");
    let primary = "ctx.provide(GreeterService, Greeting(prefix.to_owned()))?;";
    let backup = r#"ctx.provide_named(GreeterService, "backup", Greeting("Backup".into()))?;"#;
    assert!(example.contains(primary));
    let example = example.replace(primary, &format!("{backup}\n{primary}"));
    // A parse error can prevent rustc from writing dep-info on the first build.
    fs::write(&body, "pub fn unfinished(").unwrap();
    let launch = || {
        let mut cmd = prepared_kernel();
        cmd.args(["dev", "greeter", "--config", r#"{"prefix":"Hi"}"#, "--src"])
            .arg(&source)
            .stdout(Stdio::piped());
        cmd
    };
    // Missing rustc cannot be fixed by editing a source file. Read the first
    // line before waiting so a regression that starts the server cannot hang.
    let mut missing = Resident(
        launch()
            .env("PATH", &work.0)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut out = BufReader::new(missing.0.stdout.take().unwrap());
    assert!(out.fill_buf().unwrap().is_empty());
    assert!(!missing.0.wait().unwrap().success());
    let err = BufReader::new(missing.0.stderr.take().unwrap());
    assert!(err.lines().any(|line| line.unwrap().contains("rustc")));

    let mut server = Resident(
        launch()
            .stderr(fs::File::create(&errors).unwrap())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    let mut output = BufReader::new(server.0.stdout.take().unwrap());
    output.read_line(&mut line).unwrap();
    let header: Value = serde_json::from_str(&line).unwrap();
    let dir = Path::new(header["plugins"].as_str().unwrap());
    let profile = header["profile"].as_str().unwrap();
    let command = |args: &[&str]| {
        prepared_kernel()
            .args(args)
            .args(["--profile", profile])
            .arg("--plugins")
            .arg(dir)
            .output()
            .unwrap()
    };
    // The first status request needs no retry, even if the first build fails.
    let initial = command(&["status"]);
    assert!(initial.status.success(), "{initial:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&initial.stdout).unwrap()["pid"],
        server.0.id()
    );
    let wait = |expected: &str, error: &str| {
        let start = Instant::now();
        loop {
            let reply = command(&["call", "greeter", "greet", r#"" Ada ""#]);
            let log = fs::read_to_string(&errors).unwrap();
            if reply.status.success()
                && log.contains(error)
                && serde_json::from_slice::<Value>(&reply.stdout).unwrap()["result"] == expected
            {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(45),
                "{log} {:?}",
                reply
            );
            std::thread::sleep(Duration::from_millis(150));
        }
    };
    let start = Instant::now();
    while !fs::read_to_string(&errors)
        .unwrap()
        .contains("waiting for changes")
    {
        assert!(start.elapsed() < Duration::from_secs(45));
        std::thread::sleep(Duration::from_millis(100));
    }
    let resource = parts.join("greeting.txt");
    fs::write(
        &body,
        format!("const _: &str = include_str!(\"greeting.txt\");\n{example}"),
    )
    .unwrap();
    let start = Instant::now();
    loop {
        let log = fs::read_to_string(&errors).unwrap();
        if log.contains("greeting.txt") && log.matches("waiting for changes").count() >= 2 {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(45), "{log}");
        std::thread::sleep(Duration::from_millis(100));
    }
    // Creating only a missing resource must also recover the first build.
    fs::write(resource, "hello").unwrap();
    wait("Hi, Ada!", "unclosed delimiter");
    fs::write(&body, "compile_error!(\"broken edit\");").unwrap();
    wait("Hi, Ada!", "broken edit");
    fs::write(
        &body,
        example.replace(
            "let prefix =",
            "if config.is_object() { return Err(\"reject edit\".into()); } let prefix =",
        ),
    )
    .unwrap();
    wait("Hi, Ada!", "failed to start: reject edit");
    fs::write(
        &body,
        example
            .replace("#[plugin]", r#"#[plugin(name = "greeter-v2")]"#)
            .replace("{name}!", "{name}?"),
    )
    .unwrap();
    wait(
        "Hi, Ada!",
        concat!(
            r#"plugin ID changed from "greeter" to "greeter-v2". No instance was replaced. "#,
            r#"Restore "greeter" or restart kernel dev"#,
        ),
    );
    // Reordering inferred providers does not change the approved interface.
    let example = example.replace(
        &format!("{backup}\n{primary}"),
        &format!("{primary}\n{backup}"),
    );
    fs::write(&body, example.replace("{name}!", "{name}!!")).unwrap();
    wait("Hi, Ada!!", "");
    // The entry text is identical, but its sibling module has changed.
    let next = work.0.join("next");
    fs::create_dir(&next).unwrap();
    fs::write(next.join("entry.rs"), "mod parts;").unwrap();
    fs::write(next.join("parts.rs"), example.replace("{name}!", "{name}.")).unwrap();
    let link = work.0.join("next.rs");
    std::os::unix::fs::symlink("next/entry.rs", &link).unwrap();
    fs::rename(link, source).unwrap();
    wait("Hi, Ada.", "");
    assert!(command(&["stop"]).status.success());
    assert!(server.0.wait().unwrap().success());
    for line in output.lines() {
        let line = line.unwrap();
        assert!(serde_json::from_str::<Value>(&line).is_ok(), "{line}");
    }
    assert!(!dir.exists());
}
