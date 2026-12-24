//! Typed forwarding on the selected service binding. An alias owns neither
//! the implementation nor an extra service grant, channel, or global registry.
use crate::{Contract, Ctx, Result, Setup};
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};

struct Enabled {
    aliases: Box<[&'static str]>,
    active: AtomicBool,
}

/// Early removal only disables the shortcuts. The regular service is
/// unaffected. A retained handle never keeps the provider loaded.
pub struct Mixin(Weak<Enabled>);
impl Mixin {
    pub fn dispose(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|state| state.active.swap(false, Ordering::AcqRel))
    }
}

impl Ctx<'_, Setup> {
    /// Provide a service and selected typed ctx aliases in a single operation.
    /// Define the available names on contract methods with scoped_mixin.
    /// A normal provide() never enables a scoped alias.
    pub fn mixin<S: Contract>(
        &mut self,
        source: impl Into<Box<S::Api>>,
        names: &[&str],
    ) -> Result<Mixin> {
        if names.is_empty() || names.len() > S::SCOPED_MIXINS.len() {
            return Err("expected a non-empty subset of the contract's mixins".into());
        }
        let mut aliases = Vec::with_capacity(names.len());
        for name in names {
            let alias = S::SCOPED_MIXINS
                .iter()
                .copied()
                .find(|v| v == name)
                .ok_or_else(|| format!("unknown mixin {name} for {}", S::ID))?;
            if aliases.contains(&alias) {
                return Err(format!("duplicate mixin {alias}").into());
            }
            aliases.push(alias);
        }
        let enabled = Arc::new(Enabled {
            aliases: aliases.into_boxed_slice(),
            active: AtomicBool::new(true),
        });
        let handle = Mixin(Arc::downgrade(&enabled));
        self.extend(enabled).provide::<S>(source)?;
        Ok(handle)
    }
}

/// Called by generated clients inside the original provider's admission.
/// Uses the provider's labels, never caller-supplied metadata.
#[doc(hidden)]
pub fn check_mixin<S: Contract>(
    ctx: &kernel::CallContext<'_>,
    name: &'static str,
) -> Result<()> {
    if ctx.meta::<Arc<Enabled>>().is_some_and(|enabled| {
        enabled.active.load(Ordering::Acquire) && enabled.aliases.contains(&name)
    }) {
        Ok(())
    } else {
        Err(format!("mixin {name} is inactive for {}", S::ID).into())
    }
}
