//! Approved service declarations use named bindings of one resident adapter.
//! The adapter carries owned payloads. Neither a guest type nor a guest
//! function pointer becomes part of the kernel catalog.
use super::{Export, Import, Kind, Proxy as ImageProxy, ReplicaImages, Result, Shape, Update};
use plugin_sdk::{
    Call, Ctx, Manifest, ManifestExt, Provision, ProvisionState, ServiceFuture,
    discovery::{
        __IncrementalServiceDispatch, IncrementalServiceService, request_charge, request_named,
    },
    host::{CallOptions, Kernel},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

const MAX_CONTRACTS: usize = 1024;

// The assembly catalog uses static addresses. Retain only validated contract
// names, with a process-wide bound. Shapes stay owned by their host catalog.
static NAMES: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

pub(super) fn base(key: &str) -> &str {
    key.split_once('#').map_or(key, |(key, _)| key)
}

pub(super) fn compatible(a: &Shape, b: &Shape) -> bool {
    base(&a.key) == base(&b.key)
        && a.version == b.version
        && a.methods == b.methods
        && a.signatures == b.signatures
        && a.affinity == b.affinity
}

// Only approved descriptors and product-selected addresses may enter this
// bounded table. A plugin cannot allocate permanent names from a request.
pub(super) fn intern(keys: &[&str], mode: super::Resolution) -> Result<Vec<&'static str>> {
    let mut names = NAMES.lock().expect("incremental service names");
    // Callers reject duplicate keys before reaching the process-wide table.
    let needed = keys.iter().filter(|key| !names.contains(key)).count();
    if names.len() + needed > MAX_CONTRACTS {
        return Err("incremental service contract capacity exhausted".into());
    }
    if mode == super::Resolution::Preview {
        return Ok(Vec::new());
    }
    Ok(keys
        .iter()
        .map(|&key| {
            if let Some(existing) = names.iter().copied().find(|&v| v == key) {
                return existing;
            }
            let name: &'static str = Box::leak(key.to_owned().into_boxed_str());
            names.push(name);
            name
        })
        .collect())
}

#[derive(Default)]
pub(super) struct Catalog(Mutex<BTreeMap<String, Arc<Contract>>>);

impl Catalog {
    pub(super) fn snapshot(&self) -> Self {
        Self(Mutex::new(
            self.0.lock().expect("incremental contracts").clone(),
        ))
    }

    pub(super) fn contains(&mut self, key: &str) -> bool {
        self.0
            .get_mut()
            .expect("incremental contracts")
            .keys()
            .any(|name| base(name) == key)
    }

    pub(super) fn resolve(
        &self,
        shapes: &[&Shape],
        mode: super::Resolution,
    ) -> Result<Vec<Arc<Contract>>> {
        let mut known = self.0.lock().expect("incremental contracts");
        let mut seen = BTreeMap::new();
        for shape in shapes {
            validate(shape)?;
            let family = base(&shape.key);
            if seen
                .insert(family, *shape)
                .is_some_and(|prev| !compatible(prev, shape))
                || known
                    .values()
                    .any(|c| base(c.name) == family && !compatible(&c.shape, shape))
            {
                return Err(
                    format!("incompatible incremental service contract {}", shape.key).into(),
                );
            }
            match known.get(&shape.key) {
                Some(entry) if &entry.shape != *shape => {
                    return Err(
                        format!("incompatible incremental service contract {}", shape.key).into(),
                    );
                }
                None if mode == super::Resolution::Replacement => {
                    return Err(
                        format!("unapproved incremental service contract {}", shape.key).into(),
                    );
                }
                _ => {}
            }
        }
        let keys = shapes.iter().map(|s| s.key.as_str()).collect::<Vec<_>>();
        let names = intern(&keys, mode)?;
        Ok(shapes
            .iter()
            .zip(names)
            .map(|(shape, name)| {
                known
                    .entry(shape.key.clone())
                    .or_insert_with(|| {
                        Arc::new(Contract {
                            name,
                            shape: (*shape).clone(),
                        })
                    })
                    .clone()
            })
            .collect())
    }
}

