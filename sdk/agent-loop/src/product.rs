//! Host policy. Only this module deals with installation or resource budgets.
use crate::{agent_loop, contracts::*, engine, model, registry, session, stock};
use plugin_sdk::{
    host::{self, ChannelLimits, Kernel, QueueLimits, Target},
    prelude::*,
};
use std::{num::NonZeroUsize, path::PathBuf, sync::Arc, time::Duration};

pub const COMPONENTS: &[&str] = &[
    "agent-loop",
    "agent",
    "replay-model",
    "tool-registry-ptc",
    "ptc-runtime",
    "tool-fs",
    "price-book",
    "tool-call-timeout-policy",
];

/// Runtime owned by the product. The plugins never create a runtime or pool.
pub fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(4)
        .enable_all()
        .build()?)
}

#[derive(Clone, Debug)]
pub struct Product {
    pub root: PathBuf,
    pub read_meter: Arc<stock::Meter>,
    pub dispatch_meter: Arc<registry::DispatchMeter>,
    pub turns: usize,
    pub programs: usize,
    pub files: usize,
    pub queued: usize,
    pub model_delay: Duration,
    pub storage_delay: Duration,
    pub policy: registry::Policy,
}

impl Product {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            read_meter: Arc::default(),
            dispatch_meter: Arc::default(),
            turns: 128,
            programs: 32,
            files: 32,
            queued: 4096,
            model_delay: Duration::from_millis(25),
            storage_delay: Duration::ZERO,
            policy: registry::Policy::default(),
        }
    }

    pub async fn mount(&self) -> Result<Kernel> {
        let mut b = host::builder();
        let queue = if self.queued == 0 {
            QueueLimits::NONE
        } else {
            QueueLimits::new(self.queued, 32 << 20)?
        };
        let limits = |n| -> Result<_> {
            Ok(ChannelLimits::new(
                NonZeroUsize::new(n).ok_or("empty service budget")?,
                queue,
            ))
        };
        b.default_service_channel(limits(self.turns)?);
        b.service_channel("ptc-runtime", limits(self.programs)?);
        b.service_channel("tool-fs", limits(self.files)?);
        // An outer hook may wait for all its children. Reserve enough room
        // for one outer hook per turn and all allowed nested calls per VM.
        // This bound is independent of the chosen serial/parallel window.
        let nested = self
            .turns
            .min(self.programs)
            .checked_mul(usize::from(Order::MAX_PARTS) + 1)
            .ok_or("nested budget overflow")?;
        let hooks = self
            .turns
            .checked_add(nested)
            .ok_or("hook budget overflow")?;
        b.service_channel("tool-call-timeout-policy", limits(hooks)?);
        let model_delay = self.model_delay;
        let prices: Arc<[u32]> = serde_json::from_slice::<Vec<u32>>(
            &tokio::fs::read(self.root.join("prices.json")).await?,
        )?
        .into();
        session::register(&mut b)?;
        agent_loop::register(&mut b)?;
        engine::register(&mut b)?;
        registry::register(&mut b, self.policy)?;
        stock::register(
            &mut b,
            stock::Files {
                directory: self.root.clone(),
                meter: self.read_meter.clone(),
                extra_delay: self.storage_delay,
            },
        )?;
        host::register(&mut b, model::manifest(), move |ctx| {
            ctx.provide::<LlmService>(model::Replay(model_delay))
        })?;
        host::register(&mut b, stock::prices_manifest(), move |ctx| {
            ctx.provide::<PricesService>(stock::Book(prices.clone()))
        })?;
        let meter = self.dispatch_meter.clone();
        host::register(&mut b, registry::timeout_manifest(), move |ctx| {
            registry::timeout_apply(ctx, meter.clone())
        })?;
        let k = b.build();
        k.set_target_async("demo", Target::from_ids(COMPONENTS))
            .await?;
        Ok(k)
    }
}

pub fn manifests() -> Result<Vec<serde_json::Value>> {
    [
        agent_loop::manifest(),
        session::manifest(),
        model::manifest(),
        registry::manifest(),
        engine::manifest(),
        stock::manifest(),
        stock::prices_manifest(),
        registry::timeout_manifest(),
    ]
    .iter()
    .map(|m| plugin_sdk::plugin_json(m, env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")))
    .collect()
}
