//! Real compiler, loader and control socket. No mocked image state.
use super::*;

fn pair(delay: u64) -> Value {
    json!([{"id":"provider","name":"provider","disabled":true,"config":{"delay_ms":delay},
            "scheduling":{"maxInFlight":2,"queueCapacity":1,"queueBytes":2048,
                          "senderCapacity":8,"senderBytes":65536,
                          "timeoutMs":30000,"replicas":{"min":1,"max":1},"scaling":"fixed"}},
           {"id":"caller","name":"caller","disabled":true}])
}

impl LocalPlugin {
    fn install_pair(&self, delay: u64) {
        self.profile(pair(delay));
        for id in ["provider", "caller"] {
            self.install_pressure(id, id);
        }
    }

    fn install_pressure(&self, name: &str, fixture: &str) {
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../sdk/interop/tests")
            .join(format!("pressure_{fixture}.rs"));
        let built = self.run(&["build", name, "--src", source.to_str().unwrap()], true);
        let hash = built["sha256"].as_str().unwrap();
        self.run(&["install", name, "--sha256", hash, "--no-clobber"], true);
    }
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn sender_budget_changes_require_restart_and_explain_reports_rejections() {
    let app = LocalPlugin::new("sender-limit");
    app.install_pair(50);
    app.install_pressure("next", "provider");
    let start = || {
        let host = app.serve();
        app.run(&["load", "provider"], true);
        app.run(&["load", "caller"], true);
        host
    };
    let load = || app.run(&["explain", "provider"], true)["plugins"]["provider"]["load"].clone();
    let run = ["call", "fanout", "run", "6"];
    let host = start();
    let mut rows = pair(50);
    rows[0]["scheduling"]["senderCapacity"] = json!(0);
    app.profile(rows);
    for command in ["plan", "load"] {
        let error = app.run(&[command, "provider"], false);
        assert_eq!(error["code"], "restart_required");
        assert_eq!(
            error["details"]["changed"],
            json!(["scheduling.senderCapacity"])
        );
    }
    assert_eq!(app.run(&run, true)["result"][5], 5);
    let before = load();
    assert_eq!(before["sender_capacity"], 8);
    assert_eq!(before["peak_backpressured"], 3);
    assert!(before["peak_backpressured_bytes"].as_u64().unwrap() > 0);
    assert_eq!(before["rejected_senders"], 0);
    app.stop(host, true);

    let host = start();
    let error = app.run(&run, false);
    assert!(
        error["message"].as_str().unwrap().contains("queue_full"),
        "{error}"
    );
    // A cancelled dynamic invocation can still hold a real execution slot.
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut after = load();
    while after["running"] != 0 {
        assert!(std::time::Instant::now() < end, "{after}");
        std::thread::sleep(std::time::Duration::from_millis(2));
        after = load();
    }
    assert_eq!(after["sender_capacity"], 0);
    assert_eq!(after["rejected"], 1);
    assert_eq!(after["rejected_senders"], 1);
    assert_eq!(after["peak_queued"], 1);
    for field in [
        "running",
        "queued",
        "queued_bytes",
        "backpressured",
        "peak_backpressured",
        "backpressured_bytes",
        "peak_backpressured_bytes",
        "waiting_for_quota",
        "waiting_for_quota_bytes",
    ] {
        assert_eq!(after[field], 0, "{field}: {after}");
    }
    // Updating a single provision in place keeps the pool and its history.
    // The new image has its own provider counters, even for the same service.
    let plan = app.run(&["plan", "next"], true);
    let change = app.run(
        &["load", "next", "--if-plan", plan["token"].as_str().unwrap()],
        true,
    );
    assert_eq!(change["replaced"], true);
    assert_eq!(change["receipt"]["current"]["name"], "next");
    assert_eq!(load(), after);
    assert_eq!(
        app.run(&["call", "probe", "count", "null"], true)["result"],
        json!([0, 0, 0, 0])
    );
    app.stop(host, true);
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn explain_tracks_missing_dependencies_owner_grants_and_active_limits() {
    let app = LocalPlugin::new("explain");
    app.install_pair(1);
    let host = app.serve();
    let run = |args: &[&str]| app.run(args, true);
    assert_eq!(
        run(&["explain"])["plugins"]["caller"]["state"],
        "not_selected"
    );
    for args in [
        &["explain", "unknown"][..],
        &["explain", ""],
        &["explain", "caller", "provider"],
    ] {
        app.run(args, false);
    }
    run(&["load", "caller"]);
    let plan = run(&["plan", "provider"]);
    let before = run(&["explain", "caller"]);
    assert_eq!(before["plugins"].as_object().unwrap().len(), 1);
    let caller = &before["plugins"]["caller"];
    assert_eq!(caller["selected"], true);
    assert_eq!(caller["registered"], true);
    assert_eq!(caller["loaded"], false);
    assert_eq!(caller["active"], false);
    assert_eq!(caller["available"], false);
    assert_eq!(caller["images"], json!([]));
    assert!(caller["load"].is_null());
    assert_eq!(caller["state"], "suspended", "{before}");
    assert_eq!(caller["reason"]["kind"], "missing_service");
    assert_eq!(caller["reason"]["service"], "probe");
    assert_eq!(caller["reason"]["id"], Value::Null);
    assert_eq!(caller["reason"]["action"], "select_provider");
    assert_eq!(
        run(&["status"])["readiness"]["inactive"]["caller"],
        "suspended"
    );
    run(&[
        "load",
        "provider",
        "--if-plan",
        plan["token"].as_str().unwrap(),
    ]);
    let reply = run(&["call", "fanout", "run", "6"]);
    assert_eq!(reply["result"][5], 5);
    let after = run(&["explain"]);
    assert!(after["revision"].as_u64() > before["revision"].as_u64());
    assert_eq!(after["sampling"]["load"], "per_pool_after_unlock");
    assert_eq!(after["active"], json!(["caller", "provider"]));
    for id in ["caller", "provider"] {
        let plugin = &after["plugins"][id];
        for field in ["selected", "registered", "loaded", "active", "available"] {
            assert_eq!(plugin[field], true, "{id} {field} {plugin}");
        }
        assert_eq!(plugin["images"][0]["mapped"], true);
        assert_eq!(plugin["services"][0]["ready_for_injection"], true);
        assert_eq!(plugin["quarantined"], false);
        assert!(plugin["activation_revision"].is_number());
    }
    assert_eq!(after["plugins"]["caller"]["state"], "active");
    assert!(after["plugins"]["caller"]["reason"].is_null());
    let load = &after["plugins"]["provider"]["load"];
    assert_eq!(load["initial_concurrency"], 2);
    assert_eq!(load["concurrency_limit"], 2);
    assert_eq!(load["concurrency_ceiling"], 2);
    assert_eq!(load["peak_running"], 2);
    assert_eq!(load["admitted"], 6);
    assert_eq!(load["timeout_ms"], 30000);
    assert_eq!(load["running"], 0);
    assert_eq!(load["queued"], 0);
    assert_eq!(load["backpressured"], 0);
    assert_eq!(load["sender_capacity"], 8);
    assert_eq!(load["sender_bytes"], 65536);
    assert_eq!(load["backpressured_bytes"], 0);
    assert_eq!(load["waiting_for_quota_bytes"], 0);
    assert_eq!(load["peak_waiting_for_quota_bytes"], 0);
    assert_eq!(load["rejected_senders"], 0);
    let rev = run(&["remove", "provider"])["revision"].clone();
    let end = run(&["explain"]);
    assert_eq!(end["revision"], rev);
    assert_eq!(end["plugins"]["caller"]["state"], "suspended");
    assert_eq!(end["plugins"]["caller"]["reason"], caller["reason"]);
    assert_eq!(end["plugins"]["caller"]["loaded"], false);
    assert_eq!(end["plugins"]["provider"]["registered"], false);
    assert_eq!(end["plugins"]["provider"]["loaded"], false);
    assert_eq!(end["plugins"]["provider"]["state"], "not_selected");
    run(&["remove", "caller"]);
    let mut owned = pair(1);
    owned[1]["owner"] = json!("provider");
    app.profile(owned);
    run(&["load", "caller"]);
    let child = run(&["explain", "caller"]);
    assert_eq!(child["plugins"]["caller"]["state"], "waiting_for_owner");
    assert_eq!(child["plugins"]["caller"]["reason"]["id"], "provider");
    run(&["load", "provider"]);
    let unmounted = run(&["explain", "caller"]);
    let child = &unmounted["plugins"]["caller"];
    assert_eq!(child["state"], "not_mounted");
    assert_eq!(child["reason"]["owner"], "provider");
    assert_eq!(child["loaded"], false);
    app.stop(host, true);

    // Remove the explicit channel from the profile and restart. A fully
    // reentrant provider now has a CPU seed but no hard policy ceiling.
    app.profile(json!([{"id":"provider","name":"provider","config":{"delay_ms":1}}]));
    let host = app.serve();
    let automatic = run(&["explain", "provider"]);
    let load = &automatic["plugins"]["provider"]["load"];
    assert!(
        load.get("concurrency_ceiling").is_some_and(Value::is_null),
        "{automatic}"
    );
    assert_eq!(load["adaptive_admission"], true);
    assert_eq!(load["initial_concurrency"], load["concurrency_limit"]);
    assert!(load["initial_concurrency"].as_u64().unwrap() >= 1);
    app.stop(host, true);
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn explain_tracks_profile_loss_corruption_and_a_busy_installer_without_spending_a_plan() {
    let app = LocalPlugin::new("profile-observation");
    let private = "private-value-not-for-diagnostics";
    let mut rows = json!([{"id":"greeting","name":"a","config":{"prefix":private}}]);
    rows[0]["scheduling"] = pair(1)[0]["scheduling"].clone();
    app.profile(rows.clone());
    app.install("a", GREETING);
    app.install("b", &GREETING.replace("English", "French"));
    let host = app.serve();
    let file = app.path().join("profiles/default/profile.json");
    let saved = fs::read(&file).unwrap();
    let run = |args: &[&str]| app.run(args, true);
    let plan = run(&["plan", "b"]);
    let explain = || run(&["explain", "greeting"]);
    let first = explain();
    let check = |observation: &Value| {
        assert!(!observation.to_string().contains(private));
        let greeting = &observation["plugins"]["greeting"];
        for key in [
            "selected",
            "registered",
            "loaded",
            "active",
            "available",
            "state",
            "activation_revision",
            "current",
            "load",
        ] {
            assert_eq!(greeting[key], first["plugins"]["greeting"][key], "{key}");
        }
        assert_eq!(observation["revision"], first["revision"]);
        assert_eq!(greeting["policy"]["active"]["scheduling"]["maxInFlight"], 2);
    };
    assert_eq!(first["profile_unavailable"], false);
    assert_eq!(first["plugins"]["greeting"]["state"], "active");
    assert_eq!(
        first["plugins"]["greeting"]["policy"],
        run(&["inspect", "greeting"])["policy"]
    );
    check(&first);
    let unavailable = |kind: &str| {
        let result = explain();
        assert_eq!(result["profile_unavailable"], true);
        assert_eq!(result["profile_error"], kind);
        let policy = &result["plugins"]["greeting"]["policy"];
        assert!(policy["requested"].is_null());
        assert!(policy["restart_required"].is_null());
        check(&result);
        let status = run(&["status"]);
        assert_eq!(status["readiness"]["active"], json!(["greeting"]));
        assert!(!status.to_string().contains(private));
    };
    let installation = fs::File::open(app.path()).unwrap();
    installation.try_lock().unwrap();
    unavailable("installation_unavailable");
    drop(installation);
    fs::remove_file(&file).unwrap();
    unavailable("profile_unreadable");
    fs::write(&file, format!("{{\"{private}\":")).unwrap();
    unavailable("profile_unreadable");
    rows[0]["scheduling"]["maxInFlight"] = json!(0);
    fs::write(&file, rows.to_string()).unwrap();
    let invalid = explain();
    check(&invalid);
    assert_eq!(
        invalid["plugins"]["greeting"]["policy"]["error"],
        "invalid_scheduling_policy"
    );
    fs::write(&file, saved).unwrap();
    assert_eq!(
        run(&["load", "b", "--if-plan", plan["token"].as_str().unwrap()])["selected"],
        "greeting"
    );
    assert_eq!(explain()["plugins"]["greeting"]["current"]["name"], "b");
    app.stop(host, true);
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn explain_tracks_an_active_plugin_without_any_service() {
    let app = LocalPlugin::new("no-exports");
    app.profile(json!([{"id":"silent","name":"silent"}]));
    app.install(
        "silent",
        r#"use plugin_sdk::prelude::*;
#[plugin(name = "silent")]
pub fn apply(_ctx: &mut Ctx<'_, Setup>) -> StartResult { Ok(()) }
"#,
    );
    let host = app.serve();
    let row = app.run(&["explain", "silent"], true);
    let plugin = &row["plugins"]["silent"];
    assert_eq!(row["active"], json!(["silent"]));
    assert_eq!(plugin["state"], "active");
    assert_eq!(plugin["loaded"], true);
    assert_eq!(plugin["active"], true);
    assert_eq!(plugin["available"], false);
    assert_eq!(plugin["services"], json!([]));
    assert_eq!(
        app.run(&["status"], true)["readiness"]["active"],
        row["active"]
    );
    app.stop(host, true);
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn explain_tracks_quarantine_separately_from_a_healthy_successor_and_removal() {
    let app = LocalPlugin::new("quarantine-observation");
    let private = "secret-retirement-text";
    app.profile(json!([{"id":"greeting","name":"a"}]));
    app.install(
        "a",
        &GREETING.replace(
            "ctx.provide(",
            &format!(r#"ctx.defer(|_| Err("{private}".repeat(256).into())); ctx.provide("#),
        ),
    );
    app.install("b", &GREETING.replace("Hello", "Hi"));
    for (cmd, arg) in [("load", "b"), ("remove", "greeting")] {
        let host = app.serve();
        let initial = app.run(&["explain", "greeting"], true);
        let failure = app.run(&[cmd, arg], false);
        assert_eq!(failure["code"], "published_with_error");
        let row = app.run(&["explain", "greeting"], true);
        let status = app.run(&["status"], true);
        for result in [&row, &status] {
            assert!(!result.to_string().contains(private));
        }
        let plugin = &row["plugins"]["greeting"];
        assert_eq!(plugin["quarantined"], true);
        assert_eq!(plugin["recovery"], "restart_host");
        let images = plugin["images"].as_array().unwrap();
        let old = images.iter().find(|m| !m["quarantine"].is_null()).unwrap();
        assert_eq!(
            old["serial"],
            initial["plugins"]["greeting"]["images"][0]["serial"]
        );
        assert_eq!(old["retiring"], true);
        for key in ["selected", "loaded", "active", "available"] {
            assert_eq!(plugin[key], cmd == "load", "{key} {plugin}");
        }
        if cmd == "load" {
            assert_eq!(plugin["current"]["name"], "b");
            assert_eq!(
                app.run(&["call", "greeting", "greet", r#""Ada""#], true)["result"],
                "Hi, Ada!"
            );
        } else {
            let last = &row["last_reclamation_failure"];
            assert_eq!(last["revision"], initial["revision"], "{row}");
            assert_eq!(last["failures"][0]["component"], "greeting");
            assert_eq!(last["failures"][0]["reason"], "cleanup_failed");
            assert_eq!(
                status["readiness"]["last_reclamation_revision"],
                last["revision"]
            );
        }
        app.stop(host, false);
    }
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn historical_quarantine_must_not_erase_an_unrelated_call_result() {
    let app = LocalPlugin::new("owner-quarantine");
    app.install_pair(1);
    let mut profile = pair(1);
    profile[1]["owner"] = json!("provider");
    profile
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"greeting","name":"old"}));
    app.profile(profile);
    app.install(
        "old",
        &GREETING.replace(
            "ctx.provide(",
            r#"ctx.defer(|_| Err("fixture cleanup failure".into())); ctx.provide("#,
        ),
    );
    let host = app.serve();
    app.run(&["load", "provider"], true);
    app.run(&["load", "caller"], true);
    let child = app.run(&["explain", "caller"], true);
    assert_eq!(child["plugins"]["caller"]["state"], "not_mounted");
    let unavailable = ["call", "missing", "test", "null"];
    let error = app.run(&unavailable, false);
    let removal = app.run(&["remove", "greeting"], false);
    assert_eq!(removal["code"], "published_with_error");
    assert_eq!(removal["details"]["restart_required"], true);
    let health = app.run(&["explain", "provider"], true);
    assert_eq!(health["plugins"]["provider"]["available"], true);
    assert_eq!(health["plugins"]["provider"]["quarantined"], false);
    let reply = app.run(&["call", "probe", "echo", "17"], true);
    assert_eq!(reply, json!({"result":17}));
    assert_eq!(app.run(&unavailable, false), error);
    let done = app.run(&["call", "probe", "count", "null"], true);
    assert_eq!(done["result"][0], 1);
    let old = app.run(&["explain", "greeting"], true);
    assert_eq!(old["plugins"]["greeting"]["quarantined"], true);
    app.stop(host, false);
}

fn child_with_cleanup(label: &str, cleanup: &str) -> LocalPlugin {
    let app = LocalPlugin::new(label);
    app.profile(json!([
        {"id":"parent","name":"parent"},
        {"id":"greeting","name":"leaf","owner":"parent"}
    ]));
    app.install(
        "parent",
        &include_str!("../../../sdk/interop/basic/children.rs")
            .replace(r#""memory""#, r#""greeting""#),
    );
    app.install(
        "leaf",
        &GREETING.replace(
            "ctx.provide(",
            &format!("ctx.defer(|_| {{ {cleanup} }}); ctx.provide("),
        ),
    );
    app
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn unmount_keeps_the_business_result_and_reports_new_cleanup_failure_once() {
    let app = child_with_cleanup("call-cleanup", r#"Err("private cleanup text".into())"#);
    let host = app.serve();
    let switch = |enabled| app.run(&["call", "manager", "switch", enabled], true);
    assert_eq!(switch("true"), json!({"result":true}));
    assert_eq!(
        app.run(&["call", "greeting", "greet", r#""Ada""#], true)["result"],
        "Hello, Ada!"
    );
    let active = app.run(&["explain", "greeting"], true);
    let revision = active["revision"].as_u64().unwrap();
    // The parent's unmount succeeded. The child failed in its deferred
    // cleanup. No guest text should leak into the successful call's reply.
    assert_eq!(
        switch("false"),
        json!({"result":true,"host_cleanup":{"retirement":"failed","failed_revision":revision}})
    );
    assert_eq!(switch("false"), json!({"result":true}));
    let health = app.run(&["explain", "greeting"], true);
    assert_eq!(health["plugins"]["greeting"]["quarantined"], true);
    assert_eq!(health["plugins"]["greeting"]["available"], false);
    assert_eq!(health["last_reclamation_failure"]["revision"], revision);
    assert_eq!(
        health["last_reclamation_failure"]["failures"][0]["component"],
        "greeting"
    );
    app.stop(host, false);
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn unmount_charges_slow_synchronous_cleanup_to_retirement_only() {
    let app = child_with_cleanup(
        "slow-child-cleanup",
        r#"
        std::fs::write("cleaning", "").map_err(|e| e.to_string())?;
        let watchdog = std::time::Instant::now() + std::time::Duration::from_secs(12);
        while !std::path::Path::new("release").exists() {
            if std::time::Instant::now() >= watchdog { return Err("cleanup stalled".into()); }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        std::fs::write("cleaned", "").map_err(|e| e.to_string())?;
        Ok(())"#,
    );
    let host = app.serve();
    let switch = |enabled| app.run(&["call", "manager", "switch", enabled], true);
    assert_eq!(switch("true"), json!({"result":true}));
    // The final admission is released in the poll returning the answer.
    // Its cleanup exceeds the five-second retirement observation budget.
    assert_eq!(
        switch("false"),
        json!({"result":true,"host_cleanup":{"retirement":"pending","failed_revision":null}})
    );
    // The timer bounds observation. It cannot interrupt native code or
    // release the image. The same worker must finish exactly this stack.
    assert!(app.path().join("cleaning").exists());
    assert!(!app.path().join("cleaned").exists());
    let check = || app.run(&["explain", "greeting"], true);
    assert_eq!(check()["resources"]["retirements"], 1);
    fs::write(app.path().join("release"), "").unwrap();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut state = check();
    while state["resources"]["retirements"] != 0 {
        assert!(std::time::Instant::now() < end, "{state}");
        std::thread::sleep(std::time::Duration::from_millis(2));
        state = check();
    }
    assert!(app.path().join("cleaned").exists());
    assert_eq!(state["plugins"]["greeting"]["state"], "not_mounted");
    assert_eq!(state["plugins"]["greeting"]["quarantined"], false);
    assert_eq!(state["resources"]["retirements"], 0);
    assert_eq!(state["last_reclamation_failure"], Value::Null);
    assert_eq!(switch("false"), json!({"result":true}));
    app.stop(host, true);
}
