//! Explicit local grants. A peer may never supply an arbitrary factory,
//! component id, scope, implementation path, or execution budget.
use super::*;
use crate::catalog::{Export, Import};
use crate::protocol::{Key, Topic};
use plugin_sdk::channel::{Remote, WireService};
use plugin_sdk::host::{QueueLimits, ServiceSchedule};
use plugin_sdk::{Concurrency, Replication};
use std::{num::NonZeroUsize, time::Duration};

/// Per connection, in addition to each provider's normal kernel limits.
/// Incoming work and queued writes each have a separate byte budget.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_frame: usize,
    pub buffered_bytes: usize,
    pub pending: usize,
    pub heartbeat: Duration,
    pub idle: Duration,
    pub timeout: Duration,
    pub handshake: Duration,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_frame: 1 << 20,
            buffered_bytes: 8 << 20,
            pending: 1024,
            heartbeat: Duration::from_secs(10),
            idle: Duration::from_secs(35),
            timeout: Duration::from_secs(30),
            handshake: Duration::from_secs(5),
        }
    }
}
impl Limits {
    /// Check a proposed policy before starting a node. Node startup also
    /// enforces these bounds. A valid policy does not guarantee peer health.
    pub fn validate(&self) -> Result<()> {
        if !(1024..=16 << 20).contains(&self.max_frame)
            || !(self.max_frame..=(1 << 30).min(tokio::sync::Semaphore::MAX_PERMITS))
                .contains(&self.buffered_bytes)
            || !(1..=65536).contains(&self.pending)
            || !crate::rules::valid_timing(
                self.heartbeat.as_nanos(),
                self.idle.as_nanos(),
                self.timeout.as_nanos(),
                self.handshake.as_nanos(),
            )
        {
            return Err("invalid bridge limits".into());
        }
        Ok(())
    }
    pub(crate) fn schedule(self) -> Result<ServiceSchedule> {
        Ok(ServiceSchedule::new(
            Concurrency::Unlimited,
            Replication::Singleton,
            NonZeroUsize::MIN,
            NonZeroUsize::new(self.pending).ok_or("invalid pending limit")?,
            QueueLimits::new(self.pending, self.buffered_bytes)?,
        )?
        .with_timeout(self.timeout))
    }
}

pub(crate) type Configure = dyn Fn(&Value) -> Result<ComponentSelection<'static>> + Send + Sync;
#[derive(Clone)]
pub(crate) struct Allowed {
    pub id: Id,
    /// Preconfigured host companions, such as the exact service export.
    /// The wire can only request or release the complete local selection.
    pub companions: Vec<ComponentSelection<'static>>,
    pub configure: Arc<Configure>,
}

impl Allowed {
    pub(crate) fn components(&self) -> impl Iterator<Item = Id> + '_ {
        std::iter::once(self.id).chain(self.companions.iter().map(|c| c.id()))
    }
}

/// A node-specific import, export and activation policy, configured by the host.
pub struct Peer {
    pub(crate) id: String,
    pub(crate) inbox: Id,
    pub(crate) discover: bool,
    pub(crate) transit: bool,
    pub(crate) takeover: bool,
    pub(crate) reconnect: ReconnectPolicy,
    pub(crate) private: BTreeSet<String>,
    pub(crate) scope: Option<String>,
    pub(crate) exports: BTreeMap<Key, Export>,
    pub(crate) imports: BTreeMap<Key, Import>,
    pub(crate) plugins: BTreeMap<Id, Allowed>,
    pub(crate) send: BTreeSet<Topic>,
    pub(crate) receive: BTreeSet<Topic>,
    pub(crate) topics: Vec<events::Definition>,
    pub(crate) desired: Desired,
    #[cfg(feature = "references")]
    pub(crate) references: Option<crate::references::Scope>,
    #[cfg(feature = "references")]
    pub(crate) relay_references: bool,
}
impl Peer {
    pub fn new(name: &str) -> Self {
        Self {
            id: name.into(),
            inbox: "",
            discover: false,
            transit: false,
            takeover: false,
            reconnect: ReconnectPolicy::default(),
            private: Default::default(),
            scope: None,
            exports: BTreeMap::new(),
            imports: BTreeMap::new(),
            plugins: BTreeMap::new(),
            send: BTreeSet::new(),
            receive: BTreeSet::new(),
            topics: vec![],
            desired: Desired::new(),
            #[cfg(feature = "references")]
            references: None,
            #[cfg(feature = "references")]
            relay_references: false,
        }
    }

    /// Share this product's public wire contracts with a trusted peer.
    /// Private scopes, non-wire services and unrelated APIs stay local.
    pub fn discover(&mut self) -> &mut Self {
        self.discover = true;
        self
    }
    /// Permit an authenticated reconnect to replace the old session for
    /// this peer. The old grants must be revoked before the new ones appear.
    pub fn takeover(&mut self) -> &mut Self {
        self.takeover = true;
        self
    }
    /// Configure the host dialer's transport retry behavior for this peer.
    pub fn reconnect_policy(&mut self, policy: ReconnectPolicy) -> &mut Self {
        self.reconnect = policy;
        self
    }
    /// Permit public capabilities to cross an intermediary in the same
    /// trust domain. Both legs have to opt in.
    pub fn transit(&mut self) -> &mut Self {
        self.discover = true;
        self.transit = true;
        self
    }
    pub(crate) fn permits_relay(&self, service: &str) -> bool {
        #[cfg(feature = "references")]
        if service == "bridge.references" {
            return self.relay_references;
        }
        !service.starts_with("bridge.")
    }
    /// Keep every major version and named instance of this contract local
    /// on this link. Incompatible with a manual grant for the same key.
    pub fn private(&mut self, key: &str) -> Result<&mut Self> {
        if !valid(key) || !self.private.insert(key.into()) {
            return Err("invalid or repeated private contract".into());
        }
        Ok(self)
    }
    /// Optionally require this authenticated peer to select a specific product scope.
    pub fn expect_scope(&mut self, scope: impl Into<String>) -> Result<&mut Self> {
        let scope = scope.into();
        if !valid(&scope) {
            return Err("invalid peer scope".into());
        }
        self.scope = Some(scope);
        Ok(self)
    }

