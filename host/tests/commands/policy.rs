//! A profile import is not a change to the running builder. Exercise the
//! operator protocol as well as the service at the receiving boundary.
use super::*;

#[tokio::test]
async fn legacy_and_current_profiles_share_the_same_validated_budget() -> plugin_host::Result<()> {
    use plugin_host::{Host, PluginSource};
    let app = LocalPlugin::new("legacy-policy");
    let dir = app.path().join("profiles/lab");
    fs::create_dir_all(&dir)?;
    let schedule = json!({"maxInFlight":8,"queueCapacity":4,"queueBytes":256,"timeoutMs":50,
                          "replicas":{"min":1,"max":1},"scaling":"fixed"});
    fs::write(dir.join("allowed-plugins.json"), r#"["legacy"]"#)?;
    fs::write(
        dir.join("service-channels.json"),
        json!({"legacy":schedule}).to_string(),
    )?;
    // SAFETY: this test owns the directory and supplies no executable images.
    let source = unsafe { PluginSource::trusted(app.path(), "lab")? };
    let mut host = Host::start(Some(source)).await?;
    let mut row = json!({"id":"legacy","name":"v2","disabled":true,"adaptiveAdmission":false,
                         "scheduling":schedule});
    row["scheduling"]["scaling"] = json!("adaptive");
    fs::write(dir.join("cordis.json"), json!([row]).to_string())?;
    let (_, same) = host.inspect_with_policy("legacy")?;
    assert_eq!(same["active"]["scheduling"], schedule);
    assert_eq!(same["active"], same["requested"]);
    assert_eq!(same["restart_required"], false);

    row["scheduling"]["queueCapacity"] = json!(5);
    row["scheduling"]["queueBytes"] = json!(512);
    row["scheduling"]["senderCapacity"] = json!(16);
    row["scheduling"]["senderBytes"] = json!(2048);
    row["scheduling"]["replicas"]["max"] = json!(3);
    fs::write(
        dir.join("profile.json"),
        json!({"plugins":[row]}).to_string(),
    )?;
    let (_, changed) = host.inspect_with_policy("legacy")?;
    assert_eq!(changed["active"], same["active"]);
    assert_eq!(changed["requested"]["scheduling"], row["scheduling"]);
    assert_eq!(
        changed["changed"],
        json!([
            "scheduling.queueBytes",
            "scheduling.queueCapacity",
            "scheduling.replicas",
            "scheduling.scaling",
            "scheduling.senderBytes",
            "scheduling.senderCapacity"
        ])
    );
    assert_eq!(changed["restart_required"], true);
    host.shutdown().await
}

#[tokio::test]
async fn previewing_new_slots_does_not_reserve_process_lifetime_ids() -> plugin_host::Result<()> {
    use plugin_host::{Host, PluginSource, RestartRequired};
    let app = LocalPlugin::new("preview-only");
    let dir = app.path().join("profiles/default");
    fs::create_dir_all(&dir)?;
    let path = dir.join("profile.json");
    fs::write(&path, "[]")?;
    // SAFETY: the test owns the directory and supplies no executable images.
    let source = unsafe { PluginSource::trusted(app.path(), "default")? };
    let mut host = Host::start(Some(source)).await?;
    // More than the process-wide 256 static IDs, but only one in each profile.
    let schedule = json!({"maxInFlight":2,"queueCapacity":0,"queueBytes":0,"timeoutMs":30,
                          "replicas":{"min":1,"max":1},"scaling":"fixed"});
    for n in 0..260 {
        let id = format!("preview-{n}");
        let rows = json!([{"id":id,"name":"a","disabled":true,"scheduling":schedule}]);
        fs::write(&path, rows.to_string())?;
        let record = json!({"description":{"name":id,"inject":[],"optional":[],"provide":[]},
                            "digest":"00".repeat(32),"shared":false});
        fs::write(app.path().join("a.approved.json"), record.to_string())?;
        let (inspection, policy) = host.inspect_with_policy(&id)?;
        assert_eq!(inspection.id, id);
        assert!(inspection.current.is_none() && inspection.startup.is_none());
        assert_eq!(policy["changed"], json!(["scheduling"]));
        assert_eq!(policy["requested"]["scheduling"], schedule);
        let failure = host.plan("a").unwrap_err();
        assert_eq!(
            failure.downcast_ref::<RestartRequired>().unwrap().details,
            policy
        );
    }
    assert!(host.status().selected.is_empty());
    host.shutdown().await
}

fn rejected(app: &LocalPlugin, id: &str, name: &str, fields: &[&str]) -> Value {
    let inspect = app.run(&["inspect", id], true);
    let policy = &inspect["policy"];
    assert_eq!(policy["id"], id);
    assert_eq!(policy["admitted"], true);
    assert_eq!(policy["changed"], json!(fields));
    assert_eq!(policy["restart_required"], true);
    assert!(!inspect.to_string().contains("private-marker"));
    for command in ["plan", "load"] {
        let error = app.run(&[command, name], false);
        assert_eq!(error["code"], "restart_required");
        assert_eq!(&error["details"], policy);
        assert!(!error.to_string().contains("private-marker"));
    }
    assert_eq!(app.run(&["inspect", id], true), inspect);
    inspect["policy"].clone()
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn global_budgets_apply_to_each_slot_without_disclosing_the_profile() {
    let app = LocalPlugin::new("global-policy");
    let row = json!({"id":"greeting", "name":"a"});
    let pool = json!({"blockingWorkers":1, "queueCapacity":2, "queueBytes":512, "timeoutMs":400});
    let base = json!({"plugins":[row], "execution":pool});
    app.profile(base.clone());
    app.install("a", GREETING);
    let host = app.serve();
    let prior = app.run(&["plan", "a"], true);
    let guarded = ["load", "a", "--if-plan", prior["token"].as_str().unwrap()];
    let mut changed = base.clone();
    changed["plugins"][0]["config"] = json!({"prefix":"private-marker"});
    for (field, value) in [
        ("blockingWorkers", 2),
        ("blockingWorkersPerProvider", 1),
        ("queueCapacity", 3),
        ("queueBytes", 1024),
        ("timeoutMs", 5),
    ] {
        let mut next = changed.clone();
        next["execution"][field] = json!(value);
        app.profile(next.clone());
        assert_eq!(app.run(&guarded, false)["code"], "stale_plan");
        let policy = rejected(&app, "greeting", "a", &["execution"]);
        assert_eq!(policy["active_execution"], pool);
        assert_eq!(policy["requested_execution"], next["execution"]);
        assert_eq!(
            policy["active"],
            json!({"scheduling":null, "adaptiveAdmission":false})
        );
        assert_eq!(policy["requested"], policy["active"]);
    }
    app.profile(json!([row]));
    let removed = rejected(&app, "greeting", "a", &["execution"]);
    assert!(removed["requested_execution"].is_null());

    #[cfg(feature = "bridge")]
    {
        changed["bridge"] = json!({
            "id":"reader", "scope":"lab", "transport":"wss",
            "tls":{"ca":"ca","certificate":"cert","key":"private-marker.key"},
            "discovery":{"kind":"static","nodes":[
                {"id":"worker","incarnation":"v1","address":"127.0.0.1:7000"}
            ]},
            "peers":[{"id":"worker","server":"worker.test","certificate":"peer",
                "start_plugins":["probe"]}]
        });
        app.profile(changed.clone());
        assert_eq!(app.run(&guarded, false)["code"], "stale_plan");
        rejected(&app, "greeting", "a", &["bridge"]);
        changed["execution"] = Value::Null;
        app.profile(changed);
        rejected(&app, "greeting", "a", &["execution", "bridge"]);
    }

    // Rejections neither publish a candidate nor consume a still-live plan.
    app.profile(base);
    assert_eq!(app.run(&guarded, true)["replaced"], false);
    assert_eq!(
        app.run(&["call", "greeting", "greet", r#""Ada""#], true)["result"],
        "Hello, Ada!"
    );
    app.profile(json!([]));
    let revoked = app.run(&["inspect", "greeting"], true);
    assert_eq!(revoked["policy"]["admitted"], false);
    assert_eq!(revoked["current"]["name"], "a");
    assert!(revoked["startup"].is_null());
    app.run(&["remove", "greeting"], true);
    app.run(&["inspect", "greeting"], false);
    app.stop(host, true);
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn stale_plan_precedes_errors_in_replaced_inputs() {
    let app = LocalPlugin::new("stale-policy");
    app.profile(json!([{"id":"greeting","name":"a"}]));
    app.install("a", GREETING);
    let host = app.serve();
    let prior = app.run(&["plan", "a"], true);
    let stale = || {
        let error = app.run(
            &["load", "a", "--if-plan", prior["token"].as_str().unwrap()],
            false,
        );
        assert_eq!(error["code"], "stale_plan");
        assert!(!error.to_string().contains("private-marker"));
    };
    // Simulate out-of-band damage. Normal profile imports validate before rename.
    for (file, broken) in [
        (
            "profiles/default/profile.json",
            json!({"plugins":[], "execution":{"blockingWorkers":"private-marker"}}),
        ),
        ("a.approved.json", json!({"shared":"private-marker"})),
    ] {
        let path = app.path().join(file);
        let saved = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        stale();
        fs::write(&path, broken.to_string()).unwrap();
        stale();
        for cmd in [["plan", "a"], ["load", "a"], ["inspect", "greeting"]] {
            let error = app.run(&cmd, false);
            assert!(!error.to_string().contains("private-marker"), "{cmd:?}");
        }
        fs::write(path, saved).unwrap();
        assert_eq!(app.run(&["plan", "a"], true)["token"], prior["token"]);
    }
    app.stop(host, true);
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn reloading_does_not_claim_new_limits_for_a_running_service() {
    let app = LocalPlugin::new("service-policy");
    let profile = |limit, adaptive, timeout| {
        app.profile(json!([
            {"id":"provider", "name":"provider", "disabled":true, "config":{"delay_ms":35},
             "adaptiveAdmission":adaptive, "scheduling":{
                "maxInFlight":limit, "queueCapacity":0, "queueBytes":0, "timeoutMs":timeout,
                "replicas":{"min":1,"max":1}, "scaling":"fixed"}},
            {"id":"caller", "name":"caller", "disabled":true}
        ]));
    };
    profile(16, false, 30000);
    fs::write(
        app.path().join("pressure_api.rs"),
        include_str!("../../../sdk/interop/tests/pressure_api.rs"),
    )
    .unwrap();
    app.install(
        "provider",
        include_str!("../../../sdk/interop/tests/pressure_provider.rs"),
    );
    app.install(
        "caller",
        include_str!("../../../sdk/interop/tests/pressure_caller.rs"),
    );
    let start = || {
        let host = app.serve();
        for name in ["provider", "caller"] {
            app.run(&["load", name], true);
        }
        let policy = app.run(&["inspect", "provider"], true)["policy"].clone();
        assert_eq!(policy["restart_required"], false);
        assert_eq!(policy["active"], policy["requested"]);
        assert_eq!(policy["changed"], json!([]));
        (host, policy["active"].clone())
    };
    let count = || app.run(&["call", "probe", "count", "null"], true)["result"].clone();
    let run = ["call", "fanout", "run", "16"];
    let batch = || {
        let reply = app.run(&run, true);
        let result = reply["result"].as_array().unwrap();
        assert_eq!(&result[..16], (0..16).map(Value::from).collect::<Vec<_>>());
        let stats = count();
        assert_eq!(stats[0], 16);
        assert_eq!(stats[3], 0);
        stats[2].as_u64().unwrap()
    };

    let (host, old) = start();
    profile(2, false, 30000);
    let next = rejected(&app, "provider", "provider", &["scheduling.maxInFlight"]);
    assert_eq!(old, next["active"]);
    assert_eq!(batch(), 16);
    app.stop(host, true);

    let (host, applied) = start();
    assert_eq!(applied, next["requested"]);
    profile(16, true, 30000);
    let next = rejected(
        &app,
        "provider",
        "provider",
        &["scheduling.maxInFlight", "adaptiveAdmission"],
    );
    assert_eq!(batch(), 2);
    app.stop(host, true);

    let (host, applied) = start();
    assert_eq!(applied, next["requested"]);
    profile(16, true, 5);
    let next = rejected(&app, "provider", "provider", &["scheduling.timeoutMs"]);
    // The adaptive peak depends on CPU affinity, poll progress and memory.
    assert!((1..=16).contains(&batch()));
    app.stop(host, true);

    let (host, applied) = start();
    assert_eq!(applied, next["requested"]);
    let error = app.run(&run, false);
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("deadline_exceeded"),
        "{error}"
    );
    let stats = count();
    assert_eq!(stats[0], 0);
    assert_eq!(stats[3], 0);
    app.stop(host, true);
}

const BUDGET_PROBE: &str = r#"
use plugin_sdk::prelude::*;
use std::time::{Duration, Instant};

#[service(key = "budget", version = "1.0", wire)]
pub trait Budget {
    async fn remaining(&self, ctx: &Ctx<'_, Call>, delay: u64) -> Result<u64>;
}
struct Probe;
impl Budget for Probe {
    async fn remaining(&self, ctx: &Ctx<'_, Call>, delay: u64) -> Result<u64> {
        let end = ctx.deadline().ok_or("missing host deadline")?;
        let left = end.saturating_duration_since(Instant::now());
        if delay > 0 {
            ctx.sleep(Duration::from_millis(delay)).await?;
        }
        Ok(left.as_millis() as u64)
    }
}
#[plugin(name = "probe", provide(BudgetService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<BudgetService>(Probe)
}
"#;

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn image_observes_host_deadline_and_an_earlier_service_budget() {
    let app = LocalPlugin::new("deadlines");
    let profile = |timeout| {
        json!([{"id":"probe","name":"probe","disabled":true,
        "scheduling":{"maxInFlight":1,"queueCapacity":1,"queueBytes":2048,"timeoutMs":timeout,
                      "replicas":{"min":1,"max":1},"scaling":"fixed"}}])
    };
    app.profile(profile(30_000));
    app.install("probe", BUDGET_PROBE);
    for (timeout, delay) in [(30_000, "60000"), (5, "35")] {
        app.profile(profile(timeout));
        let host = app.serve();
        app.run(&["load", "probe"], true);
        if timeout == 30_000 {
            let value = app.run(&["call", "budget", "remaining", "0"], true);
            let left = value["result"].as_u64().unwrap();
            assert!((1..=5000).contains(&left), "{value}");
        }
        let failure = app.run(&["call", "budget", "remaining", delay], false);
        let message = failure["message"].as_str().unwrap();
        if timeout == 30_000 {
            assert!(
                message.contains("host call deadline has elapsed"),
                "{failure}"
            );
        } else {
            assert!(message.contains("deadline_exceeded"), "{failure}");
        }
        let status = app.run(&["explain", "probe"], true);
        let load = &status["plugins"]["probe"]["load"];
        assert_eq!(load["timeout_ms"], timeout);
        assert_eq!(load["expired"], 1, "{status}");
        for field in ["running", "queued", "queued_bytes", "backpressured"] {
            assert_eq!(load[field], 0, "{status}");
        }
        if timeout == 30_000 {
            // A profile edit cannot silently shorten the live provider's budget.
            app.profile(profile(5));
            let plan = app.run(&["plan", "probe"], false);
            assert_eq!(plan["code"], "restart_required", "{plan}");
            let before = app.run(&["explain", "probe"], true);
            assert_eq!(before["plugins"]["probe"]["load"]["timeout_ms"], timeout);
            let next = app.run(&["call", "budget", "remaining", "35"], true);
            assert!((1..=5000).contains(&next["result"].as_u64().unwrap()));
        }
        app.stop(host, true);
    }
}
