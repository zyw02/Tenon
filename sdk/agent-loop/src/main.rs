//! Minimal integration. The stress client lives separately under examples/.
use aios_ptc::{
    contracts::*,
    product::{Product, manifests},
};
use plugin_sdk::prelude::*;

fn main() -> Result<()> {
    aios_ptc::product::runtime()?.block_on(demo())
}

async fn demo() -> Result<()> {
    let root = std::env::args()
        .nth(1)
        .ok_or("expected the inventory directory or --manifest")?;
    if root == "--manifest" {
        println!("{}", serde_json::to_string_pretty(&manifests()?)?);
        return Ok(());
    }
    let kernel = Product::new(root.into()).mount().await?;
    let handle = kernel
        .service::<AgentsService>("demo")
        .ok_or("agent not mounted")?;
    let agents = AgentsService::bind(&handle);
    let session = agents.create()?;
    let driver = kernel
        .service::<AgentLoopService>("demo")
        .ok_or("agent-loop not mounted")?;
    let turn = AgentLoopService::bind(&driver)
        .followup(
            session,
            Order {
                ticket: 0,
                parts: 10,
                price: true,
            },
        )
        .await?;
    println!("{}", serde_json::to_string_pretty(&turn)?);
    let _ = kernel.close_scope("demo");
    let report = kernel
        .collect_scope_retired("demo", std::time::Duration::from_secs(2))
        .ok_or("missing scope")?;
    if report.pending != 0
        || report
            .cleaned
            .iter()
            .any(|r| !r.failures.is_empty() || !r.task_failures.is_empty())
    {
        return Err("incomplete plugin cleanup".into());
    }
    Ok(())
}
