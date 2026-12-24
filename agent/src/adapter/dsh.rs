//! Keep a DSH Worker alive while Rust independently mounts and binds plugins.
#[cfg(feature = "scheduling")]
pub mod admission;
use std::collections::BTreeSet;
use std::sync::Arc;

use aios_kernel::{
    ComponentBatch, Kernel, KernelBuilder, Manifest, Service, ServiceId, StartContext, StartResult,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Capability, ForeignPlugin, Peer, WorkerChannel, WorkerCommand, start_peer};
use crate::{
    ArchivedSession, ContextEngine, Control, ControlSpec, Delegation, Hooks, ModelCompletion,
    ModelHistory, Result, SessionArchive, SessionArchiveSink, Tool, ToolCatalog,
};

struct DshRuntime;

impl Service for DshRuntime {
    const ID: ServiceId = ServiceId {
        name: "adapter.dsh.runtime",
        major: 1,
    };
    type Api = Arc<Peer>;
}

pub fn register_runtime(
    builder: &mut KernelBuilder,
    component: &'static str,
    command: WorkerCommand,
) -> Result<()> {
    register_runtime_with_channel(builder, component, command, WorkerChannel::default())
}

pub fn register_runtime_with_channel(
    builder: &mut KernelBuilder,
    component: &'static str,
    command: WorkerCommand,
    channel: WorkerChannel,
) -> Result<()> {
    channel.validate()?;
    builder.register(
        Manifest::new(component).provides::<DshRuntime>(0),
        move |ctx| start_runtime(ctx, &command, channel.clone()),
    )?;
    Ok(())
}

/// Each selected configuration identity owns one Node module cache.
#[cfg(feature = "code-update")]
pub fn register_versioned_runtime(
    builder: &mut KernelBuilder,
    component: &'static str,
    command: WorkerCommand,
) -> Result<()> {
    register_versioned_runtime_with_channel(builder, component, command, WorkerChannel::default())
}

#[cfg(feature = "code-update")]
pub fn register_versioned_runtime_with_channel(
    builder: &mut KernelBuilder,
    component: &'static str,
    command: WorkerCommand,
    channel: WorkerChannel,
) -> Result<()> {
    channel.validate()?;
    builder.register_configured(
        Manifest::new(component).provides::<DshRuntime>(0),
        move |ctx, _: &()| start_runtime(ctx, &command, channel.clone()),
    )?;
    Ok(())
}

fn start_runtime(
    ctx: &mut StartContext<'_>,
    command: &WorkerCommand,
    channel: WorkerChannel,
) -> StartResult {
    let peer = start_peer(ctx, command, None, channel)?;
    let protocol = peer.request(
        "runtime.describe",
        Value::Null,
        || false,
        |_, _| Err("no callbacks during DSH runtime setup".into()),
    )?;
    if protocol != 1 {
        return Err("unexpected DSH runtime protocol".into());
    }
    ctx.publish::<DshRuntime>(Box::new(peer))
}

struct DshArchive {
    peer: Arc<Peer>,
    instance: u64,
    consumer: String,
}

impl SessionArchiveSink for DshArchive {
    fn consumer(&self) -> &str {
        &self.consumer
    }