impl super::Plugin {
    /// Grant name-based lookups after Contracts::resolve. A compiled client
    /// must be resolved with its final grants so its imports match the policy.
    pub fn allow_discovery(mut self, grants: &[String]) -> Result<Self> {
        if self.compiled_discovery.is_some() {
            return Err(
                "change grants for compiled contracts by calling resolve_with_discovery again"
                    .into(),
            );
        }
        self.manifest = self.manifest.allow_discovery(grants)?;
        // An image deployed later can contain a client even when resolution
        // saw none. Check that image against the final grants, including clears.
        self.policy.grants = self.manifest.clone();
        Ok(self)
    }
}

impl super::Contracts {
    /// Inspect the live, named incremental services visible in this host scope.
    /// A retired schema in the catalog is not a live service.
    pub fn services(&self, kernel: &Kernel, scope: &str) -> Vec<Shape> {
        let Some(catalog) = &self.2 else {
            return Vec::new();
        };
        let contracts: Vec<_> = catalog
            .0
            .lock()
            .expect("incremental contracts")
            .values()
            .cloned()
            .collect();
        contracts
            .into_iter()
            .filter_map(|entry| {
                kernel.service_named::<IncrementalServiceService>(scope, entry.name)?;
                Some(entry.shape.clone())
            })
            .collect()
    }

    /// Trusted host ingress only. A plugin must use its own scoped ctx.
    pub async fn call(
        &self,
        kernel: &Kernel,
        scope: &str,
        key: &str,
        method: &str,
        payload: Value,
    ) -> Result<Value> {
        self.call_with(kernel, scope, key, method, payload, CallOptions::default())
            .await
    }

    /// Trusted ingress carrying the host's absolute deadline and charge.
    pub async fn call_with(
        &self,
        kernel: &Kernel,
        scope: &str,
        key: &str,
        method: &str,
        payload: Value,
        options: CallOptions,
    ) -> Result<Value> {
        let entry = self
            .2
            .as_ref()
            .and_then(|catalog| {
                catalog
                    .0
                    .lock()
                    .expect("incremental contracts")
                    .get(key)
                    .cloned()
            })
            .ok_or("service unavailable")?;
        let handle = kernel
            .service_named::<IncrementalServiceService>(scope, entry.name)
            .ok_or("service unavailable")?;
        entry.method(method, &payload)?;
        let options = options.at_least_bytes(request_charge(method, &payload)?);
        IncrementalServiceService::bind_with(&handle, options)
            .request(method.to_owned(), payload)
            .await
    }
}

fn identifier(value: &str, service: bool) -> bool {
    value.len() <= 128
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b) || (service && b == b'/'))
}

// Compiled traits and declared incremental bindings share the same method
// and version format. Namespace and named-binding policy belong to the host.
pub(super) fn valid_interface(shape: &Shape) -> bool {
    let version = shape
        .version
        .split_once('.')
        .and_then(|(a, b)| a.parse::<u16>().ok().zip(b.parse::<u16>().ok()));
    version.is_some_and(|(a, b)| shape.version == format!("{a}.{b}"))
        && (1..=128).contains(&shape.methods.len())
        && shape.methods.len() == shape.signatures.len()
        && shape.affinity.iter().all(|m| shape.methods.contains_key(m))
        && shape.methods.keys().all(|method| {
            identifier(method, false)
                && shape
                    .signatures
                    .get(method)
                    .is_some_and(|s| !s.trim().is_empty() && s.len() <= 4096)
        })
}

