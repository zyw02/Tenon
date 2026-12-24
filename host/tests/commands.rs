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