    fn store(&self, snapshot: &ArchivedSession) -> Result<()> {
        // Keep each IPC reply below the protocol limit even after JSON escaping.
        const CHUNK_BYTES: usize = 128 * 1024;
        let history = serde_json::to_string(&snapshot.history)?;
        let mut next = 0;
        let receipt = self.peer.request(
            "plugin.call",
            json!({
                "instance": self.instance, "method": "archive.store",
                "input": {"identity": snapshot.identity, "history_bytes": history.len()},
            }),
            || false,
            |method, args| {
                if method != "archive.read"
                    || args["offset"].as_u64() != Some(next as u64)
                    || next >= history.len()
                {
                    return Err("unauthorized session archive read".into());
                }
                let mut end = (next + CHUNK_BYTES).min(history.len());
                while !history.is_char_boundary(end) {
                    end -= 1;
                }
                let chunk = &history[next..end];
                next = end;
                Ok(json!(chunk))
            },
        )?;
        if receipt.as_str() != Some("durable") || next != history.len() {
            return Err("invalid DSH session archive receipt".into());
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct DshPlugin {
    pub component: &'static str,
    pub module: String,
    pub config: Value,
    pub dependencies: Vec<DshDependency>,
    pub capabilities: BTreeSet<Capability>,
    pub delegate_external_tools: BTreeSet<String>,
    /// Optionally export only the native tool definitions listed here.
    pub expose_tools: Option<BTreeSet<String>>,
}

/// A native provider mounted in the same Cordis context before the plug-in.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DshDependency {
    pub module: String,
    #[serde(default)]
    pub config: Value,
}

pub fn register_plugin(builder: &mut KernelBuilder, plugin: DshPlugin) -> Result<()> {
    let (manifest, start) = factory(plugin)?;
    builder.register(manifest, start)?;
    Ok(())
}

/// One provider budget for tool, catalogue, hook and in-place admissions.
/// The worker's independent limit protects all plugins sharing that process.
/// Host code may bind the native admission endpoint to the worker's control
/// link. Never acquire it a second time for an already admitted Rust call.
#[cfg(feature = "scheduling")]
pub fn register_plugin_with_channel(
    builder: &mut KernelBuilder,
    plugin: DshPlugin,
    channel: crate::channel_policy::SingleInstanceChannel,
) -> Result<()> {
    let name = plugin.component;
    let (manifest, start) = factory(plugin)?;
    builder.register(
        manifest
            .provides_named::<admission::NativeExecution>(name, 0)
            .scheduled(channel.schedule()),
        move |ctx| {
            start(ctx)?;
            ctx.publish_named::<admission::NativeExecution>(name, Box::new(()))
        },
    )?;
    Ok(())
}

/// Tools invoked through the Rust service boundary. Each slot refers to a
/// separate mounted DSH context in the same negotiated worker. This does
/// not grant control over other calls made privately within that worker.
#[cfg(feature = "scheduling")]
pub fn register_tool_replicas(
    builder: &mut KernelBuilder,
    plugin: DshPlugin,
    channel: crate::channel_policy::ReplicaChannel,
) -> Result<()> {
    if !plugin.capabilities.contains(&Capability::Tool)
        || plugin
            .capabilities
            .iter()
            .any(|cap| !matches!(cap, Capability::Tool | Capability::CancellableTool))
    {
        return Err(aios_kernel::ScheduleError::Unsupported.into());
    }
    // Validate configuration and dependencies through the same path as
    // the unreplicated plugin before publishing the manifest.
    let (manifest, _) = factory(plugin.clone())?;
    let schedule = channel.schedule();
    builder.register(manifest.scheduled(schedule), move |ctx| {
        let mut ids = BTreeSet::new();
        let mut handlers = Vec::new();
        for _ in 0..schedule.replicas() {
            let (peer, instance, _) = mount(ctx, &plugin, Some(&mut ids))?;
            handlers.push(ForeignPlugin {
                peer,
                instance: Some(instance),
                capabilities: plugin.capabilities.clone(),
                context: None,
                controls: Vec::new(),
                turn_tools: None,
                delegate_tools: BTreeSet::new(),
                delegate_external_tools: BTreeSet::new(),
            });
        }
        let name = Some(plugin.component);
        let handlers = Arc::new(handlers);
        let catalog = handlers.clone();
        ctx.provide_factory::<ToolCatalog>(name, move |i| Ok(Box::new(catalog[i].clone())))?;
        ctx.provide_factory::<Tool>(name, move |i| Ok(Box::new(handlers[i].clone())))
    })?;
    Ok(())
}

pub fn install_plugin(kernel: &Kernel, plugin: DshPlugin) -> Result<()> {
    let (manifest, start) = factory(plugin)?;
    let mut batch = ComponentBatch::new();
    batch.register(manifest, start)?;
    kernel.register_components(batch)?;
    Ok(())
}

// Register each cleanup as soon as its mount succeeds. If a later mount
// fails, normal activation rollback releases the already installed handlers.
fn mount(
    ctx: &mut StartContext<'_>,
    plugin: &DshPlugin,
    live: Option<&mut BTreeSet<u64>>,
) -> Result<(Arc<Peer>, u64, Value)> {
    let peer = ctx.with_dependency::<DshRuntime, _>(|peer, _| peer.clone())?;
    let mounted = peer.request(
        "plugin.mount",
        json!({
            "module": plugin.module,
            "config": plugin.config,
            "dependencies": plugin.dependencies,
            "capabilities": plugin.capabilities,
            "expose_tools": plugin.expose_tools,
        }),
        || false,
        |_, _| Err("no callbacks during DSH plugin setup".into()),
    )?;
    let instance = mounted["instance"]
        .as_u64()
        .ok_or("missing DSH plugin instance")?;
    // Do not register a second teardown of the first live mount on rollback.
    if live.is_some_and(|ids| !ids.insert(instance)) {
        return Err("DSH worker reused a live mount identifier".into());
    }
    let cleanup = peer.clone();
    let peer = peer.for_plugin(plugin.component);
    ctx.defer(move |_| cleanup.release_instance(instance));
    let capabilities: BTreeSet<Capability> =
        serde_json::from_value(mounted["capabilities"].clone())?;
    if capabilities != plugin.capabilities {
        return Err(format!(
            "{} advertised a different DSH capability set",
            plugin.component
        )
        .into());
    }
    Ok((peer, instance, mounted))
}

pub(super) fn factory(
    plugin: DshPlugin,
) -> Result<(
    Manifest,
    impl for<'a> Fn(&mut StartContext<'a>) -> StartResult + Send + Sync + 'static,
)> {
    let tools = plugin.capabilities.contains(&Capability::Tool);
    let control = plugin.capabilities.contains(&Capability::Control);
    let context_engine = plugin.capabilities.contains(&Capability::ContextEngine);
    let model_switch = plugin
        .capabilities
        .contains(&Capability::ContextModelSwitch);
    let overflow = plugin.capabilities.contains(&Capability::ContextCompaction);
    let context_capabilities = [
        Capability::ContextEngine,
        Capability::ContextCommit,
        Capability::ContextCompaction,
        Capability::ContextManualCompaction,
        Capability::ContextModelCompletion,
        Capability::ContextModelSwitch,
    ];
    if context_capabilities
        .iter()
        .any(|capability| plugin.capabilities.contains(capability))
        && !(plugin.capabilities.len() == 5 + usize::from(model_switch)
            && context_engine
            && control
            && plugin.capabilities.contains(&Capability::ContextCommit)
            && plugin
                .capabilities
                .contains(&Capability::ContextModelCompletion)
            && (overflow
                || (!model_switch
                    && plugin
                        .capabilities
                        .contains(&Capability::ContextManualCompaction))))
    {
        return Err("invalid DSH context compaction capability declaration".into());
    }
    let delegation = plugin.capabilities.contains(&Capability::ToolDelegation);
    let background = plugin
        .capabilities
        .contains(&Capability::BackgroundDelegation);
    let background_control = plugin.capabilities.contains(&Capability::BackgroundControl);
    let background_inbox = plugin.capabilities.contains(&Capability::BackgroundInbox);
    let session_archive = plugin.capabilities.contains(&Capability::SessionArchive);
    if session_archive
        && (plugin.capabilities.len() != 1
            || plugin.module != "@deepseek-ai/dsh-session-persistence-jsonl"
            || !plugin.dependencies.is_empty())
    {
        return Err("invalid DSH session archive declaration".into());
    }
    let session_events = plugin.capabilities.contains(&Capability::SessionTurnEvents);
    if session_events && plugin.capabilities.len() != 1 {
        return Err("DSH settled session observer requires a separate plugin group".into());
    }
    let hooks = plugin.capabilities.iter().any(|item| {
        matches!(
            item,
            Capability::BeforeTool
                | Capability::GuardTool
                | Capability::AroundTool
                | Capability::AfterTool
                | Capability::SessionWorkspace
                | Capability::SessionTurnEvents
        )
    });
    if !(tools || hooks || control || session_archive)
        || plugin.capabilities.iter().any(|item| {
            !matches!(
                item,
                Capability::Tool
                    | Capability::ToolDelegation
                    | Capability::BackgroundDelegation
                    | Capability::BackgroundControl
                    | Capability::BackgroundInbox
                    | Capability::CancellableTool
                    | Capability::BeforeTool
                    | Capability::GuardTool
                    | Capability::AroundTool
                    | Capability::AfterTool
                    | Capability::SessionWorkspace
                    | Capability::SessionTurnEvents
                    | Capability::SessionArchive
                    | Capability::Control
                    | Capability::ContextEngine
                    | Capability::ContextCommit
                    | Capability::ContextCompaction
                    | Capability::ContextManualCompaction
                    | Capability::ContextModelCompletion
                    | Capability::ContextModelSwitch
            )
        })
        || (plugin.capabilities.contains(&Capability::CancellableTool) && !tools)
        || (plugin.capabilities.contains(&Capability::SessionWorkspace) && !tools)
        || (delegation && (!tools || plugin.capabilities.contains(&Capability::SessionWorkspace)))
        || (background && !delegation)
        || ((background_control || background_inbox)
            && (!tools || plugin.capabilities.contains(&Capability::SessionWorkspace)))
        || plugin
            .expose_tools
            .as_ref()
            .is_some_and(|names| !tools || names.is_empty() || names.iter().any(String::is_empty))
        || (!plugin.delegate_external_tools.is_empty() && !delegation)
        || plugin.delegate_external_tools.iter().any(String::is_empty)
    {
        return Err("invalid DSH capability declaration".into());
    }
    let mut manifest = Manifest::new(plugin.component).requires::<DshRuntime>(0);
    if delegation {
        manifest = manifest.requires::<Delegation>(0);
    }
    if tools {
        manifest = manifest
            .provides_named::<Tool>(plugin.component, 0)
            .provides_named::<ToolCatalog>(plugin.component, 0);
    }
    if hooks {
        manifest = manifest.provides_named::<Hooks>(plugin.component, 0);
    }
    if session_archive {
        manifest = manifest.provides_named::<SessionArchive>(plugin.component, 0);
    }
    if control {
        manifest = manifest.provides_named::<Control>(plugin.component, 0);
    }
    if context_engine {
        manifest = manifest
            .provides_named::<ContextEngine>(plugin.component, 0)
            .requires::<ModelCompletion>(0);
    }
    if model_switch {
        manifest = manifest.requires::<ModelHistory>(0);
    }
    Ok((manifest, move |ctx: &mut StartContext<'_>| {
        let (peer, instance, mounted) = mount(ctx, &plugin, None)?;
        let capabilities = plugin.capabilities.clone();
        if session_archive {
            let consumer = mounted["consumer"]
                .as_str()
                .filter(|consumer| !consumer.is_empty())
                .ok_or("missing DSH session archive destination identity")?;
            return ctx.publish_named::<SessionArchive>(
                plugin.component,
                Box::new(DshArchive {
                    peer,
                    instance,
                    consumer: consumer.to_owned(),
                }),
            );
        }
        let controls = if control {
            let specs: Vec<ControlSpec> = serde_json::from_value(mounted["controls"].clone())?;
            if specs.is_empty() {
                return Err("DSH adapter declared control operations without descriptors".into());
            }
            specs
        } else {
            Vec::new()
        };
        let context = context_engine
            .then(|| serde_json::from_value(mounted["context"].clone()))
            .transpose()?;
        let service = ForeignPlugin {
            peer,
            capabilities,
            instance: Some(instance),
            context,
            controls,
            turn_tools: None,
            delegate_tools: BTreeSet::new(),
            delegate_external_tools: plugin.delegate_external_tools.clone(),
        };
        if tools {
            ctx.publish_named::<ToolCatalog>(plugin.component, Box::new(service.clone()))?;
            ctx.publish_named::<Tool>(plugin.component, Box::new(service.clone()))?;
        }
        if hooks {
            ctx.publish_named::<Hooks>(plugin.component, Box::new(service.clone()))?;
        }
        if context_engine {
            ctx.publish_named::<ContextEngine>(plugin.component, Box::new(service.clone()))?;
        }
        if control {
            ctx.publish_named::<Control>(plugin.component, Box::new(service))?;
        }
        Ok(())
    }))
}