pub(super) fn validate(shape: &Shape) -> Result<()> {
    if !identifier(base(&shape.key), true)
        || shape
            .key
            .split_once('#')
            .is_some_and(|(_, n)| !identifier(n, false))
        || shape.key.starts_with("aios.")
        || !valid_interface(shape)
    {
        return Err(format!("invalid incremental service contract {}", shape.key).into());
    }
    Ok(())
}

pub(super) struct Contract {
    name: &'static str,
    shape: Shape,
}

impl super::Deployment {
    /// Bind an ordered group of named implementations from the same service.
    /// Selection grants access via the group only, never via individual names.
    pub fn bind_group(mut self, service: &str, name: &str, members: &[String]) -> Result<Self> {
        if !identifier(service, true) || !identifier(name, false) || members.len() > MAX_CONTRACTS {
            return Err("invalid group binding".into());
        }
        let key = format!("{service}#{name}");
        let Some(super::Import::Group(group)) = self.slot.factory.imports.get(key.as_str()) else {
            return Err(format!("undeclared group {key}").into());
        };
        let mut selected = std::collections::BTreeSet::new();
        let mut addresses = Vec::with_capacity(members.len());
        for member in members {
            if !identifier(member, false) || !selected.insert(member) {
                return Err("invalid or duplicate group member".into());
            }
            addresses.push(format!("{service}#{member}"));
        }
        let keys = addresses.iter().map(String::as_str).collect::<Vec<_>>();
        let names = intern(&keys, super::Resolution::Register)?;
        let targets = names.into_iter().map(Some).collect::<Vec<_>>();
        self.selection = self
            .selection
            .bind_group::<IncrementalServiceService>(group.name, &targets);
        Ok(self)
    }
}

pub(super) fn portable(shape: &Shape, version_field: &str) -> Value {
    let mut item =
        json!({"key":base(&shape.key),"methods":shape.methods.keys().collect::<Vec<_>>()});
    if let Some((_, alias)) = shape.key.split_once('#') {
        item["name"] = json!(alias);
    }
    item[version_field] = json!(shape.version);
    item
}

impl Contract {
    pub(super) fn declare(
        self: &Arc<Self>,
        manifest: Manifest,
        kind: Kind,
        imports: &mut super::Imports,
        exports: &mut Vec<Export>,
    ) -> Manifest {
        match kind {
            Kind::Group => {
                imports.insert(self.name, Import::Group(self.clone()));
                manifest.uses_group::<IncrementalServiceService>(self.name, 0)
            }
            Kind::Provide => {
                exports.push(Export::Incremental(self.clone()));
                manifest.provide_named::<IncrementalServiceService>(self.name, 0)
            }
            Kind::Inject | Kind::Optional => {
                imports.insert(self.name, Import::Incremental(self.clone()));
                match kind {
                    Kind::Inject => {
                        manifest.inject_named::<IncrementalServiceService>(self.name, 0)
                    }
                    _ => manifest.uses_optional_named::<IncrementalServiceService>(self.name, 0),
                }
            }
        }
    }

