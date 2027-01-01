//! Drive the public CLI from a standalone Cargo project. Deployment subprocesses
//! run without a compiler, a source checkout, a Python interpreter or a PATH.
#[path = "receipts.rs"]
mod receipts;

use super::*;
use serde_json::json;

#[path = "explain.rs"]
mod explain;
#[path = "policy.rs"]
mod policy;

fn response(cmd: &mut Command, args: &[&str], success: bool) -> Value {
    let out = cmd.args(args).arg("--json").output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{args:?}: {e}: {} {err}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    assert_eq!(out.status.success(), success, "{args:?}: {doc} {err}");
    assert_eq!(doc["ok"], success);
    assert_eq!(doc["command"], args[0]);
    assert!(doc["diagnostics"].is_array());
    if !success {
        assert!(doc["error"]["code"].is_string());
        assert!(doc["error"]["message"].is_string());
    }
    doc
}

#[test]
fn standalone_scaffold_uses_an_explicit_root_and_never_replaces_it() {
    let root =
        Workspace(std::env::temp_dir().join(format!("external project {}", std::process::id())));
    fs::create_dir(&root.0).unwrap();
    let args = ["new", "widget", "--dir", "team/plugin"];
    let created = response(&mut cli(&root.0), &args, true);
    assert_eq!(created["result"]["directory"], "team/plugin");
    let dir = root.0.join("team/plugin");
    assert!(dir.join(".sdk/build.rs").is_file());
    assert!(!root.0.join("plugins").exists());
    assert!(!dir.join(".git").exists());
    fs::write(dir.join("src/lib.rs"), "local edits").unwrap();
    response(&mut cli(&root.0), &args, false);
    assert_eq!(
        fs::read_to_string(dir.join("src/lib.rs")).unwrap(),
        "local edits"
    );
    fs::create_dir(root.0.join("empty")).unwrap();
    response(
        &mut cli(&root.0),
        &["new", "widget", "--dir", "empty"],
        false,
    );
    assert_eq!(fs::read_dir(root.0.join("empty")).unwrap().count(), 0);
    std::os::unix::fs::symlink("missing", root.0.join("dangling")).unwrap();
    response(
        &mut cli(&root.0),
        &["new", "widget", "--dir", "dangling"],
        false,
    );
    assert!(root.0.join("dangling").is_symlink());
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and Cargo on PATH"]
fn separate_workspace_updates_are_bound_to_the_reviewed_artifact_and_live_selection() {
    let work = Workspace(std::env::temp_dir().join(format!("updates {}", std::process::id())));
    let dir = &work.0;
    fs::create_dir(dir).unwrap();
    let build = |args: &[&str], ok| response(prepared_kernel().current_dir(dir), args, ok);
    let sdk = build(&["sdk-id"], true)["result"]["sdk_id"].clone();
    build(&["new", "widget", "--dir", "upstream"], true);
    let src = dir.join("upstream/src/lib.rs");
    let code = fs::read_to_string(&src).unwrap();
    let dist = dir.join("dist");
    let compile = |name: &str, revision: &str| {
        build(
            &[
                "build",
                name,
                "--src",
                "upstream/Cargo.toml",
                "--source-id",
                revision,
            ],
            true,
        )["result"]
            .clone()
    };
    let a = compile("widget-a", "revision-1");
    assert_eq!(a["source_id"], "revision-1");
    fs::write(&src, code.replace("Hello", "Greetings")).unwrap();
    let b = compile("widget-b", "revision-2");
    assert_ne!(a["sha256"], b["sha256"]);
    // A different approved build can reuse the same name in legacy installs.
    // Its source identity must not be attributed to an already running image.
    let alternate = build(
        &[
            "build",
            "widget-b",
            "--src",
            "upstream/Cargo.toml",
            "--source-id",
            "revision-alternate",
            "--dist",
            "alternate",
        ],
        true,
    )["result"]
        .clone();
    assert_ne!(alternate["sha256"], b["sha256"]);
    fs::write(&src, code.replace("fn greet", "fn hello")).unwrap();
    let incompatible = compile("widget-new-api", "revision-3");
    let broken = "pub fn broken() { let _: i32 = true; }";
    for input in ["upstream/Cargo.toml", "single.rs"] {
        fs::write(
            if input.starts_with("upstream") {
                src.clone()
            } else {
                dir.join(input)
            },
            broken,
        )
        .unwrap();
        let fail = build(&["build", "widget-b", "--src", input], false);
        assert_eq!(fail["error"]["code"], "compiler_error");
        assert!(
            fail["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["code"]["code"] == "E0308" && m["spans"][0]["line_start"] == 1),
            "{fail}"
        );
    }
    fs::rename(dir.join("upstream"), dir.join("offline")).unwrap();
    let exported = build(&["export-runtime", "deployment"], true);
    assert_eq!(exported["result"]["sdk_id"], sdk);
    build(&["export-runtime", "deployment"], false);
    let runtime = dir.join("deployment");
    for excluded in [
        "metadata",
        "standard",
        "profiles",
        "plugins/profiles",
        "src",
    ] {
        assert!(!runtime.join(excluded).exists());
    }
    assert!(
        fs::read_dir(runtime.join("plugins"))
            .unwrap()
            .next()
            .is_none()
    );
    let executable = runtime.join("kernel");
    let command = || {
        let mut cmd = Command::new(&executable);
        cmd.env_clear().env("PATH", "").current_dir(&runtime);
        cmd
    };
    let exec = |args: &[&str]| response(&mut command(), args, true)["result"].clone();
    let reject = |args: &[&str]| response(&mut command(), args, false)["error"].clone();
    assert_eq!(exec(&["sdk-id"])["sdk_id"], sdk);
    let profile = |disabled: bool| {
        fs::write(
            runtime.join("config"),
            json!([{"id":"widget","name":"widget-a","disabled":disabled,"discover":[]}])
                .to_string(),
        )
        .unwrap();
        exec(&["profile", "default", "--file", "config"]);
    };
    profile(false);
    let incoming = dist.to_str().unwrap();
    let install = |v: &Value| {
        let name = v["name"].as_str().unwrap();
        let sha = v["sha256"].as_str().unwrap();
        let checked = exec(&["check", name, "--dist", incoming, "--sha256", sha]);
        assert_eq!(checked["source_id"], v["source_id"]);
        exec(&[
            "install",
            name,
            "--dist",
            incoming,
            "--sha256",
            sha,
            "--no-clobber",
        ])
    };
    let manifest = dist.join("widget-b/plugin.json");
    let saved = fs::read(&manifest).unwrap();
    let mut edited: Value = serde_json::from_slice(&saved).unwrap();
    edited["dylib"]["sourceId"] = json!("revision-edited");
    fs::write(&manifest, edited.to_string()).unwrap();
    reject(&[
        "install",
        "widget-b",
        "--dist",
        incoming,
        "--sha256",
        b["sha256"].as_str().unwrap(),
    ]);
    fs::write(manifest, saved).unwrap();
    for version in [&a, &b, &incompatible] {
        assert_eq!(install(version)["installed"], true);
    }
    reject(&[
        "install",
        "widget-b",
        "--dist",
        incoming,
        "--sha256",
        b["sha256"].as_str().unwrap(),
        "--no-clobber",
    ]);
    let plugins = runtime.join("plugins");
    let start = || start_with(command(), &plugins, "default");
    let mut host = start();
    let inspect = || exec(&["inspect", "widget"]);
    let call = || exec(&["call", "widget", "greet", r#""Ada""#])["result"].clone();
    let plan = |name: &str| exec(&["plan", name]);
    let load =
        |name: &str, p: &Value| exec(&["load", name, "--if-plan", p["token"].as_str().unwrap()]);
    let stale = |name: &str, p: &Value| {
        assert_eq!(
            reject(&["load", name, "--if-plan", p["token"].as_str().unwrap()])["code"],
            "stale_plan"
        )
    };
    assert_eq!(call(), "Hello, Ada!");
    assert_eq!(inspect()["versions"].as_array().unwrap().len(), 3);
    assert_eq!(inspect()["current"]["source_id"], "revision-1");
    reject(&["plan", "widget-new-api"]);
    let before = plan("widget-b");
    assert_eq!(before["current"]["sha256"], a["sha256"]);
    assert_eq!(before["candidate"]["sha256"], b["sha256"]);
    assert_eq!(before["action"], "replace");
    assert_eq!(call(), "Hello, Ada!");
    stale("widget-a", &before);
    let widget = plugins.join("widget-b.so");
    let original = fs::read(&widget).unwrap();
    fs::write(&widget, b"truncated").unwrap();
    reject(&["plan", "widget-b"]);
    reject(&[
        "load",
        "widget-b",
        "--if-plan",
        before["token"].as_str().unwrap(),
    ]);
    assert_eq!(call(), "Hello, Ada!");
    fs::write(widget, original).unwrap();
    profile(true);
    stale("widget-b", &before);
    // Revocation applies to future loads. An operator must still be able to
    // identify an already selected image while preparing to withdraw it.
    fs::write(runtime.join("config"), "[]").unwrap();
    exec(&["profile", "default", "--file", "config"]);
    assert_eq!(inspect()["current"]["sha256"], a["sha256"]);
    assert!(inspect()["startup"].is_null());
    reject(&["inspect", "unknown"]);
    reject(&["plan", "widget-b"]);
    stale("widget-b", &before);
    profile(false);
    let race = plan("widget-b");
    let child = command()
        .args([
            "load",
            "widget-b",
            "--if-plan",
            race["token"].as_str().unwrap(),
            "--json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let other = command()
        .args([
            "load",
            "widget-b",
            "--if-plan",
            race["token"].as_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    let first = child.wait_with_output().unwrap();
    assert_ne!(first.status.success(), other.status.success());
    for result in [first, other] {
        let report: Value = serde_json::from_slice(&result.stdout).unwrap();
        if result.status.success() {
            assert_eq!(report["result"]["current"]["sha256"], b["sha256"]);
        } else {
            assert_eq!(report["error"]["code"], "stale_plan");
        }
    }
    assert_eq!(call(), "Greetings, Ada!");
    assert_eq!(inspect()["startup"], "widget-a");
    let same = plan("widget-b");
    assert_eq!(same["action"], "unchanged");
    assert_eq!(load("widget-b", &same)["replaced"], false);
    assert_eq!(plan("widget-b")["token"], same["token"]);
    exec(&[
        "install",
        "widget-b",
        "--dist",
        dir.join("alternate").to_str().unwrap(),
        "--sha256",
        alternate["sha256"].as_str().unwrap(),
    ]);
    stale("widget-b", &same);
    let changed = plan("widget-b");
    assert_eq!(inspect()["current"]["source_id"], "revision-2");
    assert_eq!(changed["candidate"]["source_id"], "revision-alternate");
    assert_eq!(changed["action"], "replace");
    let back = plan("widget-a");
    load("widget-a", &back);
    assert_eq!(call(), "Hello, Ada!");
    stale("widget-b", &race); // A -> B -> A must not resurrect old plans.
    let reload = plan("widget-b");
    exec(&["remove", "widget"]);
    assert!(inspect()["current"].is_null());
    stale("widget-b", &reload);
    let unloaded = plan("widget-a");
    assert_eq!(unloaded["action"], "load");
    load("widget-a", &unloaded);
    let prior_boot = plan("widget-b");
    exec(&["stop"]);
    assert!(host.0.wait().unwrap().success());
    let mut host = start();
    stale("widget-b", &prior_boot);
    assert_eq!(call(), "Hello, Ada!");
    // The legacy unconditional command also invalidates outstanding plans.
    let before_legacy = plan("widget-a");
    exec(&["load", "widget-b"]);
    stale("widget-a", &before_legacy);
    assert_eq!(call(), "Greetings, Ada!");
    let status = exec(&["status"]);
    assert_eq!(status["mapped"].as_array().unwrap().len(), 1);
    assert_eq!(status["unmapped"], 1);
    exec(&["stop"]);
    assert!(host.0.wait().unwrap().success());
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn guarded_load_distinguishes_startup_rejection_from_failed_retirement() {
    let work = Workspace(std::env::temp_dir().join(format!("retiring {}", std::process::id())));
    let dir = &work.0;
    fs::create_dir(dir).unwrap();
    let exec = |args: &[&str], ok| {
        let mut cli = args.to_vec();
        if args[0] != "build" {
            cli.extend(["--plugins", dir.to_str().unwrap()]);
        }
        response(prepared_kernel().current_dir(dir), &cli, ok)
    };
    fs::write(
        dir.join("startup"),
        r#"[{"id":"greeting","name":"a","discover":[]}]"#,
    )
    .unwrap();
    exec(&["profile", "default", "--file", "startup"], true);
    let template = include_str!("../../src/cli/scaffold/greeting.rs");
    for (name, hook) in [
        ("a", r#"ctx.defer(|_| Err("retirement failed".into()));"#),
        ("b", ""),
        (
            "broken",
            r#"if prefix == "broken" { return Err("startup rejected".into()); }"#,
        ),
    ] {
        let code = template
            .replace("Hello", name)
            .replace("ctx.provide(", &format!("{hook}\n    ctx.provide("));
        fs::write(dir.join("example.rs"), code).unwrap();
        let built = exec(&["build", name, "--src", "example.rs"], true);
        let hash = built["result"]["sha256"].as_str().unwrap();
        exec(&["install", name, "--sha256", hash, "--no-clobber"], true);
    }
    let mut host = start_with(prepared_kernel(), dir, "default");
    let token = |name| {
        exec(&["plan", name], true)["result"]["token"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let reject =
        |name: &str, guard: &str| exec(&["load", name, "--if-plan", guard], false)["error"].clone();
    let check = |name: &str| {
        let selected = exec(&["inspect", "greeting"], true);
        assert_eq!(selected["result"]["current"]["name"], name);
        let reply = exec(&["call", "greeting", "greet", r#""Ada""#], true);
        assert_eq!(reply["result"]["result"], format!("{name}, Ada!"));
    };
    let planned = token("b");
    let rejected = reject("broken", &token("broken"));
    assert_eq!(rejected["code"], "command_failed");
    assert_eq!(rejected["details"]["publication"], "failed");
    assert_eq!(rejected["details"]["current"]["name"], "a");
    assert_eq!(rejected["details"]["registered"], true);
    assert_eq!(rejected["details"]["published"], false);
    assert!(
        rejected["message"]
            .as_str()
            .unwrap()
            .contains("startup rejected")
    );
    check("a");
    assert_eq!(token("b"), planned);
    let published = reject("b", &planned);
    assert_eq!(published["code"], "published_with_error");
    let details = &published["details"];
    assert_eq!(details["published"], true);
    assert_eq!(details["operation"], "load");
    assert_eq!(details["id"], "greeting");
    assert_eq!(details["current"]["name"], "b");
    assert_eq!(details["restart_required"], true);
    assert_eq!(details["release"], "failed", "{details}");
    assert_eq!(details["quarantined"], json!(["greeting"]));
    assert_eq!(details["remaining_images"].as_array().unwrap().len(), 1);
    // An unchanged request that observes the old quarantine did not publish.
    let unchanged = reject("b", &token("b"));
    assert_eq!(unchanged["code"], "restart_required");
    assert_eq!(unchanged["details"]["published"], false);
    for stage in ["publication", "retirement", "release"] {
        assert_eq!(unchanged["details"][stage], "not_applicable", "{unchanged}");
    }
    assert_eq!(unchanged["details"]["current"], details["current"]);
    assert_eq!(unchanged["details"]["quarantined"], details["quarantined"]);
    check("b");
    assert_eq!(reject("b", &planned)["code"], "stale_plan");
    let status = exec(&["status"], true);
    assert!(
        status["result"]["mapped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| !m["quarantine"].is_null())
    );
    assert!(
        exec(&["stop"], false)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("restart_required")
    );
    assert!(!host.0.wait().unwrap().success());
}

// Exercise the same installed SDK and local operator channel as a deployment.
struct LocalPlugin(Workspace);

#[path = "timeouts.rs"]
mod timeouts;

impl LocalPlugin {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("local {label} {}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(Workspace(dir))
    }

    fn path(&self) -> &Path {
        &self.0.0
    }

    fn run(&self, args: &[&str], ok: bool) -> Value {
        let mut cli = args.to_vec();
        if args[0] != "build" {
            cli.extend(["--plugins", self.path().to_str().unwrap()]);
        }
        response(prepared_kernel().current_dir(self.path()), &cli, ok)
            [if ok { "result" } else { "error" }]
        .clone()
    }
    fn profile(&self, rows: Value) {
        fs::write(self.path().join("startup"), rows.to_string()).unwrap();
        self.run(&["profile", "default", "--file", "startup"], true);
    }
    fn install(&self, name: &str, src: &str) {
        fs::write(self.path().join("example.rs"), src).unwrap();
        let built = self.run(&["build", name, "--src", "example.rs"], true);
        let hash = built["sha256"].as_str().unwrap();
        self.run(&["install", name, "--sha256", hash, "--no-clobber"], true);
    }
    fn serve(&self) -> Resident {
        start_with(prepared_kernel(), self.path(), "default")
    }
    fn stop(&self, mut host: Resident, ok: bool) {
        self.run(&["stop"], ok);
        assert_eq!(host.0.wait().unwrap().success(), ok);
    }
}

const GREETING: &str = include_str!("../../src/cli/scaffold/greeting.rs");

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn load_cannot_acknowledge_an_unapplied_provider_budget() {
    let app = LocalPlugin::new("budget");
    let base = json!({"id":"greeting","name":"a","disabled":true,
        "scheduling":{"maxInFlight":16,"queueCapacity":0,"queueBytes":0,"timeoutMs":30000,
                      "replicas":{"min":1,"max":1},"scaling":"fixed"}});
    app.profile(json!([base]));
    app.install("a", GREETING);
    let host = app.serve();
    app.run(&["load", "a"], true);
    let run = |args: &[&str]| app.run(args, true);
    let prior = run(&["plan", "a"]);
    let mut changed = base.clone();
    changed["scheduling"]["maxInFlight"] = json!(2);
    changed["config"] = json!({"prefix":"must stay private"});
    app.profile(json!([changed]));
    let stale = app.run(
        &["load", "a", "--if-plan", prior["token"].as_str().unwrap()],
        false,
    );
    assert_eq!(stale["code"], "stale_plan");
    let inspect = run(&["inspect", "greeting"]);
    for cmd in ["plan", "load"] {
        let err = app.run(&[cmd, "a"], false);
        assert_eq!(err["code"], "restart_required");
        let info = &err["details"];
        assert_eq!(info["id"], "greeting");
        assert_eq!(info["active"]["scheduling"]["maxInFlight"], 16);
        assert_eq!(info["requested"]["scheduling"]["maxInFlight"], 2);
        assert_eq!(info["changed"], json!(["scheduling.maxInFlight"]));
        assert_eq!(info, &inspect["policy"]);
        assert!(!err.to_string().contains("must stay private"));
    }
    assert_eq!(
        run(&["call", "greeting", "greet", r#""Ada""#])["result"],
        "Hello, Ada!"
    );
    run(&["remove", "greeting"]);
    assert_eq!(app.run(&["load", "a"], false)["code"], "restart_required");
    let mut adaptive = base.clone();
    adaptive["adaptiveAdmission"] = json!(true);
    app.profile(json!([adaptive]));
    assert_eq!(
        app.run(&["plan", "a"], false)["details"]["changed"],
        json!(["adaptiveAdmission"])
    );
    let mut removed = base.clone();
    removed.as_object_mut().unwrap().remove("scheduling");
    app.profile(json!([removed]));
    assert_eq!(app.run(&["load", "a"], false)["code"], "restart_required");
    let mut equivalent = base.clone();
    equivalent["adaptiveAdmission"] = json!(false);
    equivalent["scheduling"]["scaling"] = json!("adaptive");
    // Another slot's next-start budget does not block this slot's updates.
    app.profile(
        json!([equivalent, {"id":"other","name":"other","disabled":true,
                                    "scheduling":base["scheduling"]}]),
    );
    run(&["load", "a"]);
    assert_eq!(run(&["plan", "a"])["action"], "unchanged");
    app.profile(json!([changed]));
    app.stop(host, true);
    let host = app.serve();
    run(&["load", "a"]);
    let applied = run(&["inspect", "greeting"]);
    assert_eq!(applied["policy"]["restart_required"], false);
    assert_eq!(applied["policy"]["active"]["scheduling"]["maxInFlight"], 2);
    assert_eq!(
        run(&["call", "greeting", "greet", r#""Ada""#])["result"],
        "must stay private, Ada!"
    );
    app.stop(host, true);

    // An unconfigured builder cannot accept a new override either.
    app.profile(json!([removed]));
    let host = app.serve();
    app.profile(json!([base]));
    assert_eq!(
        app.run(&["load", "a"], false)["details"]["changed"],
        json!(["scheduling"])
    );
    app.stop(host, true);
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn unguarded_load_and_remove_report_the_published_selection_on_cleanup_error() {
    let app = LocalPlugin::new("partial");
    app.profile(json!([{"id":"greeting","name":"a"}]));
    app.install(
        "a",
        &GREETING.replace(
            "ctx.provide(",
            r#"ctx.defer(|_| Err("retirement failed".into())); ctx.provide("#,
        ),
    );
    app.install("b", &GREETING.replace("Hello", "Goodbye"));
    for op in ["load", "remove"] {
        let host = app.serve();
        let name = if op == "load" { "b" } else { "greeting" };
        let err = app.run(&[op, name], false);
        assert_eq!(err["code"], "published_with_error", "{err}");
        let d = &err["details"];
        assert_eq!(d["published"], true);
        assert_eq!(d["id"], "greeting");
        assert_eq!(d["operation"], op);
        assert_eq!(d["stage"], "retirement", "{d}");
        assert_eq!(d["publication"], "completed");
        assert_eq!(d["retirement"], "failed", "{d}");
        assert_eq!(d["release"], "failed");
        assert!(
            d["errors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|issue| issue["stage"] == "release")
        );
        assert_eq!(d["restart_required"], true);
        assert_eq!(d["registered"], op == "load");
        assert_eq!(
            d["current"],
            app.run(&["inspect", "greeting"], true)["current"]
        );
        if op == "load" {
            assert_eq!(d["current"]["name"], "b");
            assert_eq!(
                app.run(&["call", "greeting", "greet", r#""Ada""#], true)["result"],
                "Goodbye, Ada!"
            );
        } else {
            assert!(d["current"].is_null());
            // ReconcileError::Reclamation can lack the exact publication
            // revision. The separately sampled scope revision is still visible.
            assert!(d["observed_revision"].as_u64().unwrap() > 1);
            if let Some(revision) = d["revision"].as_u64() {
                assert_eq!(d["observed_revision"], revision);
            }
            assert!(
                app.run(&["status"], true)["selected"]
                    .as_object()
                    .unwrap()
                    .is_empty()
            );
        }
        app.stop(host, false);
    }
}
