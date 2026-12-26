//! Exercise the shipped program from ordinary Cargo tests, without a shell,
//! external scripts, a compiler on PATH or any installed business plugins.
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

fn start(dir: &Path, profile: &str) -> Resident {
    let mut server = Resident(
        cli(dir)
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

/// Run against the actual prepared kernel, including the compiler and loader.
#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn dev_reloads_dependencies_and_recovers_without_losing_the_last_generation() {
    use std::time::{Duration, Instant};
    let home = PathBuf::from(std::env::var_os("PLUGIN_SDK_HOME").unwrap());
    let kernel = home.join("kernel");
    let work = Workspace(std::env::temp_dir().join(format!("kernel dev {}", std::process::id())));
    fs::create_dir(&work.0).unwrap();
    let source = work.0.join("main.rs");
    let parts = work.0.join("parts");
    fs::create_dir(&parts).unwrap();
    let body = parts.join("body.rs");
    let errors = work.0.join("errors.log");
    let example = include_str!("../../sdk/interop/basic/dev.rs");
    fs::write(&source, "mod parts;").unwrap();
    fs::write(parts.join("mod.rs"), "include!(\"body.rs\");").unwrap();
    let example = example.lines().skip(1).collect::<Vec<_>>().join("\n");
    // A parse error can prevent rustc from writing dep-info on the first build.
    fs::write(&body, "pub fn unfinished(").unwrap();
    let mut server = Resident(
        Command::new(&kernel)
            .args(["dev", "greeter", "--config", r#"{"prefix":"Hi"}"#, "--src"])
            .arg(&source)
            .stderr(fs::File::create(&errors).unwrap())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    let mut output = BufReader::new(server.0.stdout.take().unwrap());
    output.read_line(&mut line).unwrap();
    let header: Value = serde_json::from_str(&line).unwrap();
    let dir = Path::new(header["plugins"].as_str().unwrap());
    let command = |args: &[&str]| {
        Command::new(&kernel)
            .args(args)
            .arg("--plugins")
            .arg(dir)
            .output()
            .unwrap()
    };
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
    fs::write(&body, example.replace("{name}!", "{name}!!")).unwrap();
    wait("Hi, Ada!!", "");
    assert!(command(&["stop"]).status.success());
    assert!(server.0.wait().unwrap().success());
    for line in output.lines() {
        let line = line.unwrap();
        assert!(serde_json::from_str::<Value>(&line).is_ok(), "{line}");
    }
    assert!(!dir.exists());
}
