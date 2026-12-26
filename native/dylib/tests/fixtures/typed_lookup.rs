extern crate plugin_abi as plugin_sdk;

include!("text_service.rs");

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

#[plugin(name = "typed-reader")]
pub async fn apply(ctx: _) {
    let initial = match ctx.get::<TextService>()? {
        Some(text) => Some(text.read_value(7).await?),
        None => None,
    };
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
    }
    ctx.provide::<ReaderService>(ReaderImpl(initial, active, label))
}
