//! Ordinary tests only need the CLI. The dynamic library suite also runs
//! the ignored tests with a prepared SDK and a compiler on PATH.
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

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn legacy_discovery_stays_closed_until_an_explicit_grant_is_applied() {
    use serde_json::json;
    const PROFILE: &str = "legacy";
    let work =
        Workspace(std::env::temp_dir().join(format!("kernel grants {}", std::process::id())));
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
    profile(None);
    for name in ["echo", "browser"] {
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../sdk/interop/basic")
            .join(format!("{name}.rs"));
        package(&["build", name, "--src", source.to_str().unwrap()]);
        let file = dir.join("dist").join(name).join("plugin.json");
        let doc: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        let sha = doc["dylib"]["sha256"].as_str().unwrap();
        package(&[
            "install",
            name,
            "--profile",
            PROFILE,
            "--plugins",
            ".",
            "--sha256",
            sha,
        ]);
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
    let invoke = [
        "call",
        "demo.browser",
        "invoke",
        r#"["example.echo","send","seen"]"#,
    ];
    let denied = |cmd: &[&str], reason: &str| {
        let out = cli(dir)
            .args(cmd)
            .args(["--profile", PROFILE, "--plugins", "."])
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && err.contains(reason),
            "{cmd:?}: {err}"
        );
    };
    denied(&invoke, "service unavailable");
    for grants in [Some(json!([])), None] {
        profile(grants);
        assert_eq!(request(&["load", "browser"])["replaced"], false);
        denied(&invoke, "service unavailable");
    }
    profile(Some(json!(["example.echo"])));
    denied(&["load", "browser"], "discovery grants changed");
    denied(&invoke, "service unavailable");
    request(&["remove", "browser"]);
    request(&["load", "browser"]);
    assert_eq!(request(&invoke)["result"], "seen");
    // Reinstalling the same image records its own export, but grants no
    // new typed imports. Keep the live browser and its existing callers.
    assert!(!approval["contracts"].as_array().unwrap().is_empty());
    fs::write(&path, approval.to_string()).unwrap();
    assert_eq!(request(&["load", "browser"])["replaced"], false);
    assert_eq!(request(&invoke)["result"], "seen");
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
