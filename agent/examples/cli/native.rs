//! Trusted deployment boundary. This module lives in the opt-in executable,
//! outside both the unsafe-free microkernel and the Agent library.
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::Agent;
use aios_agent::adapter::Capability;
use aios_agent::code_update::Source;
use aios_agent::{
    Cancelled, Gate, HookContext, HookProvider, Hooks, Result, Tool, ToolCall, ToolCatalog,
    ToolInvocation, ToolListing, ToolOutcome, ToolProvider, ToolSpec,
};
use aios_kernel::Manifest;
use aios_native::{Instance, Loader};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    trusted_dir: PathBuf,
    max_image_bytes: Option<u64>,
    max_live_per_id: Option<usize>,
    lifecycle_timeout_ms: Option<u64>,
    #[serde(default)]
    plugins: Vec<Plugin>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Plugin {
    id: String,
    capabilities: BTreeSet<Capability>,
    #[serde(default)]
    config: Value,
}

#[derive(Clone)]
pub(super) struct Runtime {
    dir: PathBuf,
    loader: Loader,
}

impl Runtime {
    pub(super) fn check_detached(&self, id: &str) -> Result<()> {
        Ok(self.loader.check_detached(id)?)
    }

    pub(super) fn inspect(&self, mut report: Value) -> Value {
        let state = self.loader.report();
        let mut mappings = Vec::new();
        for entry in state.live {
            if entry.quarantine.is_some() {
                report["restart_required"]
                    .as_array_mut()
                    .expect("code report")
                    .push(json!(self.dir.join(format!("{}.so", entry.id))));
            }
            mappings.push(json!({
                "id":entry.id, "sha256":entry.digest, "serial":entry.serial,
                "inode":entry.inode, "bytes":entry.bytes,
                "retiring":entry.retiring, "quarantine":entry.quarantine
            }));
        }
        report["native"] = json!({
            "images":mappings,"unmapped":state.unmapped,
            "image_bytes":state.bytes,"max_image_bytes":state.limit
        });
        report
    }
}

impl Agent {
    pub(super) fn configure_native(&mut self, settings: Value) -> Result<()> {
        let settings: Settings = serde_json::from_value(settings)?;
        let dir = settings.trusted_dir;
        if !dir.is_absolute()
            || !dir.is_dir()
            || dir.canonicalize()? != dir
            || dir.metadata()?.permissions().mode() & 0o022 != 0
        {
            return Err("native plugins require a private canonical trusted directory".into());
        }
        let loader = Loader::new(
            settings.max_image_bytes.unwrap_or(32 * 1024 * 1024),
            settings.max_live_per_id.unwrap_or(3),
            Duration::from_millis(settings.lifecycle_timeout_ms.unwrap_or(5000)),
        )?;
        self.code.use_native_budget(loader.clone());
        self.native = Some(Runtime { dir, loader });
        for plugin in settings.plugins {
            self.install_native(plugin)?;
        }
        Ok(())
    }

