//! Static equivalent of the independently delivered counter tool/guard.
//! Included only in the research copy of the command-line program.
use aios_agent::{
    Cancelled, HookProvider, Hooks, Result, Tool, ToolCall, ToolCatalog, ToolInvocation,
    ToolListing, ToolOutcome, ToolProvider, ToolSpec,
};
use aios_kernel::{KernelBuilder, Manifest};
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Default)]
struct Counter(AtomicU64);
impl ToolListing for Counter {
    fn list(&self) -> Result<Vec<ToolSpec>> {
        Ok(vec![ToolSpec {
            name: "echo".into(),
            description: "Return the plugin version and call count".into(),
            input_schema: json!({"type":"object","properties":{"text":{"type":"string"}}}),
            timeout_ms: None,
            cooperative_cancel: true,
        }])
    }
}
impl ToolProvider for Counter {
    fn execute(&self, call: ToolCall, cancelled: &Cancelled<'_>) -> Result<ToolOutcome> {
        if cancelled() {
            return Err("cancelled".into());
        }
        if call.name != "echo" {
            return Err("unsupported".into());
        }
        let calls = self.0.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(ToolOutcome {
            failed: false,
            data: json!({"version":"v2","calls":calls}),
            code: None,
        })
    }
}
impl HookProvider for Counter {
    fn guard_tool(&self, invocation: &ToolInvocation<'_>) -> Result<Option<ToolOutcome>> {
        Ok(
            (invocation.call.arguments["text"] == "blocked").then(|| ToolOutcome {
                failed: true,
                data: json!("blocked by counter"),
                code: None,
            }),
        )
    }
}
pub fn register(builder: &mut KernelBuilder) -> Result<()> {
    const ID: &str = "counter";
    builder.register(
        Manifest::new(ID)
            .provides_named::<ToolCatalog>(ID, 0)
            .provides_named::<Tool>(ID, 0)
            .provides_named::<Hooks>(ID, 0),
        |ctx| {
            ctx.publish_named::<ToolCatalog>(ID, Box::new(Counter::default()))?;
            ctx.publish_named::<Tool>(ID, Box::new(Counter::default()))?;
            ctx.publish_named::<Hooks>(ID, Box::new(Counter::default()))
        },
    )?;
    Ok(())
}
