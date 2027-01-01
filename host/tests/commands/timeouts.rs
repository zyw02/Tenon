use super::*;

const PROBE: &str = r#"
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
    app.install("probe", PROBE);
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
