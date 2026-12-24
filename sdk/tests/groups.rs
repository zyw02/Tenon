use plugin_sdk::{
    host::{self, ComponentSelection, Target},
    prelude::*,
};

#[service(key = "format", version = "1.0")]
trait Format {
    fn id(&self) -> Result<String>;
    async fn apply(&self, text: String) -> Result<String>;
}
struct Formatter(&'static str);
impl Format for Formatter {
    fn id(&self) -> Result<String> {
        Ok(self.0.into())
    }
    async fn apply(&self, mut text: String) -> Result<String> {
        text.push_str(self.0);
        Ok(text)
    }
}
#[service(key = "pipeline", version = "1.0")]
trait Pipeline {
    async fn process(&self, c: &Ctx<'_, Call>) -> Result<String>;
}
struct Reader;
impl Pipeline for Reader {
    async fn process(&self, c: &Ctx<'_, Call>) -> Result<String> {
        assert!(c.get_group::<FormatService>("unknown").is_err());
        assert!(c.get_named::<FormatService>("steps").is_err());
        assert!(c.get_named::<FormatService>("a").is_err());
        let mut out = String::new();
        for step in c.get_group::<FormatService>("steps")? {
            let id = step.id()?;
            out = step.apply(out).await?;
            assert!(out.ends_with(&id));
        }
        Ok(out)
    }
}
#[tokio::test]
async fn ordered_group_clients_resolve_the_declared_edge_and_recheck_each_member() {
    let mut builder = host::builder();
    for name in ["a", "b"] {
        host::register(
            &mut builder,
            Manifest::new(name).provide_named::<FormatService>(name, 0),
            move |c| c.provide_named::<FormatService>(name, Formatter(name)),
        )
        .unwrap();
    }
    host::register(
        &mut builder,
        Manifest::new("reader")
            .uses_group::<FormatService>("steps", 0)
            .provide::<PipelineService>(0),
        |ctx| {
            for entry in ctx.get_group::<FormatService>("steps")? {
                entry.id()?;
            }
            ctx.provide::<PipelineService>(Reader)
        },
    )
    .unwrap();
    let k = builder.build();
    for (members, want) in [
        (vec![Some("b"), Some("a")], "ba"),
        (vec![Some("a"), Some("b")], "ab"),
        (vec![], ""),
    ] {
        let selected = [
            ComponentSelection::new("reader").bind_group::<FormatService>("steps", &members),
            ComponentSelection::new("a"),
            ComponentSelection::new("b"),
        ];
        k.set_target("s", Target::new(&selected)).unwrap();
        let handle = k.service::<PipelineService>("s").unwrap();
        assert_eq!(
            PipelineService::bind(&handle).process().await.unwrap(),
            want
        );
    }
}