    pub(super) fn install_native(&mut self, plugin: Plugin) -> Result<Value> {
        let runtime = self
            .native
            .clone()
            .ok_or("unsupported: no trusted native directory configured")?;
        let Plugin {
            id,
            capabilities,
            config,
        } = plugin;
        if capabilities.is_empty()
            || capabilities.iter().any(|cap| {
                !matches!(
                    cap,
                    Capability::Tool
                        | Capability::BeforeTool
                        | Capability::GuardTool
                        | Capability::AfterTool
                )
            })
        {
            return Err("unsupported native capability".into());
        }
        let config = serde_json::to_vec(&config)?;
        // Agent::install checks the restricted id alphabet before this callback.
        self.install(id.clone(), false, move |kernel, binding| {
            let path = runtime.dir.join(format!("{id}.so"));
            let tools = capabilities.contains(&Capability::Tool);
            let hooks = capabilities.iter().any(|cap| *cap != Capability::Tool);
            let mut manifest = Manifest::new(binding.component);
            let address = binding.address;
            if tools {
                manifest = manifest
                    .provides_named::<ToolCatalog>(address, 0)
                    .provides_named::<Tool>(address, 0);
            }
            if hooks {
                manifest = manifest.provides_named::<Hooks>(address, 0);
            }
            let source =
                Source::install_library(kernel, manifest, path, move |ctx, file, digest| {
                    // SAFETY: the operator opts in to an audited directory of SDK v1
                    // artifacts. The control protocol cannot supply a path or bytes.
                    // A verified snapshot (also on rollback) supplies the digest, and
                    // the loader seals and rechecks it before running any initializer.
                    let instance = Arc::new(unsafe {
                        runtime.loader.load(&id, file, digest, config.clone())?
                    });
                    let cleanup = instance.clone();
                    ctx.defer(move |_| Ok(cleanup.shutdown()?));
                    let service = Service {
                        instance,
                        capabilities: capabilities.clone(),
                    };
                    let claims: BTreeSet<Capability> = service.probe("describe")?;
                    if claims != capabilities {
                        return Err("native capability mismatch".into());
                    }
                    if tools {
                        let specs: Vec<ToolSpec> = service.probe("tool.list")?;
                        if specs.is_empty() || specs.iter().any(|s| s.name.is_empty()) {
                            return Err("native tool catalog is empty or unnamed".into());
                        }
                        ctx.publish_named::<ToolCatalog>(address, Box::new(Catalog(specs)))?;
                        ctx.publish_named::<Tool>(address, Box::new(service.clone()))?;
                    }
                    if hooks {
                        ctx.publish_named::<Hooks>(address, Box::new(service))?;
                    }
                    Ok(())
                })?;
            Ok(Some(source))
        })
    }
}

struct Catalog(Vec<ToolSpec>);

impl ToolListing for Catalog {
    fn list(&self) -> Result<Vec<ToolSpec>> {
        Ok(self.0.clone())
    }
}

#[derive(Clone)]
struct Service {
    instance: Arc<Instance>,
    capabilities: BTreeSet<Capability>,
}

impl Service {
    fn probe<T: DeserializeOwned>(&self, method: &str) -> Result<T> {
        Ok(serde_json::from_slice(
            &self.instance.probe(method, b"null".to_vec())?,
        )?)
    }

    fn invoke<T: DeserializeOwned>(
        &self,
        method: &str,
        value: &impl Serialize,
        cancelled: &Cancelled<'_>,
    ) -> Result<T> {
        let bytes = self
            .instance
            .call(method, serde_json::to_vec(value)?, cancelled)?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}

impl ToolProvider for Service {
    fn execute(&self, call: ToolCall, cancelled: &Cancelled<'_>) -> Result<ToolOutcome> {
        self.invoke("tool.execute", &call, cancelled)
    }
}

impl HookProvider for Service {
    fn wraps_model(&self) -> bool {
        false
    }

    fn wraps_tool(&self) -> bool {
        false
    }

    fn before_tool(&self, context: &HookContext, call: &ToolCall) -> Result<Gate<Value>> {
        if !self.capabilities.contains(&Capability::BeforeTool) {
            return Ok(Gate::Pass);
        }
        self.invoke(
            "hook.before_tool",
            &json!({"context":context,"call":call}),
            &|| false,
        )
    }

    fn guard_tool(&self, invocation: &ToolInvocation<'_>) -> Result<Option<ToolOutcome>> {
        if !self.capabilities.contains(&Capability::GuardTool) {
            return Ok(None);
        }
        self.invoke(
            "hook.guard_tool",
            &json!({"context":invocation.context,"call":invocation.call,
            "tools":invocation.tools}),
            invocation.cancelled,
        )
    }

    fn after_tool(
        &self,
        context: &HookContext,
        call: &ToolCall,
        outcome: &ToolOutcome,
    ) -> Result<Option<ToolOutcome>> {
        if !self.capabilities.contains(&Capability::AfterTool) {
            return Ok(None);
        }
        self.invoke(
            "hook.after_tool",
            &json!({"context":context,"call":call,"outcome":outcome}),
            &|| false,
        )
    }
}