    /// Share a local service. Only declared wire methods may leave this scope.
    pub fn export<S: WireService>(&mut self) -> Result<&mut Self> {
        self.export_methods::<S>(None, S::METHODS)
    }
    pub fn export_methods<S: WireService>(
        &mut self,
        name: Option<Id>,
        methods: &[Id],
    ) -> Result<&mut Self> {
        self.add_export::<S>(name, methods, false)
    }
    /// Permit forwarding this one service through a trusted intermediate node.
    /// It still requires an explicit import on each hop.
    pub fn relay<S: WireService>(&mut self, name: Option<Id>, methods: &[Id]) -> Result<&mut Self> {
        self.add_export::<S>(name, methods, true)
    }
    fn add_export<S: WireService>(
        &mut self,
        name: Option<Id>,
        methods: &[Id],
        relay: bool,
    ) -> Result<&mut Self> {
        self.insert_export(Export::new::<S>(name, methods, relay)?)
    }
    #[cfg(feature = "routing")]
    pub(crate) fn export_methods_at_minor<S: WireService>(
        &mut self,
        name: Id,
        methods: &[Id],
        minor: u16,
    ) -> Result<&mut Self> {
        if minor > S::MINOR {
            return Err("export revision exceeds its codec".into());
        }
        let mut spec = Export::new::<S>(Some(name), methods, false)?;
        spec.shape.minor = minor;
        self.insert_export(spec)
    }
    fn insert_export(&mut self, spec: Export) -> Result<&mut Self> {
        if self.exports.contains_key(&spec.shape.key) {
            return Err("duplicate export".into());
        }
        self.exports.insert(spec.shape.key.clone(), spec);
        Ok(self)
    }
    /// Register a proxy factory for this contract. No proxy is instantiated
    /// until a compatible service is advertised on this authenticated link.
    pub fn import<S: WireService>(&mut self, component: Id) -> Result<&mut Self>
    where
        Box<S::Api>: From<Remote<S>>,
    {
        self.import_methods::<S>(component, None, S::METHODS)
    }
    pub fn import_methods<S: WireService>(
        &mut self,
        component: Id,
        name: Option<Id>,
        methods: &[Id],
    ) -> Result<&mut Self>
    where
        Box<S::Api>: From<Remote<S>>,
    {
        self.import_as::<S>(component, name, name, methods)
    }
    /// Give the remote binding a local name. This allows a local provider
    /// and several remote providers of the same contract to coexist.
    pub fn import_as<S: WireService>(
        &mut self,
        component: Id,
        remote: Option<Id>,
        local: Option<Id>,
        methods: &[Id],
    ) -> Result<&mut Self>
    where
        Box<S::Api>: From<Remote<S>>,
    {
        let spec = Import::new::<S>(component, remote, local, methods)?;
        if self.imports.contains_key(&spec.shape.key) {
            return Err("duplicate import".into());
        }
        self.imports.insert(spec.shape.key.clone(), spec);
        Ok(self)
    }

    /// Only pre-registered, host-selected plugins can be activated. The wire
    /// name is independent of the local component id.
    pub fn allow_plugin(&mut self, alias: Id, component: Id) -> Result<&mut Self> {
        self.permit(alias, component, move |v| {
            if !v.is_null() {
                return Err("plugin takes no configuration".into());
            }
            Ok(ComponentSelection::new(component))
        })
    }
    pub fn allow_configured<C: Send + Sync + 'static>(
        &mut self,
        alias: Id,
        component: Id,
        decode: impl Fn(&Value) -> Result<C> + Send + Sync + 'static,
    ) -> Result<&mut Self> {
        self.permit(alias, component, move |v| {
            Ok(ComponentSelection::configured(component, decode(v)?))
        })
    }
    pub(crate) fn permit(
        &mut self,
        alias: Id,
        component: Id,
        configure: impl Fn(&Value) -> Result<ComponentSelection<'static>> + Send + Sync + 'static,
    ) -> Result<&mut Self> {
        if !valid(alias) || !valid(component) || self.plugins.contains_key(alias) {
            return Err("invalid or duplicate plugin grant".into());
        }
        self.plugins.insert(
            alias,
            Allowed {
                id: component,
                configure: Arc::new(configure),
                companions: Vec::new(),
            },
        );
        Ok(self)
    }

    /// Desired remote rows survive transient disconnects. No request is replayed.
    pub fn request(&mut self, alias: &str, config: Value) -> Result<&mut Self> {
        if !valid(alias) || self.desired.contains_key(alias) {
            return Err("invalid or duplicate plugin request".into());
        }
        self.desired.insert(alias.to_owned(), config);
        Ok(self)
    }
}
