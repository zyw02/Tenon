//! Contracts derived from public methods use the regular service channel.
use plugin_sdk::{host, prelude::*};
use std::sync::Arc;

struct Catalog(u32);

#[service("shop.catalog", rename_all = "camelCase")]
impl Catalog {
    pub fn new() -> Self {
        Self(7)
    }
    fn offset(&self) -> u32 {
        self.0
    }

    #[method(skip)]
    pub fn debug_value(&self) -> u32 {
        self.offset()
    }

    pub async fn look_up(&self, ctx: &Ctx<'_, Call>, rows: Vec<Option<(String, u32)>>) -> Vec<u32> {
        assert!(!ctx.cancelled());
        rows.into_iter()
            .flatten()
            .map(|(_, id)| self.offset() + id)
            .collect()
    }

    #[method(name = "read")]
    pub fn get(&self, key: &str) -> Result<u32> {
        if key.is_empty() {
            return Err("missing key".into());
        }
        Ok(self.offset())
    }

    pub async fn join(&self, name: &str, ids: &[u32]) -> String {
        format!("{name}-{}", ids.len())
    }

    pub fn flush(&self) {}
}

#[tokio::test]
async fn inferred_bindings_share_the_ordinary_contract_and_admission() {
    assert_eq!(CatalogService::KEY, "shop.catalog");
    assert_eq!(CatalogService::VERSION, "1.0");
    assert_eq!(
        CatalogService::METHODS,
        &["lookUp", "read", "join", "flush"]
    );
    let declaration = Manifest::new("shop").provide::<CatalogService>(0);
    let plan = declaration.scheduling_declaration().unwrap();
    assert_eq!(plan.execution, Execution::Async);
    assert_eq!(plan.concurrency, Concurrency::Unlimited);
    let mut builder = host::builder();
    host::register(&mut builder, declaration, |ctx| {
        let catalog = Catalog::new();
        assert_eq!(catalog.debug_value(), 7);
        ctx.provide::<CatalogService>(catalog)
    })
    .unwrap();
    let kernel = builder.build();
    kernel
        .set_target("app", host::Target::from_ids(&["shop"]))
        .unwrap();
    let handle = kernel.service::<CatalogService>("app").unwrap();
    let catalog = CatalogService::bind(&handle);
    assert_eq!(
        catalog
            .look_up(vec![Some(("a".into(), 3)), None])
            .await
            .unwrap(),
        vec![10]
    );
    assert_eq!(catalog.get("a").unwrap(), 7);
    assert!(catalog.get("").is_err());
    assert_eq!(
        catalog.join("tag".into(), vec![2, 3]).await.unwrap(),
        "tag-2"
    );
    catalog.flush().unwrap();
    assert_eq!(handle.load().unwrap().unwrap().running, 0);
}

pub trait Label: Send + Sync {
    fn label(&self) -> &str;
}
impl Label for String {
    fn label(&self) -> &str {
        self
    }
}

struct Local;
#[service("local")]
impl Local {
    pub async fn visit(
        &self,
        item: Arc<dyn Label>,
        visitor: Arc<dyn Fn(String) -> ServiceFuture<'static, String> + Send + Sync>,
    ) -> Arc<dyn Label> {
        assert_eq!(visitor(item.label().to_owned()).await, "saw tea");
        item
    }
    pub fn formatter(&self) -> Arc<dyn Fn(&str) -> String + Send + Sync> {
        Arc::new(|s| s.to_uppercase())
    }
}

#[tokio::test]
async fn local_references_and_callbacks_keep_their_identity() {
    let mut builder = host::builder();
    host::register(
        &mut builder,
        Manifest::new("reader").provide::<LocalService>(0),
        |ctx| ctx.provide::<LocalService>(Local),
    )
    .unwrap();
    let kernel = builder.build();
    kernel
        .set_target("app", host::Target::from_ids(&["reader"]))
        .unwrap();
    let handle = kernel.service::<LocalService>("app").unwrap();
    let original: Arc<dyn Label> = Arc::new("tea".to_owned());
    let returned = LocalService::bind(&handle)
        .visit(
            original.clone(),
            Arc::new(|name| Box::pin(async move { format!("saw {name}") })),
        )
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&original, &returned));
    let format = LocalService::bind(&handle).formatter().unwrap();
    assert_eq!(format(returned.label()), "TEA");
}
