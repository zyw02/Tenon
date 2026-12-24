//! Opt-in bridge for a single text tool and its own post-tool hook.
//! The Agent uses its existing catalog, executor, policy and session manager.
use crate::{Artifact, HookPort, Host, Reply, Request, ToolPort};
use aios_agent::{
    Cancelled, HookContext, HookProvider, Hooks, Result, Tool, ToolCall, ToolCatalog, ToolListing,
    ToolOutcome, ToolProvider, ToolSpec,
};
use aios_kernel::{AssemblyError, KernelBuilder, Manifest};
use serde_json::{Value, json};

struct Listing(&'static str);
impl ToolListing for Listing {
    #[cfg(feature = "shared-runtime")]
    fn cooperative_listing(&self) -> bool {
        true
    }

    fn list(&self) -> Result<Vec<ToolSpec>> {
        Ok(vec![ToolSpec {
            name: self.0.into(),
            description: "Process a text input".into(),
            input_schema: json!({"type":"object","properties":{"text":{"type":"string"}},
                "required":["text"],"additionalProperties":false}),
            timeout_ms: None,
            cooperative_cancel: true,
        }])
    }
}

struct TextTool(&'static str, ToolPort);
impl TextTool {
    fn request(&self, call: &ToolCall) -> Result<Request> {
        if call.name != self.0 || call.arguments.as_object().is_none_or(|a| a.len() != 1) {
            return Err("unsupported tool or arguments".into());
        }
        let text = call.arguments["text"]
            .as_str()
            .ok_or("expected text")?
            .to_owned();
        Ok(Request {
            text,
            call_id: call.id.clone(),
        })
    }
    fn outcome(call: &ToolCall, reply: Reply) -> Result<ToolOutcome> {
        if reply.call_id != call.id {
            return Err("wrong plugin call id".into());
        }
        Ok(ToolOutcome {
            data: Value::String(reply.text),
            failed: false,
            code: None,
        })
    }
}

impl ToolProvider for TextTool {
    #[cfg(feature = "shared-runtime")]
    fn async_tool(&self) -> Option<&dyn aios_agent::AsyncTool> {
        Some(self)
    }

    fn execute(&self, call: ToolCall, cancelled: &Cancelled<'_>) -> Result<ToolOutcome> {
        let reply = self.1.call_cancellable(self.request(&call)?, cancelled)?;
        Self::outcome(&call, reply)
    }
}

#[cfg(feature = "shared-runtime")]
impl aios_agent::AsyncTool for TextTool {
    fn execute_async<'a>(
        &'a self,
        call: ToolCall,
        cancelled: &'a std::sync::atomic::AtomicBool,
    ) -> aios_kernel::ServiceFuture<'a, Result<ToolOutcome>> {
        Box::pin(async move {
            if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                return Err("turn cancelled".into());
            }
            let reply = self.1.call_async(self.request(&call)?).await?;
            Self::outcome(&call, reply)
        })
    }
}

struct PostHook(&'static str, HookPort);
impl HookProvider for PostHook {
    fn wraps_model(&self) -> bool {
        false
    }

    fn wraps_tool(&self) -> bool {
        false
    }

    fn after_tool(
        &self,
        _: &HookContext,
        call: &ToolCall,
        output: &ToolOutcome,
    ) -> Result<Option<ToolOutcome>> {
        if call.name != self.0 || output.failed {
            return Ok(None);
        }
        let text = output
            .data
            .as_str()
            .ok_or("unsupported non-text result")?
            .to_owned();
        let reply = self.1.after(Reply {
            text,
            call_id: call.id.clone(),
        })?;
        if reply.call_id != call.id {
            return Err("wrong hook call id".into());
        }
        Ok(Some(ToolOutcome {
            data: Value::String(reply.text),
            ..output.clone()
        }))
    }
}

impl Host {
    /// Register factories only. The host loads code when AgentLayout selects it.
    pub fn register_agent_text_tool(
        &self,
        builder: &mut KernelBuilder,
        name: &'static str,
        after: bool,
    ) -> std::result::Result<(), AssemblyError> {
        let mut m = Manifest::new(name)
            .provides_named::<ToolCatalog>(name, 0)
            .provides_named::<Tool>(name, 0);
        if after {
            m = m.provides_named::<Hooks>(name, 0);
        }
        let host = self.clone();
        builder.register_configured::<Artifact>(m, move |ctx, image| {
            let instance = host.prepare(ctx, image, after)?;
            ctx.publish_named::<ToolCatalog>(name, Box::new(Listing(name)))?;
            ctx.publish_named::<Tool>(name, Box::new(TextTool(name, ToolPort(instance.clone()))))?;
            if after {
                ctx.publish_named::<Hooks>(name, Box::new(PostHook(name, HookPort(instance))))?;
            }
            Ok(())
        })
    }
}
