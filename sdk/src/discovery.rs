//! Invocation-scoped clients returned by `ctx.get(name)`. A service may have a
//! declared wire codec or arrive later via an explicit product grant.
#[cfg(not(plugin_image))]
use crate::channel::ServiceCodec;
use crate::{Call, Ctx, Result, Value};

/// Catalog tools only. Enumerate the incremental grants of this invocation,
/// never the host registry, declared imports, private exports or other scopes.
/// Calling a service by name does not enumerate this catalog.
pub fn keys(ctx: &Ctx<'_, Call>) -> Result<Vec<String>> {
    #[cfg(plugin_image)]
    return ctx.discovered_names();
    #[cfg(not(plugin_image))]
    Ok(visible_service_keys(ctx)?
        .into_iter()
        .map(str::to_owned)
        .collect())
}

/// A client borrowed from one invocation. Each call goes through admission.
pub struct DynamicService<'a> {
    #[cfg(plugin_image)]
    inner: crate::services::NamedClient<'a>,
    #[cfg(not(plugin_image))]
    inner: Binding<'a>,
}

#[cfg(not(plugin_image))]
enum Binding<'a> {
    Preparing(Ctx<'a, Call>, String),
    Declared(Ctx<'a, Call>, &'static ServiceCodec),
    Incremental(IncrementalServiceClient<'a>),
}

/// The kernel returns sorted, host-owned names in the invocation snapshot.
/// Only used by the resident image loader. No reference points into a plugin.
#[cfg(not(plugin_image))]
#[doc(hidden)]
pub fn visible_service_keys(ctx: &Ctx<'_, Call>) -> Result<Vec<&'static str>> {
    Ok(ctx.0.discovered_names::<IncrementalServiceService>()?)
}

/// Default imports of the current component, including extra lookups the
/// host allowed after registration. These are not discovery grants.
#[cfg(not(plugin_image))]
#[doc(hidden)]
pub fn default_import_keys<'a>(ctx: &'a Ctx<'_, Call>) -> impl Iterator<Item = &'static str> + 'a {
    ctx.0.declared_imports().iter().filter_map(|import| {
        let key = import.key();
        (key.name.is_none() && !import.is_group()).then_some(key.service.name)
    })
}

impl DynamicService<'_> {
    /// The contract key, version, per-method arities and signature strings.
    pub async fn describe(&self) -> Result<Value> {
        #[cfg(plugin_image)]
        return self.inner.describe().await;
        #[cfg(not(plugin_image))]
        match &self.inner {
            Binding::Preparing(ctx, key) => {
                Box::pin(resolve(ctx, key)?.ok_or("service unavailable")?.describe()).await
            }
            Binding::Incremental(client) => client.describe().await,
            Binding::Declared(ctx, codec) => {
                use std::collections::BTreeMap;
                if !(codec.present)(ctx)? {
                    return Err("service unavailable".into());
                }
                Ok(serde_json::json!({
                    "key": codec.id.name,
                    "version": format!("{}.{}", codec.id.major, codec.minor),
                    "methods": codec.arities.iter().copied().collect::<BTreeMap<_, _>>(),
                    "signatures": codec.signatures.iter().copied().collect::<BTreeMap<_, _>>(),
                }))
            }
        }
    }

    /// No arguments use null, one uses its own JSON value, many use an array.
    pub async fn call(&self, method: &str, payload: Value) -> Result<Value> {
        #[cfg(plugin_image)]
        return self.inner.call(method, payload).await;
        #[cfg(not(plugin_image))]
        {
            let bytes = request_charge(method, &payload)?;
            match &self.inner {
                Binding::Preparing(ctx, key) => {
                    Box::pin(
                        resolve(ctx, key)?
                            .ok_or("service unavailable")?
                            .call(method, payload),
                    )
                    .await
                }
                Binding::Incremental(client) => {
                    IncrementalServiceClient(client.0.with_charge(bytes))
                        .request(method.to_owned(), payload)
                        .await
                }
                Binding::Declared(ctx, codec) => {
                    let charged = Ctx(ctx.0.with_payload_floor(bytes));
                    (codec.invoke)(&charged, method, payload).await
                }
            }
        }
    }
}

/// No ambient discovery during initialization. Only the dependencies selected
/// for this candidate are visible. Each call rechecks the actual binding.
pub(crate) fn resolve_startup<'a>(
    ctx: &'a Ctx<'_, crate::Setup>,
    key: &str,
) -> Result<Option<DynamicService<'a>>> {
    if key.contains('#') {
        return Ok(None);
    }
    #[cfg(plugin_image)]
    return Ok(ctx
        .discovered_client(key)?
        .map(|inner| DynamicService { inner }));
    #[cfg(not(plugin_image))]
    {
        use kernel::Service;
        let view = ctx.startup_view();
        if !view.0.declared_imports().iter().any(|i| {
            !i.is_group()
                && (i.key().name.is_none() && i.key().service.name == key
                    || i.key().service == IncrementalServiceService::ID
                        && i.key().name == Some(key))
        }) || resolve(&view, key)?.is_none()
        {
            return Ok(None);
        }
        Ok(Some(DynamicService {
            inner: Binding::Preparing(view, key.to_owned()),
        }))
    }
}

