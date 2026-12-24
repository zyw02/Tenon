use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use aios_agent::adapter::reload::{Reloadable, WorkerEntry};
use aios_agent::adapter::{self, Adapter, Capability, WorkerChannel, WorkerCommand, dsh};
use aios_agent::code_update::{CodeUpdates, Settings, Source, Versions};
use aios_agent::composition::{AgentLayout, Binding};
use aios_agent::http_model::ChatModel;
use aios_agent::{
    AgentEntry, Cancelled, CompletePrevious, CompleteText, ContextModelRoute, ControlCaller,
    ControlRequest, Entry, Inference, MODEL_HISTORY_COMPONENT, Model, ModelCompletion,
    ModelHistory, ModelTransportGate, Result, SteeringReceipt, TextCompletion,
    TextCompletionRequest, Ticket, Tool, ToolCall, ToolCatalog, ToolListing, ToolOutcome,
    ToolProvider, ToolSpec, register_native,
};
use aios_kernel::{
    CallContext, CallError, ComponentSelection, Kernel, KernelBuilder, Manifest, RegistrySnapshot,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[cfg(all(feature = "native-plugins", target_os = "linux", target_env = "gnu"))]
mod native;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[cfg(feature = "scheduling")]
    blocking_pool: Option<BlockingConfig>,
    #[cfg(feature = "async-http")]
    async_runtime: Option<AsyncConfig>,
    version: u32,
    agent: String,
    state: PathBuf,
    model: ModelConfig,
    #[serde(default)]
    models: BTreeMap<String, ModelConfig>,
    initial_profile: String,
    profiles: BTreeMap<String, Profile>,
    #[serde(default)]
    workers: Vec<WorkerConfig>,
    native: Option<Value>,
    dsh: Option<DshConfig>,
    #[serde(default)]
    code_update: Settings,
}

#[cfg(feature = "async-http")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AsyncConfig {
    workers: Option<std::num::NonZeroUsize>,
    max_in_flight: std::num::NonZeroUsize,
}

#[cfg(feature = "scheduling")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BlockingConfig {
    workers: std::num::NonZeroUsize,
    queue_capacity: usize,
    queue_bytes: usize,
    timeout_ms: Option<std::num::NonZeroU64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelConfig {
    endpoint: String,
    name: String,
    prompt_token_budget: Option<u64>,
    completion_provider: Option<String>,
    api_key_env: Option<String>,
    #[serde(default)]
    completion_reasoning_effort: bool,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    driver: String,
    model: Option<String>,
    context_engine: Option<String>,
    session_archive: Option<String>,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    hooks: Vec<String>,
    #[serde(default)]
    controls: Vec<String>,
    #[serde(default)]
    retain_dsh_runtime: bool,
}

struct ProfileBindings {
    driver: Binding,
    model: &'static str,
    context_engine: Option<Binding>,
    session_archive: Option<Binding>,
    tools: Vec<Binding>,
    hooks: Vec<Binding>,
    controls: Vec<Binding>,
    use_dsh: bool,
}

impl ProfileBindings {
    fn components(&self) -> impl Iterator<Item = &'static str> + '_ {
        std::iter::once(&self.driver)
            .chain(&self.tools)
            .chain(&self.hooks)
            .chain(&self.controls)
            .chain(&self.context_engine)
            .chain(&self.session_archive)
            .map(|binding| binding.component)
    }

