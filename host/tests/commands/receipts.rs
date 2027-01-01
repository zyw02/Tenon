//! Exercise the same lifecycle through the resident socket and stdin.
use super::*;
use std::io::Write;

fn assert_stages(r: &Value, publication: &str, retirement: &str, release: &str) {
    assert_eq!(r["publication"], publication, "{r}");
    assert_eq!(r["published"], publication == "completed", "{r}");
    assert_eq!(r["retirement"], retirement, "{r}");
    assert_eq!(r["release"], release, "{r}");
    assert_eq!(r["id"], "greeting");
    assert!(r["observed_revision"].is_u64(), "{r}");
    assert!(r.get("revision").is_some());
    assert!(r["quarantined"].is_array());
    assert!(r["errors"].is_array());
}

const NA: &str = "not_applicable";
const OK: &str = "completed";

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn receipts_bind_fast_swap_noop_remove_and_reinstall_to_actual_images() {
    let app = LocalPlugin::new("receipts");
    app.profile(json!([{"id":"greeting","name":"a"}]));
    app.install("a", GREETING);
    app.install("b", &GREETING.replace("Hello", "Bye"));
    let host = app.serve();
    let missing = app.run(&["load", "unapproved"], false);
    assert_eq!(missing["code"], "command_failed");
    assert_eq!(missing["details"]["stage"], "validation");
    assert_eq!(missing["details"]["published"], false);
    assert!(missing["details"]["id"].is_null());
    let plan = app.run(&["plan", "b"], true);
    let token = plan["token"].as_str().unwrap();
    let old = app.run(&["status"], true)["mapped"][0]["serial"].clone();
    let same = app.run(&["load", "a"], true);
    assert_stages(&same["receipt"], NA, NA, NA);
    assert_eq!(same["replaced"], false);
    assert_eq!(same["state"]["mapped"][0]["serial"], old);
    let b = app.run(&["load", "b", "--if-plan", token], true);
    let r = &b["receipt"];
    assert_stages(r, OK, OK, OK);
    assert!(r["revision"].is_null());
    assert_eq!(r["operation"], "load");
    assert_eq!(r["registered"], true);
    assert_eq!(r["restart_required"], false);
    assert_eq!(r["errors"], json!([]));
    assert_eq!(r["current"], b["current"]);
    assert_eq!(
        r["current"],
        app.run(&["inspect", "greeting"], true)["current"]
    );
    assert_eq!(b["selected"], "greeting");
    assert_eq!(b["replaced"], true);
    assert_eq!(b["revision"], r["revision"]);
    assert_eq!(
        app.run(&["call", "greeting", "greet", r#""Ada""#], true)["result"],
        "Bye, Ada!"
    );
    assert_eq!(
        app.run(&["load", "b", "--if-plan", token], false)["code"],
        "stale_plan"
    );
    let after = app.run(&["status"], true);
    assert_eq!(after["mapped"].as_array().unwrap().len(), 1);
    assert_ne!(after["mapped"][0]["serial"], old);
    assert_eq!(after["unmapped"], 1);
    let removed = app.run(&["remove", "greeting"], true);
    let r = &removed["receipt"];
    assert_stages(r, OK, OK, OK);
    assert_eq!(r["operation"], "remove");
    assert_eq!(r["registered"], false);
    assert!(r["current"].is_null());
    assert!(r["revision"].is_u64());
    assert_eq!(r["revision"], removed["revision"]);
    assert_eq!(removed["removed"], "greeting");
    assert_eq!(removed["state"]["mapped"], json!([]));
    assert_eq!(removed["state"]["bytes"], 0);
    assert_eq!(removed["state"]["unmapped"], 2);
    let missing = app.run(&["remove", "greeting"], false);
    assert_eq!(missing["code"], "command_failed");
    assert_stages(&missing["details"], "failed", NA, NA);
    let again = app.run(&["load", "b"], true);
    assert_stages(&again["receipt"], OK, NA, NA);
    assert_eq!(again["revision"], again["receipt"]["revision"]);
    assert_eq!(again["receipt"]["registered"], true);
    assert_eq!(again["replaced"], false);
    app.stop(host, true);
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn receipts_preserve_console_errors_and_roll_back_an_unpublished_catalog() {
    let app = LocalPlugin::new("console-receipt");
    app.profile(json!([{"id":"greeting","name":"a","disabled":true}]));
    app.install("a", GREETING);
    app.install(
        "broken",
        &GREETING.replace(
            "ctx.provide(",
            r#"
        if prefix == "Hello" {
            return Err("published_with_error: restart_required: stale_plan".into());
        }
        ctx.provide("#,
        ),
    );
    let mut child = prepared_kernel()
        .current_dir(app.path())
        .args(["console", "--plugins", "."])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(
        b"load broken\nload a\nload broken\ninspect greeting\ncall greeting greet \"Ada\"\nremove greeting\nstop\n"
    ).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let rows = BufReader::new(output.stdout.as_slice())
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
        .collect::<Vec<_>>();
    for i in [1, 3] {
        let err = &rows[i];
        assert_eq!(err["code"], "command_failed", "{rows:?}");
        assert_eq!(err["message"], err["error"]);
        assert!(
            err["error"]
                .as_str()
                .unwrap()
                .contains("published_with_error")
        );
        assert_eq!(err["details"]["registered"], i == 3);
        assert_stages(&err["details"], "failed", NA, NA);
        assert_eq!(err["details"]["restart_required"], false);
    }
    assert!(rows[1]["details"]["current"].is_null());
    assert_stages(&rows[2]["receipt"], OK, NA, NA);
    assert_eq!(rows[3]["details"]["current"], rows[4]["current"]);
    assert_eq!(rows[4]["current"]["name"], "a");
    assert_eq!(rows[5]["result"], "Hello, Ada!");
    assert_stages(&rows[6]["receipt"], OK, OK, OK);
    assert_eq!(rows[6]["state"]["mapped"], json!([]));
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn receipts_for_two_exports_have_an_exact_whole_target_revision() {
    let app = LocalPlugin::new("whole");
    app.profile(json!([{"id":"greeting", "name":"a"}]));
    let service = GREETING
        .replace(
            "#[config]",
            r#"#[service("labels")]
        pub trait Labels {
            async fn label(&self) -> Result<String>;
        }
        impl Labels for English {
            async fn label(&self) -> Result<String> { Ok(self.0.clone()) }
        }
        #[config]"#,
        )
        .replace(
            "ctx.provide(GreetingService",
            "ctx.provide(LabelsService, English(prefix.clone()))?; ctx.provide(GreetingService",
        );
    app.install("a", &service);
    app.install("b", &service.replace("Hello", "New"));
    let host = app.serve();
    let b = app.run(&["load", "b"], true);
    assert_stages(&b["receipt"], OK, OK, OK);
    assert!(b["revision"].is_u64());
    assert_eq!(b["receipt"]["revision"], b["revision"]);
    assert_eq!(b["receipt"]["observed_revision"], b["revision"]);
    let inspection = app.run(&["inspect", "greeting"], true);
    assert_eq!(inspection["current"], b["current"]);
    assert_eq!(inspection["observed_revision"], b["revision"]);
    assert_eq!(b["state"]["mapped"].as_array().unwrap().len(), 1);
    assert_eq!(
        app.run(&["call", "labels", "label", "null"], true)["result"],
        "New"
    );
    assert_eq!(
        app.run(&["call", "greeting", "greet", r#""Ada""#], true)["result"],
        "New, Ada!"
    );
    let plan = app.run(&["plan", "b"], true);
    let same = app.run(
        &["load", "b", "--if-plan", plan["token"].as_str().unwrap()],
        true,
    );
    assert_stages(&same["receipt"], NA, NA, NA);
    assert_eq!(app.run(&["plan", "b"], true)["token"], plan["token"]);
    app.stop(host, true);
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn failed_candidate_undo_retains_the_original_rejection_and_old_service() {
    let app = LocalPlugin::new("rollback-receipt");
    app.profile(json!([{"id":"greeting", "name":"a"}]));
    app.install("a", GREETING);
    app.install(
        "broken",
        &GREETING.replace(
            "ctx.provide(",
            r#"
        ctx.effect(|| Ok(|| Err("candidate undo failed".into())))?;
        if prefix == "Hello" {
            return Err("primary startup rejection".into());
        }
        ctx.provide("#,
        ),
    );
    let host = app.serve();
    let err = app.run(&["load", "broken"], false);
    assert_eq!(err["code"], "command_failed", "{err}");
    let d = &err["details"];
    assert_stages(d, "failed", NA, NA);
    assert_eq!(d["registered"], true);
    assert_eq!(d["restart_required"], true);
    assert_eq!(d["current"]["name"], "a");
    assert_eq!(d["quarantined"], json!(["greeting"]));
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("primary startup rejection"),
        "{err}"
    );
    assert!(
        d["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["stage"] == "release"
                && i["message"]
                    .as_str()
                    .unwrap()
                    .contains("candidate undo failed")),
        "{d}"
    );
    assert_eq!(
        app.run(&["inspect", "greeting"], true)["current"],
        d["current"]
    );
    assert_eq!(
        app.run(&["call", "greeting", "greet", r#""Ada""#], true)["result"],
        "Hello, Ada!"
    );
    app.stop(host, false);
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn installation_lock_covers_guarded_publication_and_retirement() {
    use std::time::{Duration, Instant};
    let app = LocalPlugin::new("guard-receipt");
    app.profile(json!([{"id":"greeting", "name":"a"}]));
    app.install(
        "a",
        &GREETING.replace(
            "ctx.provide(",
            r#"
        ctx.defer(|_| {
            std::fs::write("retiring", b"").map_err(|e| e.to_string())?;
            let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while !std::path::Path::new("resume").exists() {
                if std::time::Instant::now() > until { return Err("missing resume".into()); }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            Ok(())
        });
        ctx.provide("#,
        ),
    );
    app.install("b", &GREETING.replace("Hello", "New"));
    let host = app.serve();
    let plan = app.run(&["plan", "b"], true);
    let token = plan["token"].as_str().unwrap();
    let child = prepared_kernel()
        .current_dir(app.path())
        .args(["load", "b", "--if-plan", token, "--plugins", ".", "--json"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while !app.path().join("retiring").exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(2));
    }
    let dir = fs::File::open(app.path()).unwrap();
    let during = dir.try_lock();
    fs::write(app.path().join("resume"), "").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        matches!(during, Err(fs::TryLockError::WouldBlock)),
        "{during:?}"
    );
    dir.try_lock().unwrap();
    drop(dir);
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_stages(&doc["result"]["receipt"], OK, OK, OK);
    assert_eq!(
        app.run(&["load", "b", "--if-plan", token], false)["code"],
        "stale_plan"
    );
    app.stop(host, true);
}