    pub(super) fn name(&self) -> &'static str {
        self.name
    }

    pub(super) fn present(&self, ctx: &Ctx<'_, Call>) -> Result<bool> {
        Ok(ctx
            .get_named::<IncrementalServiceService>(self.name)?
            .is_some())
    }

    pub(super) fn members(&self, ctx: &Ctx<'_, Call>) -> Result<(&'static str, usize)> {
        Ok((
            self.name,
            ctx.group_size::<IncrementalServiceService>(self.name)?,
        ))
    }
    pub(super) async fn invoke_member(
        &self,
        ctx: &Ctx<'_, Call>,
        index: usize,
        method: &str,
        payload: Value,
    ) -> Result<Value> {
        self.method(method, &payload)?;
        let charged = ctx.with_payload_floor(request_charge(method, &payload)?);
        let client = charged.group_member::<IncrementalServiceService>(self.name, index)?;
        client.request(method.to_owned(), payload).await
    }

    pub(super) fn invoke(
        &self,
        ctx: &Ctx<'_, Call>,
        method: &str,
        payload: Value,
    ) -> impl Future<Output = Result<Value>> {
        request_named(
            ctx,
            move |method, payload| {
                self.method(method, payload)?;
                Ok(self.name)
            },
            method,
            payload,
        )
    }

    fn method(&self, name: &str, payload: &Value) -> Result<()> {
        let &arity = self
            .shape
            .methods
            .get(name)
            .ok_or("unknown service method")?;
        if !match arity {
            0 => payload.is_null(),
            1 => true,
            n => payload
                .as_array()
                .is_some_and(|v| v.len() == usize::from(n)),
        } {
            return Err("wrong service argument count".into());
        }
        Ok(())
    }

    pub(super) fn provide(
        self: &Arc<Self>,
        ctx: &mut Ctx<'_, plugin_sdk::Setup>,
        target: Option<Arc<ImageProxy>>,
        check: Option<super::Check>,
    ) -> Result<Arc<dyn Update>> {
        let provision = ctx.register_slot::<IncrementalServiceService>(
            Some(self.name),
            target.map(|v| self.proxy(v)),
            check,
        )?;
        Ok(Arc::new(Registration(self.clone(), provision)))
    }

    pub(super) fn provide_replicas(
        self: &Arc<Self>,
        ctx: &mut Ctx<'_, plugin_sdk::Setup>,
        images: Arc<ReplicaImages>,
    ) -> plugin_sdk::StartResult {
        let contract = self.clone();
        ctx.provide_factory::<IncrementalServiceService>(Some(self.name), move |index| {
            Ok(contract.proxy(images.get(index)?))
        })
    }

    pub(super) fn proxy(
        self: &Arc<Self>,
        target: Arc<ImageProxy>,
    ) -> Box<dyn __IncrementalServiceDispatch> {
        Box::new(Proxy {
            contract: self.clone(),
            target,
        })
    }
}

struct Proxy {
    contract: Arc<Contract>,
    target: Arc<ImageProxy>,
}
// The resident bridge already returns a boxed future. Forward it directly
// instead of boxing an adapter that keeps a second copy of the call frame.
impl __IncrementalServiceDispatch for Proxy {
    fn __plugin_describe<'a>(
        &'a self,
        _ctx: kernel::CallContext<'a>,
    ) -> ServiceFuture<'a, Result<Value>> {
        Box::pin(async move { Ok(serde_json::to_value(&self.contract.shape)?) })
    }

    fn __plugin_request<'a>(
        &'a self,
        ctx: kernel::CallContext<'a>,
        method: String,
        payload: Value,
    ) -> ServiceFuture<'a, Result<Value>> {
        self.target.invoke_request(
            Ctx::from_invocation(ctx),
            self.contract.name,
            move |payload| {
                // Check the selected provider on first poll, before image entry.
                self.contract.method(&method, payload)?;
                Ok(method.into())
            },
            payload,
        )
    }
}

struct Registration(Arc<Contract>, Provision<IncrementalServiceService>);
impl Update for Registration {
    fn state(&self) -> ProvisionState {
        self.1.state()
    }
    fn edit(&self, change: super::Edit) -> ServiceFuture<'_, Result<bool>> {
        Box::pin(async move {
            match change {
                super::Edit::Notify => self.1.notify().await,
                super::Edit::Unset => self.1.unset().await,
                super::Edit::Dispose => self.1.dispose().await,
            }
        })
    }
    fn replacement_view(&self, control: &kernel::PluginControl) -> Result<kernel::ReplacementView> {
        self.1.replacement_view(control)
    }
    fn replace(
        &self,
        proxy: Arc<ImageProxy>,
        base: Option<kernel::ReplacementBase>,
    ) -> ServiceFuture<'_, plugin_sdk::StartResult> {
        Box::pin(async move { self.1.set_prepared(self.0.proxy(proxy), base).await })
    }
}
