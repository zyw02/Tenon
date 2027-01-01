//! Mirror real Cordis service snapshots through the native Rust Kernel.
//!
//! Proxy factories are declared up front, but enter the target only after the
//! corresponding native service is reported. Removal first lets the receiving
//! Cordis retire its dependents, then removes the Kernel proxy from the target.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use kernel::{Kernel, Target, TargetReport};
use plugin_sdk::{host, prelude::*};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use unified_adapter_interop::{
    BoxFuture, Contract, ContractInvoker, Interop, InteropError, Method, Result as InteropResult,
    RoutedCall, WorkerHandle,
};

use crate::{
    contracts::{
        AGENT_PRE_STEP_CONTRACT, AGENTS_CONTRACT, ATTACHMENTS_CONTRACT, ContractDescriptor,
        DshAgentPreStepService, DshAgentsService, DshAttachmentsService, DshFsBytesService,
        DshFsEventsService, DshFsMutationsService, DshFsService, DshFsStreamService, DshLlmService,
        DshScheduleService, DshSessionProjectionsService, DshSkillsProviderService,
        DshSkillsService, DshSystemPromptService, DshTerminalsService, DshToolRootService,
        DshToolsLookupService, DshToolsResultService, DshToolsService, DshUserQuestionsService,
        DshWebService, DshWorkingDirectoryService, FS_BYTES_CONTRACT, FS_CONTRACT,
        FS_EVENTS_CONTRACT, FS_MUTATIONS_CONTRACT, FS_STREAM_CONTRACT, LLM_CONTRACT,
        SCHEDULE_CONTRACT, SESSION_PROJECTIONS_CONTRACT, SKILLS_CONTRACT, SKILLS_PROVIDER_CONTRACT,
        SYSTEM_PROMPT_CONTRACT, TERMINALS_CONTRACT, TOOLS_CONTRACT, TOOLS_LOOKUP_CONTRACT,
        TOOLS_RESULT_CONTRACT, TOOLS_ROOT_CONTRACT, USER_QUESTIONS_CONTRACT, WEB_CONTRACT,
        WORKING_DIRECTORY_CONTRACT, WireContractDescriptor,
    },
    standin::Standin,
};

pub const HOST_CONSUMER: &str = "adapter.dsh.host";
pub const SYNC_SERVICE: &str = "adapter.dsh.sync";
pub const MIRROR_SERVICE: &str = "adapter.dsh.mirror";
pub const CONTRACT_VERSION: &str = "1";

pub fn sync_contract() -> Contract {
    Contract::new(
        SYNC_SERVICE,
        CONTRACT_VERSION,
        vec![Method::new("report", false)],
    )
}

