extern crate plugin_abi as plugin_sdk;

#[cfg(not(text_v2))]
include!("text_service.rs");
#[cfg(text_v2)]
use plugin_sdk::prelude::*;
#[cfg(text_v2)]
#[service(key = "text", version = "2.0", wire, rename_all = "camelCase")]
pub trait Text {
    async fn read_value(&self, n: u64) -> Result<String>;
}

include!("typed_reader_contract.rs");

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

struct Private;
impl Text for Private {
    async fn read_value(&self, n: u64) -> Result<String> {
        Ok(format!("private-{n}"))
    }
}
struct ReaderImpl(Option<String>, Arc<AtomicBool>, ScopeLabel);

impl Reader for ReaderImpl {
    async fn read(&self, ctx: &Ctx<'_, Call>, n: u64) -> Result<Option<String>> {
        if n == 42 {
            let local = ctx.isolate::<TextService>(Some(self.2));
            let text = local
                .get::<TextService>()?
                .ok_or("missing private service")?;
            return Ok(Some(text.read_value(n).await?));
        }
        if self.1.load(Ordering::Acquire) != ctx.get::<TextService>()?.is_some() {
            return Err("inject did not follow provider visibility".into());
        }
        let Some(text) = ctx.get::<TextService>()? else {
            return Ok(None);
        };
        Ok(Some(text.read_value(n).await?))
    }

    async fn at_start(&self) -> Result<Option<String>> {
        Ok(self.0.clone())
    }
}

#[cfg_attr(
    not(explicit_text),
    plugin(name = "typed-reader", provide(ReaderService))
)]
#[cfg_attr(
    explicit_text,
    plugin(name = "typed-reader", provide(ReaderService), optional(TextService))
)]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    if let Some(path) = ctx.config().strip_prefix("mark:") {
        std::fs::write(path, b"called").map_err(|e| e.to_string())?;
    }
    let initial = match ctx.get::<TextService>()? {
        Some(text) => Some(text.read_value(7).await?),
        None => None,
    };
    if ctx.config() == "get-only" || ctx.config().starts_with("mark:") {
        // No children or effects. The host may replace just this service.
        let flag = Arc::new(AtomicBool::new(initial.is_some()));
        return ctx.provide::<ReaderService>(ReaderImpl(initial, flag, ScopeLabel::new()));
    }
    let active = Arc::new(AtomicBool::new(false));
    if ctx.config() == "deny" {
        if ctx.inject::<TextService>(|_| Ok(())).is_ok()
            || ctx
                .isolate::<TextService>(None)
                .provide::<TextService>(Private)
                .is_ok()
        {
            return Err("denied contract accepted".into());
        }
        return ctx.provide::<ReaderService>(ReaderImpl(initial, active, ScopeLabel::new()));
    }
    let flag = active.clone();
    ctx.inject::<TextService>(move |child| {
        flag.store(true, Ordering::Release);
        let flag = flag.clone();
        child.defer(move |_| {
            flag.store(false, Ordering::Release);
            Ok(())
        });
        Ok(())
    })?;
    let label = ScopeLabel::new();
    {
        let mut ctx = ctx.isolate::<TextService>(Some(label));
        ctx.provide::<TextService>(Private)?;
        ctx.set::<TextService>(Private)?;
        // Publication is pending. Never fall through to the public provider.
        assert!(ctx.get::<TextService>()?.is_none());
        assert!(ctx.discovered_client("text")?.is_none());
        assert!(ctx.text().read_value(1).await.is_err());
        ctx.inject_async::<TextService>(move |mut child| {
            Box::pin(async move {
                let bound = child.get::<TextService>()?.ok_or("missing child binding")?;
                assert_eq!(bound.read_value(2).await?, "private-2");
                assert_eq!(child.text().read_value(3).await?, "private-3");
                let by_name = child
                    .discovered_client("text")?
                    .ok_or("missing named binding")?;
                assert_eq!(by_name.call("readValue", 4.into()).await?, "private-4");
                {
                    let same = child.isolate::<TextService>(Some(label));
                    assert!(same.get::<TextService>()?.is_some());
                }
                let fresh = child.isolate::<TextService>(None);
                assert!(fresh.get::<TextService>()?.is_none());
                assert!(fresh.discovered_client("text")?.is_none());
                assert!(fresh.text().read_value(5).await.is_err());
                Ok(())
            })
        })?;
    }
    ctx.provide::<ReaderService>(ReaderImpl(initial, active, label))
}