#[cfg(plugin_image)]
pub(crate) fn resolve<'a>(ctx: &'a Ctx<'_, Call>, key: &str) -> Result<Option<DynamicService<'a>>> {
    if key.contains('#') {
        return Ok(None);
    }
    Ok(ctx
        .discovered_client(key)?
        .map(|inner| DynamicService { inner }))
}

#[cfg(not(plugin_image))]
pub(crate) fn resolve<'a>(ctx: &'a Ctx<'_, Call>, key: &str) -> Result<Option<DynamicService<'a>>> {
    use kernel::Service;
    if key.contains('#') {
        return Ok(None);
    }
    let imports = ctx.0.declared_imports();
    // Dylib contracts unknown to the host at build time use named slots of
    // one resident service. Their declared imports retain the configured route.
    if let Some(import) = imports
        .iter()
        .find(|i| i.key().service == IncrementalServiceService::ID && i.key().name == Some(key))
    {
        if import.is_group() {
            return Ok(None);
        }
        let name = import.key().name.expect("matched a named import");
        return Ok(ctx
            .get_named::<IncrementalServiceService>(name)?
            .map(|client| DynamicService {
                inner: Binding::Incremental(client),
            }));
    }
    // A declared key wins even if it is absent or private. Never try a second
    // path via a wildcard grant. Named/group bindings have their own APIs.
    let mut declared = imports.iter().filter(|i| i.key().service.name == key);
    if let Some(first) = declared.next() {
        let mut defaults = std::iter::once(first)
            .chain(declared)
            .filter(|i| !i.is_group() && i.key().name.is_none());
        let Some(import) = defaults.next() else {
            return Ok(None);
        };
        if defaults.next().is_some() {
            return Err("ambiguous service version, pass the contract marker to ctx.get".into());
        }
        let codec = import
            .codec::<ServiceCodec>()
            .filter(|c| c.id == import.key().service)
            .ok_or("service has no wire codec, pass the contract marker to ctx.get")?;
        if !(codec.present)(ctx)? {
            return Ok(None);
        }
        return Ok(Some(DynamicService {
            inner: Binding::Declared(Ctx(ctx.0.with_payload_floor(0)), codec),
        }));
    }
    Ok(ctx
        .0
        .get_discovered::<IncrementalServiceService>(key)?
        .map(|client| DynamicService {
            inner: Binding::Incremental(client),
        }))
}

// Host-side adapter. Only owned values cross the plugin boundary. All live
// services share one resident marker but retain their own named addresses.
#[cfg(not(plugin_image))]
#[doc(hidden)]
#[crate::service(
    key = "aios.native.incremental",
    version = "1.0",
    accessor = "incremental_service"
)]
#[__slot_separator('#')]
pub trait IncrementalService {
    async fn request(&self, ctx: &Ctx<'_, Call>, method: String, payload: Value) -> Result<Value>;
    async fn describe(&self) -> Result<Value>;
}

#[cfg(not(plugin_image))]
impl IncrementalServiceClient<'_> {
    /// The local adapter is deliberately not an automatically exportable wire
    /// service. An explicit route still needs the wire client's cancellation
    /// and post-admission outcome semantics.
    #[doc(hidden)]
    pub async fn routed_request(&self, method: String, payload: Value) -> Result<Value> {
        let charge = request_charge(&method, &payload)?;
        crate::channel::invoke_dependency(None, &self.0, charge, move |api, ctx| {
            api.__plugin_request(ctx, method, payload)
        })
        .await
    }
}

/// Account for the full JSON body without constructing a second copy.
#[cfg(not(plugin_image))]
#[doc(hidden)]
pub fn request_charge(method: &str, payload: &Value) -> Result<usize> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(chunk.len());
            Ok(chunk.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut bytes = Counter(method.len());
    serde_json::to_writer(&mut bytes, payload)?;
    Ok(bytes.0)
}

/// Resident transport only. Validate the declared method on first poll, then
/// resolve its name under the caller's original view. Keep both the wire
/// charge and the generated client's argument floor.
#[cfg(not(plugin_image))]
#[doc(hidden)]
pub async fn request_named(
    ctx: &Ctx<'_, Call>,
    validate: impl FnOnce(&str, &Value) -> Result<&'static str>,
    method: &str,
    mut payload: Value,
) -> Result<Value> {
    let name = validate(method, &payload)?;
    let bytes = request_charge(method, &payload)?
        .max(method.len().saturating_add(std::mem::size_of_val(&payload)));
    ctx.0
        .invoke_named_charged_async::<IncrementalServiceService, _>(
            name,
            bytes,
            // The one-shot dispatch borrows its inputs while queued. Move the
            // payload into the provider only after admission.
            |api, call| api.__plugin_request(call, method.to_owned(), payload.take()),
        )
        .await?
        .ok_or("incremental dependency unavailable")?
}