pub fn mirror_contract() -> Contract {
    Contract::new(
        MIRROR_SERVICE,
        CONTRACT_VERSION,
        vec![
            Method::new("flush", false),
            Method::new("replace", false),
            Method::new("describe", false),
            Method::new("drainReleases", false),
            Method::new("close", false),
        ],
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum MirrorOrigin {
    A,
    B,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum MirrorDirection {
    ToA,
    ToB,
}

impl MirrorDirection {
    fn source(self) -> MirrorOrigin {
        match self {
            Self::ToA => MirrorOrigin::B,
            Self::ToB => MirrorOrigin::A,
        }
    }

    pub fn component_suffix(self) -> &'static str {
        match self {
            Self::ToA => "to-a",
            Self::ToB => "to-b",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum MirrorService {
    Fs,
    FsMutations,
    FsEvents,
    FsStream,
    Tools,
    ToolsLookup,
    ToolRoot,
    SystemPrompt,
    Terminals,
    WorkingDirectory,
    Schedule,
    Web,
    SessionProjections,
    AgentPreStep,
    SkillsProvider,
    Agents,
    ToolsResult,
    UserQuestions,
    Skills,
    FsBytes,
    Attachments,
    Llm,
}

impl MirrorService {
    pub const ALL: [Self; 22] = [
        Self::Fs,
        Self::FsMutations,
        Self::FsEvents,
        Self::FsStream,
        Self::Tools,
        Self::ToolsLookup,
        Self::ToolRoot,
        Self::SystemPrompt,
        Self::Terminals,
        Self::WorkingDirectory,
        Self::Schedule,
        Self::Web,
        Self::SessionProjections,
        Self::AgentPreStep,
        Self::SkillsProvider,
        Self::Agents,
        Self::ToolsResult,
        Self::UserQuestions,
        Self::Skills,
        Self::FsBytes,
        Self::Attachments,
        Self::Llm,
    ];

    pub fn descriptor(self) -> &'static ContractDescriptor {
        match self {
            Self::Fs => &FS_CONTRACT,
            Self::FsMutations => &FS_MUTATIONS_CONTRACT,
            Self::FsEvents => &FS_EVENTS_CONTRACT,
            Self::FsStream => &FS_STREAM_CONTRACT,
            Self::Tools => &TOOLS_CONTRACT,
            Self::ToolsLookup => &TOOLS_LOOKUP_CONTRACT,
            Self::ToolRoot => &TOOLS_ROOT_CONTRACT,
            Self::SystemPrompt => &SYSTEM_PROMPT_CONTRACT,
            Self::Terminals => &TERMINALS_CONTRACT,
            Self::WorkingDirectory => &WORKING_DIRECTORY_CONTRACT,
            Self::Schedule => &SCHEDULE_CONTRACT,
            Self::Web => &WEB_CONTRACT,
            Self::SessionProjections => &SESSION_PROJECTIONS_CONTRACT,
            Self::AgentPreStep => &AGENT_PRE_STEP_CONTRACT,
            Self::SkillsProvider => &SKILLS_PROVIDER_CONTRACT,
            Self::Agents => &AGENTS_CONTRACT,
            Self::ToolsResult => &TOOLS_RESULT_CONTRACT,
            Self::UserQuestions => &USER_QUESTIONS_CONTRACT,
            Self::Skills => &SKILLS_CONTRACT,
            Self::FsBytes => &FS_BYTES_CONTRACT,
            Self::Attachments => &ATTACHMENTS_CONTRACT,
            Self::Llm => &LLM_CONTRACT,
        }
    }

    fn from_wire(wire: &WireContractDescriptor) -> InteropResult<Self> {
        let service = match wire.service.as_str() {
            "dsh.fs" => Self::Fs,
            "dsh.fs.mutations" => Self::FsMutations,
            "dsh.fs.events" => Self::FsEvents,
            "dsh.fs.stream" => Self::FsStream,
            "dsh.tools" => Self::Tools,
            "dsh.tools.lookup" => Self::ToolsLookup,
            "dsh.tools.root" => Self::ToolRoot,
            "dsh.systemPrompt" => Self::SystemPrompt,
            "dsh.terminals" => Self::Terminals,
            "dsh.workingDirectory" => Self::WorkingDirectory,
            "dsh.schedule" => Self::Schedule,
            "dsh.web" => Self::Web,
            "dsh.sessionProjections" => Self::SessionProjections,
            "dsh.agent.preStep" => Self::AgentPreStep,
            "dsh.skills.provider" => Self::SkillsProvider,
            "dsh.agents" => Self::Agents,
            "dsh.tools.result" => Self::ToolsResult,
            "dsh.userQuestions" => Self::UserQuestions,
            "dsh.skills" => Self::Skills,
            "dsh.fs.bytes" => Self::FsBytes,
            "dsh.attachments" => Self::Attachments,
            "dsh.llm" => Self::Llm,
            _ => {
                return Err(invalid(format!(
                    "unsupported mirrored service: {}",
                    wire.service
                )));
            }
        };
        if !wire.exactly_matches(service.descriptor()) {
            return Err(invalid(format!(
                "service descriptor differs from the authorized contract: {}",
                wire.service
            )));
        }
        Ok(service)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct MirrorRoute {
    direction: MirrorDirection,
    service: MirrorService,
}

impl MirrorRoute {
    fn component_id(self) -> &'static str {
        match (self.direction, self.service) {
            (MirrorDirection::ToA, MirrorService::Fs) => "adapter.dsh.mirror.to-a.fs",
            (MirrorDirection::ToA, MirrorService::FsMutations) => {
                "adapter.dsh.mirror.to-a.fs-mutations"
            }
            (MirrorDirection::ToA, MirrorService::FsEvents) => "adapter.dsh.mirror.to-a.fs-events",
            (MirrorDirection::ToA, MirrorService::FsStream) => "adapter.dsh.mirror.to-a.fs-stream",
            (MirrorDirection::ToA, MirrorService::FsBytes) => "adapter.dsh.mirror.to-a.fs-bytes",
            (MirrorDirection::ToA, MirrorService::Attachments) => {
                "adapter.dsh.mirror.to-a.attachments"
            }
            (MirrorDirection::ToA, MirrorService::Llm) => "adapter.dsh.mirror.to-a.llm",
            (MirrorDirection::ToA, MirrorService::Tools) => "adapter.dsh.mirror.to-a.tools",
            (MirrorDirection::ToA, MirrorService::ToolsLookup) => {
                "adapter.dsh.mirror.to-a.tools-lookup"
            }
            (MirrorDirection::ToA, MirrorService::ToolRoot) => "adapter.dsh.mirror.to-a.tools-root",
            (MirrorDirection::ToA, MirrorService::SystemPrompt) => {
                "adapter.dsh.mirror.to-a.system-prompt"
            }
            (MirrorDirection::ToA, MirrorService::Terminals) => "adapter.dsh.mirror.to-a.terminals",
            (MirrorDirection::ToA, MirrorService::WorkingDirectory) => {
                "adapter.dsh.mirror.to-a.working-directory"
            }
            (MirrorDirection::ToB, MirrorService::Fs) => "adapter.dsh.mirror.to-b.fs",
            (MirrorDirection::ToB, MirrorService::FsMutations) => {
                "adapter.dsh.mirror.to-b.fs-mutations"
            }
            (MirrorDirection::ToB, MirrorService::FsEvents) => "adapter.dsh.mirror.to-b.fs-events",
            (MirrorDirection::ToB, MirrorService::FsStream) => "adapter.dsh.mirror.to-b.fs-stream",
            (MirrorDirection::ToB, MirrorService::FsBytes) => "adapter.dsh.mirror.to-b.fs-bytes",
            (MirrorDirection::ToB, MirrorService::Attachments) => {
                "adapter.dsh.mirror.to-b.attachments"
            }
            (MirrorDirection::ToB, MirrorService::Llm) => "adapter.dsh.mirror.to-b.llm",
            (MirrorDirection::ToB, MirrorService::Tools) => "adapter.dsh.mirror.to-b.tools",
            (MirrorDirection::ToB, MirrorService::ToolsLookup) => {
                "adapter.dsh.mirror.to-b.tools-lookup"
            }
            (MirrorDirection::ToB, MirrorService::ToolRoot) => "adapter.dsh.mirror.to-b.tools-root",
            (MirrorDirection::ToB, MirrorService::SystemPrompt) => {
                "adapter.dsh.mirror.to-b.system-prompt"
            }
            (MirrorDirection::ToB, MirrorService::Terminals) => "adapter.dsh.mirror.to-b.terminals",
            (MirrorDirection::ToB, MirrorService::WorkingDirectory) => {
                "adapter.dsh.mirror.to-b.working-directory"
            }
            (MirrorDirection::ToA, MirrorService::Schedule) => "adapter.dsh.mirror.to-a.schedule",
            (MirrorDirection::ToB, MirrorService::Schedule) => "adapter.dsh.mirror.to-b.schedule",
            (MirrorDirection::ToA, MirrorService::Web) => "adapter.dsh.mirror.to-a.web",
            (MirrorDirection::ToB, MirrorService::Web) => "adapter.dsh.mirror.to-b.web",
            (MirrorDirection::ToA, MirrorService::SessionProjections) => {
                "adapter.dsh.mirror.to-a.session-projections"
            }
            (MirrorDirection::ToB, MirrorService::SessionProjections) => {
                "adapter.dsh.mirror.to-b.session-projections"
            }
            (MirrorDirection::ToA, MirrorService::AgentPreStep) => {
                "adapter.dsh.mirror.to-a.agent-pre-step"
            }
            (MirrorDirection::ToB, MirrorService::AgentPreStep) => {
                "adapter.dsh.mirror.to-b.agent-pre-step"
            }
            (MirrorDirection::ToA, MirrorService::SkillsProvider) => {
                "adapter.dsh.mirror.to-a.skills-provider"
            }
            (MirrorDirection::ToB, MirrorService::SkillsProvider) => {
                "adapter.dsh.mirror.to-b.skills-provider"
            }
            (MirrorDirection::ToA, MirrorService::Agents) => "adapter.dsh.mirror.to-a.agents",
            (MirrorDirection::ToB, MirrorService::Agents) => "adapter.dsh.mirror.to-b.agents",
            (MirrorDirection::ToA, MirrorService::ToolsResult) => {
                "adapter.dsh.mirror.to-a.tools-result"
            }
            (MirrorDirection::ToB, MirrorService::ToolsResult) => {
                "adapter.dsh.mirror.to-b.tools-result"
            }
            (MirrorDirection::ToA, MirrorService::UserQuestions) => {
                "adapter.dsh.mirror.to-a.user-questions"
            }
            (MirrorDirection::ToB, MirrorService::UserQuestions) => {
                "adapter.dsh.mirror.to-b.user-questions"
            }
            (MirrorDirection::ToA, MirrorService::Skills) => "adapter.dsh.mirror.to-a.skills",
            (MirrorDirection::ToB, MirrorService::Skills) => "adapter.dsh.mirror.to-b.skills",
        }
    }
}

#[derive(Default)]
struct MirrorState {
    native_a: BTreeMap<MirrorService, ContractDescriptor>,
    native_b: BTreeMap<MirrorService, ContractDescriptor>,
    mirrored_a: BTreeMap<MirrorService, ContractDescriptor>,
    mirrored_b: BTreeMap<MirrorService, ContractDescriptor>,
    selected: BTreeSet<MirrorRoute>,
    stopped_epochs: BTreeMap<MirrorOrigin, u64>,
}

impl MirrorState {
    fn native(&self, origin: MirrorOrigin) -> &BTreeMap<MirrorService, ContractDescriptor> {
        match origin {
            MirrorOrigin::A => &self.native_a,
            MirrorOrigin::B => &self.native_b,
        }
    }

    fn set_native(
        &mut self,
        origin: MirrorOrigin,
        snapshot: BTreeMap<MirrorService, ContractDescriptor>,
    ) {
        match origin {
            MirrorOrigin::A => self.native_a = snapshot,
            MirrorOrigin::B => self.native_b = snapshot,
        }
    }

    fn desired(&self, route: MirrorRoute, allowed: &BTreeSet<MirrorRoute>) -> bool {
        allowed.contains(&route)
            && self
                .native(route.direction.source())
                .contains_key(&route.service)
    }

    fn mirrored(&self, direction: MirrorDirection) -> &BTreeMap<MirrorService, ContractDescriptor> {
        match direction {
            MirrorDirection::ToA => &self.mirrored_a,
            MirrorDirection::ToB => &self.mirrored_b,
        }
    }

    fn set_mirrored(
        &mut self,
        direction: MirrorDirection,
        snapshot: BTreeMap<MirrorService, ContractDescriptor>,
    ) {
        match direction {
            MirrorDirection::ToA => self.mirrored_a = snapshot,
            MirrorDirection::ToB => self.mirrored_b = snapshot,
        }
    }
}

#[derive(Default)]
struct ReconcilePlan {
    additions: Vec<MirrorRoute>,
    removals: Vec<MirrorRoute>,
}

fn desired_snapshot(
    state: &MirrorState,
    direction: MirrorDirection,
    allowed: &BTreeSet<MirrorRoute>,
) -> BTreeMap<MirrorService, ContractDescriptor> {
    state
        .native(direction.source())
        .iter()
        .filter(|(service, _)| {
            state.desired(
                MirrorRoute {
                    direction,
                    service: **service,
                },
                allowed,
            )
        })
        .map(|(service, descriptor)| (*service, *descriptor))
        .collect()
}

fn plan(state: &MirrorState, allowed: &BTreeSet<MirrorRoute>) -> ReconcilePlan {
    let mut result = ReconcilePlan::default();
    for direction in [MirrorDirection::ToA, MirrorDirection::ToB] {
        for service in MirrorService::ALL {
            let route = MirrorRoute { direction, service };
            let desired = state.desired(route, allowed);
            let selected = state.selected.contains(&route);
            if desired && !selected {
                result.additions.push(route);
            } else if !desired && selected {
                result.removals.push(route);
            }
        }
    }
    result
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotPayload {
    epoch: u64,
    services: Vec<WireContractDescriptor>,
}

struct Snapshot {
    epoch: u64,
    services: BTreeMap<MirrorService, ContractDescriptor>,
}

fn parse_snapshot(payload: Value) -> InteropResult<Snapshot> {
    let payload: SnapshotPayload = serde_json::from_value(payload)
        .map_err(|error| invalid(format!("invalid service snapshot: {error}")))?;
    let mut result = BTreeMap::new();
    for wire in payload.services {
        let service = MirrorService::from_wire(&wire)?;
        if result.insert(service, *service.descriptor()).is_some() {
            return Err(invalid(format!(
                "duplicate service in snapshot: {}",
                service.descriptor().service
            )));
        }
    }
    Ok(Snapshot {
        epoch: payload.epoch,
        services: result,
    })
}

fn invalid(message: impl Into<String>) -> InteropError {
    InteropError::new("invalid_request", message)
}

fn permission(message: impl Into<String>) -> InteropError {
    InteropError::new("permission_denied", message)
}

fn assembly_error(error: impl std::fmt::Display) -> InteropError {
    InteropError::new("assembly_failed", error.to_string())
}

fn ensure_mounted(report: &TargetReport) -> InteropResult<()> {
    if !report.startup_failures.is_empty()
        || !report.failed.is_empty()
        || !report.unregistered.is_empty()
        || !report.suspended.is_empty()
        || report.last_error.is_some()
        || report.last_reclamation_failure.is_some()
    {
        return Err(assembly_error(format!(
            "mirror target did not activate: {report:?}"
        )));
    }
    Ok(())
}

/// Declare both directions without activating either. Actual Standin routes use
/// the current worker identities; no direction assumes B is always the provider.
pub fn register_proxy_components(
    builder: &mut impl host::PluginRegistry,
    interop: Arc<Interop>,
    plugin_id: &str,
    provider_id: &str,
) -> std::result::Result<(), kernel::AssemblyError> {
    for direction in [MirrorDirection::ToA, MirrorDirection::ToB] {
        let (consumer, provider) = match direction {
            MirrorDirection::ToA => (plugin_id, provider_id),
            MirrorDirection::ToB => (provider_id, plugin_id),
        };
        for service in MirrorService::ALL {
            let route = MirrorRoute { direction, service };
            let standin = Standin::new(interop.clone(), consumer.into(), provider.into());
            let id = route.component_id();
            macro_rules! register {
                ($marker:ty) => {{
                    let manifest = Manifest::new(id).provide::<$marker>(0);
                    plugin_sdk::host::register(builder, manifest, move |ctx| {
                        ctx.provide::<$marker>(standin.clone())
                    })?;
                }};
            }
            match service {
                MirrorService::Fs => register!(DshFsService),
                MirrorService::FsMutations => register!(DshFsMutationsService),
                MirrorService::FsEvents => register!(DshFsEventsService),
                MirrorService::FsStream => register!(DshFsStreamService),
                MirrorService::Tools => register!(DshToolsService),
                MirrorService::ToolsLookup => register!(DshToolsLookupService),
                MirrorService::ToolRoot => register!(DshToolRootService),
                MirrorService::SystemPrompt => register!(DshSystemPromptService),
                MirrorService::Terminals => register!(DshTerminalsService),
                MirrorService::WorkingDirectory => register!(DshWorkingDirectoryService),
                MirrorService::Schedule => register!(DshScheduleService),
                MirrorService::Web => register!(DshWebService),
                MirrorService::SessionProjections => register!(DshSessionProjectionsService),
                MirrorService::AgentPreStep => register!(DshAgentPreStepService),
                MirrorService::SkillsProvider => register!(DshSkillsProviderService),
                MirrorService::Agents => register!(DshAgentsService),
                MirrorService::ToolsResult => register!(DshToolsResultService),
                MirrorService::UserQuestions => register!(DshUserQuestionsService),
                MirrorService::Skills => register!(DshSkillsService),
                MirrorService::FsBytes => register!(DshFsBytesService),
                MirrorService::Attachments => register!(DshAttachmentsService),
                MirrorService::Llm => register!(DshLlmService),
            }
        }
    }
    Ok(())
}

#[derive(Clone)]
pub struct ServiceMirror {
    interop: Arc<Interop>,
    kernel: Arc<Kernel>,
    scope: String,
    plugin: WorkerHandle,
    provider: WorkerHandle,
    current_provider: Arc<Mutex<WorkerHandle>>,
    allowed: BTreeSet<MirrorRoute>,
    state: Arc<Mutex<MirrorState>>,
    reconcile: Arc<AsyncMutex<()>>,
    withdrawal_fault: Arc<AtomicBool>,
}

impl ServiceMirror {
    pub fn new(
        interop: Arc<Interop>,
        kernel: Arc<Kernel>,
        scope: impl Into<String>,
        plugin: WorkerHandle,
        provider: WorkerHandle,
        allowed: BTreeSet<(MirrorDirection, MirrorService)>,
    ) -> Self {
        Self {
            interop,
            kernel,
            scope: scope.into(),
            plugin,
            provider: provider.clone(),
            current_provider: Arc::new(Mutex::new(provider)),
            allowed: allowed
                .into_iter()
                .map(|(direction, service)| MirrorRoute { direction, service })
                .collect(),
            state: Arc::new(Mutex::new(MirrorState::default())),
            reconcile: Arc::new(AsyncMutex::new(())),
            withdrawal_fault: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn install_bindings(self: &Arc<Self>) -> InteropResult<()> {
        for worker in [&self.plugin, &self.provider] {
            self.interop
                .bind(worker.id(), HOST_CONSUMER, sync_contract(), self.clone())?;
            self.interop
                .bind_remote(HOST_CONSUMER, worker.id(), mirror_contract())?;
            self.interop
                .bind_remote(worker.id(), worker.id(), mirror_contract())?;
        }
        Ok(())
    }

    fn origin(&self, worker: &str) -> Option<MirrorOrigin> {
        if worker == self.plugin.id() {
            Some(MirrorOrigin::A)
        } else if worker == self.provider.id() {
            Some(MirrorOrigin::B)
        } else {
            None
        }
    }

    fn worker(&self, direction: MirrorDirection) -> WorkerHandle {
        match direction {
            MirrorDirection::ToA => self.plugin.clone(),
            MirrorDirection::ToB => self
                .current_provider
                .lock()
                .expect("current provider poisoned")
                .clone(),
        }
    }

    pub fn scope(&self, direction: MirrorDirection) -> String {
        format!("{}.{}", self.scope, direction.component_suffix())
    }

    async fn apply_selected(&self, selected: BTreeSet<MirrorRoute>) -> InteropResult<()> {
        for direction in [MirrorDirection::ToA, MirrorDirection::ToB] {
            let ids = selected
                .iter()
                .filter(|route| route.direction == direction)
                .map(|route| route.component_id())
                .collect::<Vec<_>>();
            let report = self
                .kernel
                .set_target_async(&self.scope(direction), Target::from_ids(&ids))
                .await
                .map_err(assembly_error)?;
            ensure_mounted(&report)?;
            {
                let mut state = self.state.lock().expect("mirror state poisoned");
                state.selected.retain(|route| route.direction != direction);
                state.selected.extend(
                    selected
                        .iter()
                        .filter(|route| route.direction == direction)
                        .copied(),
                );
            }
        }
        Ok(())
    }

    fn snapshot_for(
        &self,
        direction: MirrorDirection,
        allowed: &BTreeSet<MirrorRoute>,
    ) -> BTreeMap<MirrorService, ContractDescriptor> {
        let state = self.state.lock().expect("mirror state poisoned");
        desired_snapshot(&state, direction, allowed)
    }

    async fn push(&self, direction: MirrorDirection) -> InteropResult<()> {
        let worker = self.worker(direction);
        if !worker.healthy() {
            self.state
                .lock()
                .expect("mirror state poisoned")
                .set_mirrored(direction, BTreeMap::new());
            return Ok(());
        }
        let snapshot = self.snapshot_for(direction, &self.allowed);
        let services = snapshot.values().collect::<Vec<_>>();
        self.interop
            .call_remote(RoutedCall {
                consumer: HOST_CONSUMER.into(),
                provider: worker.id().into(),
                contract: mirror_contract(),
                method: "replace".into(),
                payload: json!({ "services": services }),
                parent: None,
                deadline: None,
            })
            .await?;
        self.state
            .lock()
            .expect("mirror state poisoned")
            .set_mirrored(direction, snapshot);
        Ok(())
    }

    async fn reconcile_locked(&self) -> InteropResult<()> {
        let current_plan = {
            let state = self.state.lock().expect("mirror state poisoned");
            plan(&state, &self.allowed)
        };
        if !current_plan.additions.is_empty() {
            let next_selected = {
                let state = self.state.lock().expect("mirror state poisoned");
                let mut selected = state.selected.clone();
                selected.extend(current_plan.additions.iter().copied());
                selected
            };
            self.apply_selected(next_selected.clone()).await?;
            self.state.lock().expect("mirror state poisoned").selected = next_selected;
        }

        // Removals are deliberately still selected here. The receiving Cordis
        // can finish dependent cleanup before Rust withdraws its proxy.
        self.push(MirrorDirection::ToA).await?;
        self.push(MirrorDirection::ToB).await?;

        if !current_plan.removals.is_empty() {
            let next_selected = {
                let state = self.state.lock().expect("mirror state poisoned");
                let mut selected = state.selected.clone();
                for route in &current_plan.removals {
                    selected.remove(route);
                }
                selected
            };
            self.apply_selected(next_selected.clone()).await?;
            self.state.lock().expect("mirror state poisoned").selected = next_selected;
        }
        Ok(())
    }

    async fn replace_from(
        &self,
        origin: MirrorOrigin,
        epoch: u64,
        snapshot: BTreeMap<MirrorService, ContractDescriptor>,
    ) -> InteropResult<()> {
        let _guard = self.reconcile.lock().await;
        let current_epoch = match origin {
            MirrorOrigin::A => self.plugin.epoch(),
            MirrorOrigin::B => self
                .current_provider
                .lock()
                .expect("current provider poisoned")
                .epoch(),
        };
        if epoch != current_epoch {
            return Ok(());
        }
        if self.withdrawal_fault.load(Ordering::Acquire) {
            return Err(assembly_error("injected mirror withdrawal failure"));
        }
        self.state
            .lock()
            .expect("mirror state poisoned")
            .stopped_epochs
            .insert(origin, epoch);
        self.state
            .lock()
            .expect("mirror state poisoned")
            .set_native(origin, snapshot);
        self.reconcile_locked().await
    }

    async fn replace_report(
        &self,
        origin: MirrorOrigin,
        epoch: u64,
        snapshot: BTreeMap<MirrorService, ContractDescriptor>,
    ) -> InteropResult<()> {
        let _guard = self.reconcile.lock().await;
        let current = match origin {
            MirrorOrigin::A => self.plugin.epoch(),
            MirrorOrigin::B => self
                .current_provider
                .lock()
                .expect("current provider poisoned")
                .epoch(),
        };
        if epoch != current {
            return Err(InteropError::new(
                "binding_retired",
                format!("service snapshot epoch {epoch} is older than current epoch {current}"),
            ));
        }
        let stopped = self
            .state
            .lock()
            .expect("mirror state poisoned")
            .stopped_epochs
            .get(&origin)
            .copied();
        if stopped.is_some_and(|stopped| epoch <= stopped) {
            return Err(InteropError::new(
                "binding_retired",
                format!("service snapshot epoch {epoch} was revoked at {stopped:?}"),
            ));
        }
        self.state
            .lock()
            .expect("mirror state poisoned")
            .set_native(origin, snapshot);
        self.reconcile_locked().await
    }

    pub async fn drain_releases(&self, worker: &WorkerHandle) -> InteropResult<Value> {
        self.interop
            .call_remote(RoutedCall {
                consumer: HOST_CONSUMER.into(),
                provider: worker.id().into(),
                contract: mirror_contract(),
                method: "drainReleases".into(),
                payload: json!({}),
                parent: None,
                deadline: None,
            })
            .await
    }

    pub async fn flush(&self, worker: &WorkerHandle) -> InteropResult<Value> {
        self.interop
            .call_remote(RoutedCall {
                consumer: HOST_CONSUMER.into(),
                provider: worker.id().into(),
                contract: mirror_contract(),
                method: "flush".into(),
                payload: json!({}),
                parent: None,
                deadline: None,
            })
            .await
    }

    pub async fn worker_stopped(&self, worker_id: &str) -> InteropResult<()> {
        let origin = self
            .origin(worker_id)
            .ok_or_else(|| permission("cannot clear services for an unrelated worker"))?;
        let epoch = match origin {
            MirrorOrigin::A => self.plugin.epoch(),
            MirrorOrigin::B => self
                .current_provider
                .lock()
                .expect("current provider poisoned")
                .epoch(),
        };
        self.worker_stopped_for_epoch(worker_id, epoch).await
    }

    /// Clear native services and reconcile mirrors for one exact stopped epoch.
    /// A stale epoch that is no longer current is a no-op so a late revocation
    /// callback cannot clear a restarted worker's services or proxies.
    pub async fn worker_stopped_for_epoch(&self, worker_id: &str, epoch: u64) -> InteropResult<()> {
        let origin = self
            .origin(worker_id)
            .ok_or_else(|| permission("cannot clear services for an unrelated worker"))?;
        self.replace_from(origin, epoch, BTreeMap::new()).await
    }

    /// Test-only fault switch: while enabled, withdrawal for a current epoch
    /// fails before mutating mirror state so cleanup retry can be verified.
    #[doc(hidden)]
    pub fn set_withdrawal_fault_for_test(&self, enabled: bool) {
        self.withdrawal_fault.store(enabled, Ordering::Release);
    }

    /// Install B's fresh epoch handle without discarding A's native/mirrored
    /// state. The stable worker id is unchanged; only the live handle advances.
    pub async fn provider_restarted(&self, worker: WorkerHandle) -> InteropResult<()> {
        let _guard = self.reconcile.lock().await;
        if worker.id() != self.provider.id() {
            return Err(permission("restarted provider has a different worker id"));
        }
        let mut current = self
            .current_provider
            .lock()
            .expect("current provider poisoned");
        if worker.epoch() <= current.epoch() {
            return Err(invalid("restarted provider epoch did not advance"));
        }
        *current = worker;
        Ok(())
    }

    /// Withdraw both Kernel directions after all in-flight mirror edits have
    /// completed. Holding the reconcile lock across both edits prevents a late
    /// service report from advancing the same scope revision during shutdown.
    pub async fn withdraw_targets_for_shutdown(&self) -> Option<plugin_sdk::ComponentError> {
        let _guard = self.reconcile.lock().await;
        let mut failure = None;
        for direction in [MirrorDirection::ToA, MirrorDirection::ToB] {
            match self
                .kernel
                .set_target_async(&self.scope(direction), Target::default())
                .await
            {
                Ok(report) => {
                    if failure.is_none() {
                        failure = crate::host::startup_failure(&report).map(|message| {
                            Box::new(std::io::Error::other(message)) as plugin_sdk::ComponentError
                        });
                    }
                }
                Err(error) => {
                    if failure.is_none() {
                        failure = Some(Box::new(error) as plugin_sdk::ComponentError);
                    }
                }
            }
        }
        failure
    }

    pub async fn native(&self, origin: MirrorOrigin) -> Value {
        let state = self.state.lock().expect("mirror state poisoned");
        json!({ "services": state.native(origin).values().collect::<Vec<_>>() })
    }

    pub async fn mirrored(&self, direction: MirrorDirection) -> Value {
        let state = self.state.lock().expect("mirror state poisoned");
        json!({ "services": state.mirrored(direction).values().collect::<Vec<_>>() })
    }

    pub async fn describe(&self) -> Value {
        let state = self.state.lock().expect("mirror state poisoned");
        json!({
            "nativeA": { "services": state.native_a.values().collect::<Vec<_>>() },
            "nativeB": { "services": state.native_b.values().collect::<Vec<_>>() },
            "mirroredA": { "services": state.mirrored_a.values().collect::<Vec<_>>() },
            "mirroredB": { "services": state.mirrored_b.values().collect::<Vec<_>>() },
            "selected": state.selected.iter().map(|route| route.component_id()).collect::<Vec<_>>(),
            "stoppedEpochs": state.stopped_epochs.iter().map(|(origin, epoch)| {
                (format!("{origin:?}"), epoch)
            }).collect::<BTreeMap<_, _>>(),
        })
    }
}

impl ContractInvoker for ServiceMirror {
    fn call(&self, call: RoutedCall) -> BoxFuture {
        let this = self.clone();
        Box::pin(async move {
            if call.method != "report" {
                return Err(permission(
                    "only the service snapshot report operation is allowed",
                ));
            }
            let origin = this
                .origin(&call.consumer)
                .ok_or_else(|| permission("service snapshot consumer is not an attached worker"))?;
            let snapshot = parse_snapshot(call.payload)?;
            this.replace_report(origin, snapshot.epoch, snapshot.services)
                .await?;
            Ok(this.describe().await)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::DshFsService;
    use crate::host::SplitComponent;
    use std::path::{Path, PathBuf};

    #[test]
    fn wire_descriptors_match_all_known_contracts_exactly() {
        for service in MirrorService::ALL {
            let wire: WireContractDescriptor =
                serde_json::from_value(json!(service.descriptor())).unwrap();
            assert_eq!(MirrorService::from_wire(&wire).unwrap(), service);
        }
        let mut wrong: WireContractDescriptor = serde_json::from_value(json!(FS_CONTRACT)).unwrap();
        wrong.methods[0].sync = !wrong.methods[0].sync;
        assert!(MirrorService::from_wire(&wrong).is_err());
        let unknown: WireContractDescriptor = serde_json::from_value(json!({
            "service": "remote.call",
            "version": 1,
            "methods": [{"name": "call", "sync": false}],
        }))
        .unwrap();
        assert!(MirrorService::from_wire(&unknown).is_err());
    }

    #[test]
    fn duplicate_services_and_bad_snapshot_shapes_are_rejected() {
        let descriptor = json!(FS_CONTRACT);
        let duplicate = parse_snapshot(json!({
            "epoch": 1,
            "services": [descriptor.clone(), descriptor],
        }));
        assert!(duplicate.is_err());
        assert!(parse_snapshot(json!({ "services": [{"service": "dsh.fs"}] })).is_err());
    }

    fn all_routes() -> BTreeSet<MirrorRoute> {
        MirrorService::ALL
            .iter()
            .flat_map(|service| {
                [MirrorDirection::ToA, MirrorDirection::ToB].map(|direction| MirrorRoute {
                    direction,
                    service: *service,
                })
            })
            .collect()
    }

    #[test]
    fn an_identical_snapshot_has_no_reconcile_work() {
        let mut state = MirrorState::default();
        state.native_a.insert(MirrorService::Fs, FS_CONTRACT);
        let route = MirrorRoute {
            direction: MirrorDirection::ToB,
            service: MirrorService::Fs,
        };
        state.selected.insert(route);
        let repeated = plan(&state, &all_routes());
        assert!(repeated.additions.is_empty());
        assert!(repeated.removals.is_empty());
        assert_eq!(plan(&state, &all_routes()).additions.len(), 0);
    }

    #[test]
    fn uncommitted_changes_remain_in_the_next_reconcile_plan() {
        let mut state = MirrorState::default();
        state.native_b.insert(MirrorService::Fs, FS_CONTRACT);
        let route = MirrorRoute {
            direction: MirrorDirection::ToA,
            service: MirrorService::Fs,
        };
        assert_eq!(plan(&state, &all_routes()).additions, vec![route]);
        // A failed Kernel commit leaves selected untouched, so the same
        // addition must be attempted by a later snapshot.
        assert_eq!(plan(&state, &all_routes()).additions, vec![route]);
        state.selected.insert(route);
        state.native_b.clear();
        assert_eq!(plan(&state, &all_routes()).removals, vec![route]);
        // The same rule applies when the removal commit fails.
        assert_eq!(plan(&state, &all_routes()).removals, vec![route]);
    }

    #[test]
    fn unauthorized_native_advertisements_are_never_selected_or_pushed() {
        let mut state = MirrorState::default();
        state.native_b.insert(MirrorService::Fs, FS_CONTRACT);
        state
            .native_b
            .insert(MirrorService::SkillsProvider, SKILLS_PROVIDER_CONTRACT);
        let to_a_fs = MirrorRoute {
            direction: MirrorDirection::ToA,
            service: MirrorService::Fs,
        };
        // Even a stale selected route outside the allowlist is removed, not
        // pushed while removal is pending.
        let stale_forbidden = MirrorRoute {
            direction: MirrorDirection::ToA,
            service: MirrorService::SkillsProvider,
        };
        state.selected.insert(stale_forbidden);
        let allowed = BTreeSet::from([to_a_fs]);

        let snapshot = desired_snapshot(&state, MirrorDirection::ToA, &allowed);
        assert_eq!(
            snapshot.keys().copied().collect::<Vec<_>>(),
            [MirrorService::Fs]
        );
        let reconcile = plan(&state, &allowed);
        assert_eq!(reconcile.additions, vec![to_a_fs]);
        assert_eq!(reconcile.removals, vec![stale_forbidden]);

        let tool_fs_allowed: BTreeSet<MirrorRoute> =
            crate::host::allowed_mirror_routes(SplitComponent::ToolFs)
                .into_iter()
                .map(|(direction, service)| MirrorRoute { direction, service })
                .collect();
        assert!(
            !tool_fs_allowed
                .iter()
                .any(|route| route.service == MirrorService::SkillsProvider)
        );
        assert!(
            !desired_snapshot(&state, MirrorDirection::ToA, &tool_fs_allowed)
                .contains_key(&MirrorService::SkillsProvider)
        );
        assert!(
            plan(&state, &tool_fs_allowed)
                .additions
                .iter()
                .all(|route| route.service != MirrorService::SkillsProvider)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stopped_snapshot_epoch_cannot_republish_before_restart() {
        let temp = tempfile::tempdir().unwrap();
        let interop = Arc::new(Interop::new(temp.path()).unwrap());
        let node = std::env::var_os("AIOS_NODE").map_or_else(
            || PathBuf::from("/home/10361094/.config/nvm/versions/node/v24.22.3/bin/node"),
            Into::into,
        );
        let worker =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../interop/tests/fixtures/worker.mjs");
        let spec = |cwd: &Path| unified_adapter_interop::WorkerSpec {
            program: node.clone(),
            args: vec![worker.display().to_string()],
            cwd: Some(cwd.to_path_buf()),
            ..Default::default()
        };
        let plugin = interop.spawn(spec(temp.path())).await.unwrap();
        let provider = interop.spawn(spec(temp.path())).await.unwrap();
        let mirror = ServiceMirror::new(
            interop.clone(),
            Arc::new(host::builder().build()),
            "mirror-test",
            plugin.clone(),
            provider.clone(),
            all_routes()
                .into_iter()
                .map(|route| (route.direction, route.service))
                .collect(),
        );
        interop.stop(plugin.id()).await.unwrap();
        interop.stop(provider.id()).await.unwrap();
        mirror.worker_stopped(provider.id()).await.unwrap();
        let error = mirror
            .replace_report(
                MirrorOrigin::B,
                provider.epoch(),
                BTreeMap::from([(MirrorService::Fs, FS_CONTRACT)]),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), "binding_retired");
        assert!(
            mirror.describe().await["nativeB"]["services"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        interop.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_snapshot_epoch_cannot_republish_after_restart() {
        let temp = tempfile::tempdir().unwrap();
        let interop = Arc::new(Interop::new(temp.path()).unwrap());
        let node = std::env::var_os("AIOS_NODE").map_or_else(
            || PathBuf::from("/home/10361094/.config/nvm/versions/node/v24.22.3/bin/node"),
            Into::into,
        );
        let worker =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../interop/tests/fixtures/worker.mjs");
        let spec = |cwd: &Path| unified_adapter_interop::WorkerSpec {
            program: node.clone(),
            args: vec![worker.display().to_string()],
            cwd: Some(cwd.to_path_buf()),
            ..Default::default()
        };
        let plugin = interop.spawn(spec(temp.path())).await.unwrap();
        let provider = interop.spawn(spec(temp.path())).await.unwrap();
        let mirror = ServiceMirror::new(
            interop.clone(),
            Arc::new(host::builder().build()),
            "mirror-test",
            plugin,
            provider.clone(),
            all_routes()
                .into_iter()
                .map(|route| (route.direction, route.service))
                .collect(),
        );
        let next = interop.restart(provider.id()).await.unwrap();
        mirror.provider_restarted(next).await.unwrap();
        let error = mirror
            .replace_report(
                MirrorOrigin::B,
                provider.epoch(),
                BTreeMap::from([(MirrorService::Fs, FS_CONTRACT)]),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), "binding_retired");
        assert!(
            mirror.describe().await["nativeB"]["services"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        interop.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_worker_stopped_epoch_cannot_clear_restarted_provider_state() {
        let temp = tempfile::tempdir().unwrap();
        let interop = Arc::new(Interop::new(temp.path()).unwrap());
        let node = std::env::var_os("AIOS_NODE").map_or_else(
            || PathBuf::from("/home/10361094/.config/nvm/versions/node/v24.22.3/bin/node"),
            Into::into,
        );
        let worker =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../interop/tests/fixtures/worker.mjs");
        let spec = |cwd: &Path| unified_adapter_interop::WorkerSpec {
            program: node.clone(),
            args: vec![worker.display().to_string()],
            cwd: Some(cwd.to_path_buf()),
            ..Default::default()
        };
        let plugin = interop.spawn(spec(temp.path())).await.unwrap();
        let provider = interop.spawn(spec(temp.path())).await.unwrap();
        let mirror = ServiceMirror::new(
            interop.clone(),
            Arc::new(host::builder().build()),
            "mirror-test",
            plugin.clone(),
            provider.clone(),
            all_routes()
                .into_iter()
                .map(|route| (route.direction, route.service))
                .collect(),
        );
        let next = interop.restart(provider.id()).await.unwrap();
        mirror.provider_restarted(next.clone()).await.unwrap();
        mirror
            .state
            .lock()
            .expect("mirror state poisoned")
            .native_b
            .insert(MirrorService::Fs, FS_CONTRACT);

        // Late epoch-1 callback arrives after B already advanced to epoch 2.
        mirror
            .worker_stopped_for_epoch(provider.id(), provider.epoch())
            .await
            .unwrap();
        assert!(
            mirror
                .state
                .lock()
                .expect("mirror state poisoned")
                .native_b
                .contains_key(&MirrorService::Fs),
            "stale epoch must not clear epoch-2 native state"
        );

        interop.stop(plugin.id()).await.unwrap();
        interop.stop(next.id()).await.unwrap();
        mirror
            .worker_stopped_for_epoch(provider.id(), next.epoch())
            .await
            .unwrap();
        assert!(
            mirror
                .state
                .lock()
                .expect("mirror state poisoned")
                .native_b
                .is_empty()
        );
        interop.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unselected_proxy_does_not_provide_a_kernel_service() {
        let temp = tempfile::tempdir().unwrap();
        let interop = Arc::new(Interop::new(temp.path()).unwrap());
        let mut builder = host::builder();
        register_proxy_components(&mut builder, interop.clone(), "a", "b").unwrap();
        let kernel = Arc::new(builder.build());
        assert!(kernel.service::<DshFsService>("mirror-test").is_none());
        let report = kernel
            .set_target_async(
                "mirror-test",
                Target::from_ids(&["adapter.dsh.mirror.to-a.fs"]),
            )
            .await
            .unwrap();
        ensure_mounted(&report).unwrap();
        assert!(kernel.service::<DshFsService>("mirror-test").is_some());
        interop.shutdown().await.unwrap();
    }
}