    fn publish(
        &self,
        kernel: &Kernel,
        scope: &str,
        snapshot: Option<&RegistrySnapshot>,
        base: &[ComponentSelection<'static>],
        code: &Versions,
    ) -> Result<u64> {
        let mut base = base.to_vec();
        base.push(ComponentSelection::new(self.model));
        if self.use_dsh {
            base.push(code.dsh_runtime());
        }
        AgentLayout {
            driver: self.driver,
            tools: &self.tools,
            hooks: &self.hooks,
            context_engine: self.context_engine,
            base: &base,
        }
        .apply_with_code(
            kernel,
            scope,
            snapshot,
            &self.controls,
            self.session_archive,
            code,
        )
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerConfig {
    id: String,
    #[serde(default)]
    channel: WorkerChannel,
    program: PathBuf,
    args: Vec<String>,
    #[serde(default)]
    env: Vec<(String, String)>,
    capabilities: BTreeSet<Capability>,
    #[serde(default)]
    delegate_external_tools: BTreeSet<String>,
    timeout_ms: Option<u64>,
    reload: Option<WorkerEntry>,
}

impl WorkerConfig {
    fn into_adapter(self, binding: Binding) -> Result<Adapter> {
        let timeout = self.timeout_ms.unwrap_or(15_000);
        if timeout == 0 {
            return Err("plugin worker timeout must be positive".into());
        }
        Ok(Adapter {
            component: binding.component,
            binding: binding.address,
            capabilities: self.capabilities,
            delegate_external_tools: self.delegate_external_tools,
            command: WorkerCommand {
                program: self.program,
                args: self.args,
                env: self.env,
                timeout: Duration::from_millis(timeout),
            },
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DshConfig {
    #[serde(default)]
    channel: WorkerChannel,
    program: PathBuf,
    adapter: String,
    root: String,
    plugins: Vec<DshPluginConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DshPluginConfig {
    id: String,
    module: String,
    #[serde(default)]
    config: Value,
    #[serde(default)]
    dependencies: Vec<dsh::DshDependency>,
    capabilities: BTreeSet<Capability>,
    #[serde(default)]
    delegate_external_tools: BTreeSet<String>,
    expose_tools: Option<BTreeSet<String>>,
    #[serde(default)]
    reloadable: bool,
}

impl DshPluginConfig {
    fn into_plugin(self, binding: Binding) -> dsh::DshPlugin {
        dsh::DshPlugin {
            component: binding.component,
            module: self.module,
            config: self.config,
            dependencies: self.dependencies,
            capabilities: self.capabilities,
            delegate_external_tools: self.delegate_external_tools,
            expose_tools: self.expose_tools,
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Submit {
        session: String,
        key: String,
        input: String,
    },
    Follow {
        ticket: Ticket,
    },
    Steer {
        ticket: Ticket,
        key: String,
        input: String,
    },
    FollowSteering {
        receipt: SteeringReceipt,
    },
    Cancel {
        ticket: Ticket,
    },
    Reset {
        session: String,
    },
    Compact {
        session: String,
        instructions: Option<String>,
    },
    ListControls,
    InvokeControl {
        session: Option<String>,
        request: ControlRequest,
    },
    Activate {
        profile: String,
    },
    InstallWorker {
        worker: WorkerConfig,
    },
    InstallNative {
        plugin: Value,
    },
    InstallDshPlugin {
        plugin: DshPluginConfig,
    },
    Assemble {
        expected_revision: u64,
        layout: Profile,
    },
    Uninstall {
        id: String,
    },
    ReloadCode {
        expected_revision: u64,
    },
    RollbackCode {
        expected_revision: u64,
    },
    InspectCode,
    InspectScheduling,
    Inspect,
}

struct TextMetrics;

impl ToolListing for TextMetrics {
    #[cfg(feature = "async-turns")]
    fn cooperative_listing(&self) -> bool {
        true
    }

    fn list(&self) -> Result<Vec<ToolSpec>> {
        Ok(vec![ToolSpec {
            name: "aios_text_metrics".into(),
            description: "Count words and Unicode characters in text".into(),
            input_schema: json!({
                "type":"object", "required":["text"], "additionalProperties":false,
                "properties":{"text":{"type":"string"}},
            }),
            timeout_ms: None,
            cooperative_cancel: false,
        }])
    }
}

#[cfg(feature = "async-turns")]
impl aios_agent::AsyncTool for TextMetrics {
    fn execute_async<'a>(
        &'a self,
        call: ToolCall,
        cancelled: &'a std::sync::atomic::AtomicBool,
    ) -> aios_kernel::ServiceFuture<'a, Result<ToolOutcome>> {
        Box::pin(async move {
            self.execute(call, &|| {
                cancelled.load(std::sync::atomic::Ordering::Acquire)
            })
        })
    }
}

impl ToolProvider for TextMetrics {
    #[cfg(feature = "async-turns")]
    fn async_tool(&self) -> Option<&dyn aios_agent::AsyncTool> {
        Some(self)
    }

    fn execute(&self, call: ToolCall, _cancelled: &Cancelled<'_>) -> Result<ToolOutcome> {
        let Some(text) = call.arguments["text"].as_str() else {
            return Ok(ToolOutcome::denied(
                "aios_text_metrics requires text".into(),
            ));
        };
        Ok(ToolOutcome {
            failed: false,
            data: json!({"words":text.split_whitespace().count(),"characters":text.chars().count()}),
            code: None,
        })
    }
}

struct Agent {
    scope: String,
    kernel: Arc<Kernel>,
    profiles: BTreeMap<String, Profile>,
    models: BTreeMap<String, &'static str>,
    bindings: BTreeMap<String, Binding>,
    installed: BTreeSet<String>,
    dsh_bindings: BTreeSet<&'static str>,
    dsh_configured: bool,
    base: Vec<ComponentSelection<'static>>,
    active: Option<ProfileBindings>,
    code: CodeUpdates,
    #[cfg(all(feature = "native-plugins", target_os = "linux", target_env = "gnu"))]
    native: Option<native::Runtime>,
    reaper: Option<std::thread::JoinHandle<()>>,
    #[cfg(feature = "async-http")]
    _runtime: Option<tokio::runtime::Runtime>,
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.kernel.close_scope(&self.scope);
        if let Some(reaper) = self.reaper.take() {
            reaper.thread().unpark();
            let _ = reaper.join();
        }
        // Finish worker shutdown and release code leases before process exit.
        let report = self.kernel.collect_retired(Duration::from_secs(2));
        for assembly in report.cleaned {
            for failure in assembly.failures {
                eprintln!("Agent plugin cleanup failed: {failure:?}");
            }
        }
        if report.pending > 0 {
            eprintln!("Agent exited with {} pending retirements", report.pending);
        }
    }
}

impl Agent {
    fn start(config: Config) -> Result<Self> {
        if config.version != 1 || config.agent.is_empty() || config.profiles.len() > 64 {
            return Err("invalid Agent configuration version, identifier or profile count".into());
        }
        let mut builder = KernelBuilder::with_service_channels();
        let width = aios_kernel::ScopeLimits::default().background_tasks;
        #[cfg(feature = "async-http")]
        let mut runtime = None;
        #[cfg(feature = "async-http")]
        if config.async_runtime.is_some() && config.blocking_pool.is_none() {
            return Err("async_runtime requires a bounded queue in blocking_pool".into());
        }
        #[cfg(feature = "scheduling")]
        if let Some(pool) = config.blocking_pool {
            let queue = aios_kernel::QueueLimits::new(pool.queue_capacity, pool.queue_bytes)?;
            let mut limits = aios_kernel::BlockingLimits::new(pool.workers, queue);
            if let Some(timeout) = pool.timeout_ms {
                limits = limits.with_timeout(Duration::from_millis(timeout.get()));
            }
            #[cfg(feature = "async-http")]
            if let Some(settings) = config.async_runtime {
                // A serial legacy provider stays serial. Let its async callers
                // wait within the host's existing bounds, including later mounts.
                // An explicit provider budget (including zero) remains tighter.
                builder.default_service_channel(aios_kernel::ChannelLimits::new(width, queue));
                let mut pool = tokio::runtime::Builder::new_multi_thread();
                pool.enable_all().thread_name("aios-io");
                if let Some(workers) = settings.workers {
                    pool.worker_threads(workers.get());
                }
                let rt = pool.build()?;
                let handle = rt.handle().clone();
                builder.async_task_executor(move |future| {
                    drop(handle.spawn(future));
                });
                limits = limits.with_async_concurrency(settings.max_in_flight);
                runtime = Some(rt);
            }
            builder.blocking_pool(limits);
        }
        register_native(&mut builder)?;
        let models = register_models(&mut builder, config.model, config.models)?;
        const METRICS: &str = "native-text-metrics";
        builder.register(
            Manifest::new(METRICS)
                .provides_named::<ToolCatalog>(METRICS, 0)
                .provides_named::<Tool>(METRICS, 0),
            |ctx| {
                ctx.publish_named::<ToolCatalog>(METRICS, Box::new(TextMetrics))?;
                ctx.publish_named::<Tool>(METRICS, Box::new(TextMetrics))
            },
        )?;
        // The native loop and model keep per-request state on the call stack.
        // They must not hold a serial slot across an independent request's I/O.
        // Reuse the existing task budget. This declaration allocates no workers.
        let native = aios_kernel::ServiceSchedule::new(
            aios_kernel::Concurrency::Limited(width),
            aios_kernel::Replication::Singleton,
            std::num::NonZeroUsize::MIN,
            width,
            aios_kernel::QueueLimits::NONE,
        )?;
        for component in [
            "agent-entry",
            "agent-durable-ledger",
            "agent-context",
            "agent-tool-policy",
            "agent-tool-executor",
            "rust-loop",
            MODEL_HISTORY_COMPONENT,
            METRICS,
        ]
        .into_iter()
        .chain(models.values().copied())
        {
            builder.declare_service_schedule(component, native)?;
        }
        let mut bindings = BTreeMap::from([
            (
                "rust".into(),
                Binding {
                    component: "rust-loop",
                    address: "rust",
                },
            ),
            (
                METRICS.into(),
                Binding {
                    component: METRICS,
                    address: METRICS,
                },
            ),
        ]);
        let mut code = CodeUpdates::new(config.code_update)?;
        for worker in config.workers {
            let binding = catalog_binding(&mut bindings, worker.id.clone())?;
            let channel = worker.channel.clone();
            if let Some(entry) = worker.reload {
                let id = worker.id.clone();
                let plugin = Reloadable::Worker(worker.into_adapter(binding)?, entry);
                code.track(id, plugin.register_with_channel(&mut builder, channel)?);
            } else {
                adapter::register_with_channel(
                    &mut builder,
                    worker.into_adapter(binding)?,
                    channel,
                )?;
            }
        }
        let base = vec![
            ComponentSelection::configured("agent-durable-ledger", config.state),
            ComponentSelection::new("agent-context"),
        ];
        let dsh_configured = config.dsh.is_some();
        let mut dsh_bindings = BTreeSet::new();
        if let Some(runtime) = config.dsh {
            if runtime
                .channel
                .plugin_limits
                .keys()
                .any(|name| !runtime.plugins.iter().any(|p| &p.id == name))
            {
                return Err("unknown DSH component in channel.plugin_limits".into());
            }
            dsh::register_versioned_runtime_with_channel(
                &mut builder,
                "dsh-runtime",
                WorkerCommand {
                    program: runtime.program,
                    args: vec![runtime.adapter, runtime.root],
                    env: Vec::new(),
                    timeout: Duration::from_secs(15),
                },
                runtime.channel.clone(),
            )?;
            for plugin in runtime.plugins {
                let binding = catalog_binding(&mut bindings, plugin.id.clone())?;
                dsh_bindings.insert(binding.component);
                if plugin.reloadable {
                    let id = plugin.id.clone();
                    let plugin = Reloadable::Dsh(plugin.into_plugin(binding));
                    code.track(id, plugin.register(&mut builder)?);
                } else {
                    dsh::register_plugin(&mut builder, plugin.into_plugin(binding))?;
                }
            }
            runtime.channel.declare_mounts(&mut builder)?;
        }

        let mut agent = Self {
            scope: config.agent,
            kernel: Arc::new(builder.build()),
            profiles: config.profiles,
            models,
            bindings,
            installed: BTreeSet::new(),
            dsh_bindings,
            dsh_configured,
            base,
            active: None,
            code,
            #[cfg(all(feature = "native-plugins", target_os = "linux", target_env = "gnu"))]
            native: None,
            reaper: None,
            #[cfg(feature = "async-http")]
            _runtime: runtime,
        };
        if let Some(settings) = config.native {
            #[cfg(all(feature = "native-plugins", target_os = "linux", target_env = "gnu"))]
            agent.configure_native(settings)?;
            #[cfg(not(all(feature = "native-plugins", target_os = "linux", target_env = "gnu")))]
            {
                let _ = settings;
                return Err(
                    "unsupported: native plugins require native-plugins on GNU/Linux".into(),
                );
            }
        }
        for profile in agent.profiles.values() {
            agent.layout(profile)?;
        }
        agent.activate(&config.initial_profile)?;
        let kernel = Arc::downgrade(&agent.kernel);
        let scope = agent.scope.clone();
        let reaper = std::thread::Builder::new()
            .name("agent-assembly-reaper".into())
            .spawn(move || {
                let mut archive_retry = Instant::now();
                loop {
                    std::thread::park_timeout(Duration::from_millis(50));
                    let Some(kernel) = kernel.upgrade() else {
                        break;
                    };
                    let entry = kernel.service::<Entry>(&scope);
                    if entry.is_none() && kernel.registry(&scope).is_none() {
                        break;
                    }
                    if let Some(entry) = entry
                        && let Ok(Err(error)) =
                            entry.call(|entry, ctx| entry.deliver_background(ctx))
                    {
                        eprintln!("Unable to deliver background Agent result: {error}");
                    }
                    let now = Instant::now();
                    if now >= archive_retry {
                        archive_retry = now + Duration::from_secs(1);
                        if let Some(entry) = kernel.service::<Entry>(&scope)
                            && let Ok(Err(error)) =
                                entry.call(|entry, ctx| entry.retry_session_archive(ctx))
                        {
                            eprintln!("Unable to schedule session archive retry: {error}");
                        }
                    }
                    let report = kernel.collect_retired(Duration::ZERO);
                    for component in report.cleaned {
                        for failure in component.failures {
                            eprintln!("Agent plugin cleanup failed: {failure:?}");
                        }
                    }
                }
            })?;
        agent.reaper = Some(reaper);
        Ok(agent)
    }

    fn layout(&self, profile: &Profile) -> Result<ProfileBindings> {
        if profile.retain_dsh_runtime && !self.dsh_configured {
            return Err("profile requires an undeclared DSH runtime".into());
        }
        let binding = |name: &str| {
            self.bindings
                .get(name)
                .copied()
                .ok_or_else(|| format!("unknown component {name} in Agent profile").into())
        };
        let model = profile.model.as_deref().unwrap_or("default");
        let mut layout = ProfileBindings {
            driver: binding(&profile.driver)?,
            model: self
                .models
                .get(model)
                .copied()
                .ok_or_else(|| format!("unknown model {model} in Agent profile"))?,
            context_engine: profile.context_engine.as_deref().map(binding).transpose()?,
            session_archive: profile
                .session_archive
                .as_deref()
                .map(binding)
                .transpose()?,
            tools: profile
                .tools
                .iter()
                .map(|name| binding(name))
                .collect::<Result<_>>()?,
            hooks: profile
                .hooks
                .iter()
                .map(|name| binding(name))
                .collect::<Result<_>>()?,
            controls: profile
                .controls
                .iter()
                .map(|name| binding(name))
                .collect::<Result<_>>()?,
            use_dsh: profile.retain_dsh_runtime,
        };
        if layout.components().any(|id| self.dsh_bindings.contains(id)) {
            layout.use_dsh = true;
        }
        Ok(layout)
    }

    fn activate(&mut self, profile: &str) -> Result<u64> {
        let profile = self
            .profiles
            .get(profile)
            .ok_or("unknown Agent profile")?
            .clone();
        self.assemble(&profile, None)
    }

    fn snapshot(&self, expected_revision: Option<u64>) -> Result<Option<RegistrySnapshot>> {
        let snapshot = self.kernel.registry(&self.scope);
        if let Some(expected) = expected_revision {
            let current = snapshot
                .as_ref()
                .ok_or("Agent scope unavailable")?
                .revision();
            if expected != current {
                return Err(
                    format!("Agent assembly revision is {current}; expected {expected}").into(),
                );
            }
        }
        Ok(snapshot)
    }

    fn assemble(&mut self, profile: &Profile, expected_revision: Option<u64>) -> Result<u64> {
        let snapshot = self.snapshot(expected_revision)?;
        let layout = self.layout(profile)?;
        let revision = self.code.assemble(layout.components(), |code| {
            layout.publish(
                &self.kernel,
                &self.scope,
                snapshot.as_ref(),
                &self.base,
                code,
            )
        })?;
        self.active = Some(layout);
        Ok(revision)
    }

    fn update_code(&mut self, expected: Option<u64>, rollback: bool) -> Result<Value> {
        let snapshot = self.snapshot(expected)?.ok_or("Agent scope unavailable")?;
        let layout = self.active.as_ref().ok_or("no active Agent layout")?;
        let publish = |code: &Versions| {
            layout.publish(&self.kernel, &self.scope, Some(&snapshot), &self.base, code)
        };
        let (revision, changed) = if rollback {
            self.code.rollback(publish)?
        } else {
            self.code
                .reload(snapshot.revision(), expected.is_none(), publish)?
        };
        Ok(json!({"revision": revision, "changed": changed}))
    }

    fn install(
        &mut self,
        id: String,
        is_dsh: bool,
        register: impl FnOnce(&Kernel, Binding) -> Result<Option<Source>>,
    ) -> Result<Value> {
        if !valid_worker_id(&id) || self.bindings.contains_key(&id) {
            return Err("invalid or duplicate Agent plugin id".into());
        }
        let catalog = self.kernel.catalog();
        let name = installation_slots()
            .iter()
            .find(|name| catalog.manifest(name).is_none())
            .ok_or("Agent runtime component capacity exhausted")?
            .as_str();
        let binding = Binding {
            component: name,
            address: name,
        };
        if let Some(source) = register(&self.kernel, binding)? {
            self.code.track(id.clone(), source);
        }
        if is_dsh {
            self.dsh_bindings.insert(binding.component);
        }
        self.bindings.insert(id.clone(), binding);
        self.installed.insert(id.clone());
        Ok(json!({"id":id, "component":binding.component}))
    }
}

// Only the control path serializes publishes. Serving a turn, cancelling it or
// inspecting the registry does not wait for candidate workers to start.
struct Host {
    kernel: Arc<Kernel>,
    scope: String,
    control: Mutex<Agent>,
}

impl Host {
    fn control(&self) -> Result<MutexGuard<'_, Agent>> {
        self.control
            .lock()
            .map_err(|_| "Agent control task failed".into())
    }

    fn call<T>(
        &self,
        run: impl for<'a> FnOnce(&'a AgentEntry, CallContext<'a>) -> Result<T>,
    ) -> Result<T> {
        // A commit can race handle acquisition. Retry only when admission
        // failed before running any part of the command.
        let mut run = Some(run);
        let mut retry = true;
        loop {
            let entry = self
                .kernel
                .service::<Entry>(&self.scope)
                .ok_or("Agent entry unavailable")?;
            match entry.call(|entry, ctx| run.take().expect("single admission")(entry, ctx)) {
                Err(CallError::Retired) if retry => retry = false,
                result => return result?,
            }
        }
    }

    fn handle(&self, command: Command) -> Result<Value> {
        match command {
            Command::Submit {
                session,
                key,
                input,
            } => Ok(json!(self.call(|entry, ctx| {
                entry.submit(ctx, &session, key, input)
            })?)),
            Command::Follow { ticket } => {
                Ok(json!(self.call(|entry, ctx| entry.follow(ctx, &ticket))?))
            }
            Command::Steer { ticket, key, input } => {
                Ok(json!(self.call(|entry, ctx| {
                    entry.steer(ctx, &ticket, key, input)
                })?))
            }
            Command::FollowSteering { receipt } => Ok(json!(
                self.call(|entry, ctx| entry.follow_steering(ctx, &receipt))?
            )),
            Command::Cancel { ticket } => {
                Ok(json!(self.call(|entry, ctx| entry.cancel(ctx, &ticket))?))
            }
            Command::Reset { session } => {
                Ok(json!(self.call(|entry, ctx| entry.reset(ctx, &session))?))
            }
            Command::Compact {
                session,
                instructions,
            } => Ok(json!(self.call(|entry, ctx| entry.compact(
                ctx,
                &session,
                instructions.as_deref()
            ))?)),
            Command::ListControls => Ok(json!(self.call(|entry, ctx| entry.controls(ctx))?)),
            Command::InvokeControl { session, request } => {
                let caller = ControlCaller {
                    sender: None,
                    channel: "aios",
                    authorized: true,
                    shared_gateway: false,
                    scopes: &["operator.admin"],
                };
                self.call(|entry, ctx| {
                    entry.invoke_control(ctx, session.as_deref(), &caller, &request)
                })
            }
            Command::Activate { profile } => {
                Ok(json!({"revision":self.control()?.activate(&profile)?}))
            }
            Command::InstallWorker { worker } => {
                self.control()?
                    .install(worker.id.clone(), false, |kernel, binding| {
                        let channel = worker.channel.clone();
                        if let Some(entry) = worker.reload {
                            Reloadable::Worker(worker.into_adapter(binding)?, entry)
                                .install_with_channel(kernel, channel)
                                .map(Some)
                        } else {
                            adapter::install_with_channel(
                                kernel,
                                worker.into_adapter(binding)?,
                                channel,
                            )?;
                            Ok(None)
                        }
                    })
            }
            Command::InstallNative { plugin } => {
                #[cfg(all(feature = "native-plugins", target_os = "linux", target_env = "gnu"))]
                return self
                    .control()?
                    .install_native(serde_json::from_value(plugin)?);
                #[cfg(not(all(
                    feature = "native-plugins",
                    target_os = "linux",
                    target_env = "gnu"
                )))]
                {
                    let _ = plugin;
                    Err("unsupported: native plugins require native-plugins on GNU/Linux".into())
                }
            }
            Command::InstallDshPlugin { plugin } => {
                let mut agent = self.control()?;
                if !agent.dsh_configured {
                    return Err("Agent has no configured DSH runtime".into());
                }
                agent.install(plugin.id.clone(), true, |kernel, binding| {
                    if plugin.reloadable {
                        Reloadable::Dsh(plugin.into_plugin(binding))
                            .install(kernel)
                            .map(Some)
                    } else {
                        dsh::install_plugin(kernel, plugin.into_plugin(binding))?;
                        Ok(None)
                    }
                })
            }
            Command::Assemble {
                expected_revision,
                layout,
            } => {
                Ok(json!({"revision":self.control()?.assemble(&layout, Some(expected_revision))?}))
            }
            Command::Uninstall { id } => {
                let mut agent = self.control()?;
                if !agent.installed.contains(&id) {
                    return Err("unknown runtime-installed Agent plugin".into());
                }
                let binding = agent.bindings[&id];
                #[cfg(all(feature = "native-plugins", target_os = "linux", target_env = "gnu"))]
                if let Some(runtime) = &agent.native {
                    runtime.check_detached(&id)?;
                }
                agent.kernel.unregister_components(&[binding.component])?;
                agent.code.forget(binding.component);
                agent.bindings.remove(&id);
                agent.installed.remove(&id);
                agent.dsh_bindings.remove(binding.component);
                Ok(json!({"id":id}))
            }
            Command::ReloadCode { expected_revision } => {
                self.control()?.update_code(Some(expected_revision), false)
            }
            Command::RollbackCode { expected_revision } => {
                self.control()?.update_code(Some(expected_revision), true)
            }
            Command::InspectCode => {
                let agent = self.control()?;
                let snapshot = agent.snapshot(None)?.ok_or("Agent scope unavailable")?;
                let report = agent.code.inspect(&snapshot);
                #[cfg(all(feature = "native-plugins", target_os = "linux", target_env = "gnu"))]
                if let Some(runtime) = &agent.native {
                    return Ok(runtime.inspect(report));
                }
                Ok(report)
            }
            Command::InspectScheduling => {
                #[cfg(not(feature = "scheduling"))]
                {
                    Err("unsupported".into())
                }
                #[cfg(feature = "scheduling")]
                {
                    let paths = self.kernel.execution_load().ok_or("unsupported")?;
                    let load = paths.total;
                    Ok(json!({"blocking_pool":{
                        "running": load.running, "queued": load.queued,
                        "queued_bytes": load.queued_bytes, "peak_running": load.peak_running,
                        "peak_queued": load.peak_queued, "peak_queued_bytes": load.peak_queued_bytes,
                        "admitted": load.admitted, "rejected": load.rejected,
                        "cancelled": load.cancelled, "expired": load.expired,
                    }, "execution": {
                        "active_async":paths.active_async, "active_blocking":paths.active_blocking,
                        "queued_async":paths.queued_async, "queued_blocking":paths.queued_blocking,
                        "peak_async":paths.peak_async, "peak_blocking":paths.peak_blocking,
                        "blocking_threads":paths.blocking_threads,
                    }}))
                }
            }
            Command::Inspect => {
                let snapshot = self
                    .kernel
                    .registry(&self.scope)
                    .ok_or("Agent scope unavailable")?;
                let components: BTreeMap<_, _> = snapshot
                    .components
                    .iter()
                    .map(|item| (item.component, item.activation_revision))
                    .collect();
                Ok(
                    json!({"agent":self.scope, "revision":snapshot.revision(), "components":components}),
                )
            }
        }
    }
}

fn register_models(
    builder: &mut KernelBuilder,
    default: ModelConfig,
    alternatives: BTreeMap<String, ModelConfig>,
) -> Result<BTreeMap<String, &'static str>> {
    const DEFAULT: &str = "agent-http-model";
    if alternatives.len() > 32
        || alternatives
            .keys()
            .any(|name| name == "default" || !valid_worker_id(name))
    {
        return Err("invalid, reserved or excessive model names in Agent config".into());
    }
    let default = register_model(builder, DEFAULT, default, true)?;
    let mut history = BTreeMap::from([(DEFAULT, default)]);
    let mut models = BTreeMap::from([("default".into(), DEFAULT)]);
    for (name, config) in alternatives {
        // Component names are bounded and interned once at startup.
        let component: &'static str = Box::leak(format!("{DEFAULT}-{name}").into_boxed_str());
        history.insert(
            component,
            register_model(builder, component, config, false)?,
        );
        models.insert(name, component);
    }
    let history = Arc::new(history);
    builder.register(
        Manifest::new(MODEL_HISTORY_COMPONENT).provides::<ModelHistory>(0),
        move |ctx| ctx.publish::<ModelHistory>(Box::new(ConfiguredModelHistory(history.clone()))),
    )?;
    Ok(models)
}

struct ConfiguredModelHistory(Arc<BTreeMap<&'static str, ChatModel>>);

impl CompletePrevious for ConfiguredModelHistory {
    fn complete_previous(
        &self,
        route: &ContextModelRoute,
        request: TextCompletionRequest,
        timeout: Duration,
        cancelled: &Cancelled<'_>,
        gate: Option<&ModelTransportGate<'_>>,
    ) -> Result<TextCompletion> {
        let model = route
            .binding
            .as_deref()
            .and_then(|binding| self.0.get(binding))
            .filter(|model| model.context_model_route().as_ref() == Some(route))
            .ok_or("the session's prior model binding is unavailable")?;
        match gate {
            Some(gate) => model.complete_with_transport_gate(request, timeout, cancelled, gate),
            None => model.complete(request, timeout, cancelled),
        }
    }
}

fn register_model(
    builder: &mut KernelBuilder,
    component: &'static str,
    config: ModelConfig,
    default: bool,
) -> Result<ChatModel> {
    let token =
        match config.api_key_env {
            Some(name) => {
                if name.is_empty()
                    || !name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                {
                    return Err("invalid model credential variable name".into());
                }
                Some(std::env::var(&name).map_err(|_| {
                    format!("model {component} requires credential variable {name}")
                })?)
            }
            None if default => std::env::var("AIOS_MODEL_API_KEY").ok(),
            None => None,
        };
    let mut model = ChatModel::new(&config.endpoint, config.name, token)?.with_binding(component);
    if let Some(budget) = config.prompt_token_budget {
        model = model.with_prompt_token_budget(budget)?;
    }
    let mut manifest = Manifest::new(component).provides::<Model>(0);
    let completion_enabled = config.completion_provider.is_some();
    if let Some(provider) = config.completion_provider {
        manifest = manifest.provides::<ModelCompletion>(0);
        model = model.with_text_completion(provider, config.completion_reasoning_effort)?;
    } else if config.completion_reasoning_effort {
        return Err("completion reasoning effort requires a completion provider".into());
    }
    let registered = model.clone();
    builder.register(manifest, move |ctx| {
        ctx.publish::<Model>(Box::new(registered.clone()))?;
        if completion_enabled {
            ctx.publish::<ModelCompletion>(Box::new(registered.clone()))?;
        }
        Ok(())
    })?;
    Ok(model)
}

fn installation_slots() -> &'static [String; 64] {
    // Manifests use process-lifetime names. Reuse a finite set after successful
    // unregistration so repeated upgrades do not retain caller-provided names.
    static SLOTS: OnceLock<[String; 64]> = OnceLock::new();
    SLOTS.get_or_init(|| std::array::from_fn(|index| format!("runtime-worker-{index}")))
}

fn valid_worker_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 48
        && !id.starts_with("runtime-worker-")
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn catalog_binding(bindings: &mut BTreeMap<String, Binding>, id: String) -> Result<Binding> {
    if bindings.contains_key(&id) || bindings.len() >= 64 || !valid_worker_id(&id) {
        return Err("invalid, duplicate or excessive Worker names in Agent config".into());
    }
    // The kernel's manifest and service keys live for the process. Names are
    // bounded and interned once at startup, never on a runtime profile change.
    let name = Box::leak(id.clone().into_boxed_str());
    let binding = Binding {
        component: name,
        address: name,
    };
    bindings.insert(id, binding);
    Ok(binding)
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let path = args.next().ok_or("usage: aios-agent <agent-config.json>")?;
    if args.next().is_some() {
        return Err("usage: aios-agent <agent-config.json>".into());
    }
    let config = std::fs::read(path)?;
    if config.len() > 256 * 1024 {
        return Err("Agent configuration exceeds 256 KiB".into());
    }
    let agent = Agent::start(serde_json::from_slice(&config)?)?;
    let interval = agent.code.interval();
    let host = Host {
        kernel: agent.kernel.clone(),
        scope: agent.scope.clone(),
        control: Mutex::new(agent),
    };
    let Some(interval) = interval else {
        return serve(&host);
    };
    std::thread::scope(|threads| {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let shared = &host;
        std::thread::Builder::new()
            .name("agent-code-watch".into())
            .spawn_scoped(threads, move || {
                let mut last_error = None;
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    stopped.recv_timeout(interval)
                {
                    let error = shared
                        .control()
                        .and_then(|mut agent| agent.update_code(None, false))
                        .err()
                        .map(|error| error.to_string());
                    if error != last_error
                        && let Some(error) = &error
                    {
                        eprintln!("Agent code update rejected: {error}");
                    }
                    last_error = error;
                }
            })?;
        let result = serve(&host);
        drop(stop);
        result
    })
}

fn serve(host: &Host) -> Result<()> {
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let response = serde_json::from_str::<Command>(&line?)
            .map_err(Into::into)
            .and_then(|command| host.handle(command));
        let packet = match response {
            Ok(result) => json!({"ok":true, "result":result}),
            Err(error) => json!({"ok":false, "error":error.to_string()}),
        };
        writeln!(output, "{packet}")?;
        output.flush()?;
    }
    Ok(())
}
