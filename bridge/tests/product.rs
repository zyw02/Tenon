#![cfg(unix)]
use bridge::{Node, NodeBuilder, NodeConfig, ProductBuilder, Result};
use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::MetadataExt, path::PathBuf, time::Duration};
use tokio::time::timeout;

#[service(key = "echo", version = "1.0", wire)]
trait Echo {
    async fn echo(&self, text: String) -> Result<String>;
}
struct Impl(String);
impl Echo for Impl {
    async fn echo(&self, text: String) -> Result<String> {
        Ok(format!("{}:{text}", self.0))
    }
}
#[service(key = "secret", version = "1.0", wire)]
trait Secret {
    async fn value(&self) -> Result<String>;
}
impl Secret for Impl {
    async fn value(&self) -> Result<String> {
        Ok("private".into())
    }
}
#[service(key = "app", version = "1.0")]
trait App {
    async fn go(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
}
impl App for Impl {
    async fn go(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        ctx.echo().echo("world".into()).await
    }
}
fn build() -> Result<ProductBuilder> {
    let mut b = ProductBuilder::new();
    b.kernel().register_configured::<String>(
        Manifest::new("format").provide::<EchoService>(0),
        |c, fmt| {
            if fmt == "broken" {
                return Err("simulated startup failure".into());
            }
            c.provide::<EchoService>(Impl(fmt.clone()).into())
        },
    )?;
    b.configured("format", |v| {
        v.as_str()
            .map(str::to_owned)
            .ok_or_else(|| "expected a string".into())
    })?;
    host::register(
        b.kernel(),
        Manifest::new("client")
            .inject::<EchoService>(0)
            .provide::<AppService>(0),
        |c| c.provide::<AppService>(Impl("app".into())),
    )?;
    host::register(
        b.kernel(),
        Manifest::new("private").provide::<SecretService>(0),
        |c| c.provide::<SecretService>(Impl("private".into())),
    )?;
    Ok(b)
}
async fn answer(n: &Node) -> Result<String> {
    let h = n
        .kernel()
        .service::<AppService>(n.scope())
        .ok_or("missing client")?;
    AppService::bind(&h).go().await
}
struct Temp(PathBuf);
impl Temp {
    fn new() -> Result<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "prod-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&dir)?;
        Ok(Self(dir))
    }
    fn write(&self, id: &str, peer: &str, listen: bool, extra: Vec<Value>) -> Result<NodeConfig> {
        let uid = fs::metadata(&self.0)?.uid();
        let mut rows = vec![json!({
            "name":if listen{"bridge/listen"}else{"bridge/dial"},"id":peer,
            "config":{"address":"unix:app.sock","uid":uid,"scope":peer,
            "allow":if listen{vec!["format"]}else{vec![]}}
        })];
        rows.extend(extra);
        let file = self.0.join(format!("{id}.json"));
        fs::write(
            &file,
            json!({"id":id,"rows":rows,"isolate":["secret"]}).to_string(),
        )?;
        NodeConfig::read(file)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn config_only_move_auto_discovers_and_never_exposes_isolated_or_nonwire_services()
-> Result<()> {
    let dir = Temp::new()?;
    let client = json!({"id":"app","name":"client"});
    let private = json!({"id":"hidden","name":"private"});
    let config = |provider: &str, config: Value| {
        dir.write(
            "a",
            "b",
            false,
            vec![
                client.clone(),
                json!({"id":"s","name":provider,"config":config}),
            ],
        )
    };
    let mut a = build()?.start(config("format", json!("local"))?).await?;
    assert_eq!(answer(a.node()).await?, "local:world");
    let deferred = a.apply(config("b:format", json!("first"))?).await?;
    assert_eq!(deferred.deferred, vec!["b"]);
    let b = build()?
        .start(dir.write("b", "a", true, vec![private])?)
        .await?;
    let s = timeout(Duration::from_secs(5), a.node().wait_ready("b")).await??;
    assert_eq!(
        s.services
            .iter()
            .map(|s| s.key.as_str())
            .collect::<Vec<_>>(),
        ["echo"]
    );
    assert!(a.node().kernel().service::<SecretService>("a").is_none());
    assert_eq!(answer(a.node()).await?, "first:world");
    let old = a.node().kernel().service::<AppService>("a").unwrap();
    let same = a.reload(dir.0.join("a.json")).await?;
    assert_eq!(same.ready, vec!["b"]);
    assert_eq!(AppService::bind(&old).go().await?, "first:world");
    assert!(
        a.apply(config("b:format", json!("second"))?)
            .await?
            .errors
            .is_empty()
    );
    assert_eq!(answer(a.node()).await?, "second:world");
    assert!(AppService::bind(&old).go().await.is_err());
    let mut mixed = config("b:format", json!("second"))?;
    mixed.rows.push(serde_json::from_value(
        json!({"id":"future","name":"b:unknown"}),
    )?);
    let report = a.apply(mixed).await?;
    assert!(report.errors.is_empty());
    assert_eq!(report.deferred, ["b"]);
    assert_eq!(a.node().status("b")?.unavailable, ["unknown"]);
    assert_eq!(answer(a.node()).await?, "second:world");
    assert!(a.node().deploy("b", "unknown", Value::Null).await.is_err());
    assert_eq!(
        a.apply(config("b:format", json!("second"))?).await?.ready,
        ["b"]
    );
    assert!(
        a.apply(config("b:format", json!(false))?)
            .await?
            .errors
            .contains_key("b")
    );
    assert_eq!(answer(a.node()).await?, "second:world");
    assert!(
        a.apply(config("b:format", json!("broken"))?)
            .await?
            .errors
            .contains_key("b")
    );
    assert_eq!(answer(a.node()).await?, "second:world");
    assert!(
        a.apply(config("format", json!("third"))?)
            .await?
            .errors
            .is_empty()
    );
    assert_eq!(answer(a.node()).await?, "third:world");
    // The factory was stopped on b. The same service is now visible in the
    // opposite direction via a's proxy, so an unqualified lookup still works.
    assert!(
        !b.node()
            .kernel()
            .registry("b")
            .unwrap()
            .components
            .iter()
            .any(|c| c.component == "format")
    );
    let mut state = b.node().watch("a")?;
    timeout(
        Duration::from_secs(2),
        state.wait_for(|s| s.services.iter().any(|r| r.key == "echo")),
    )
    .await??;
    let echo = b.node().kernel().service::<EchoService>("b").unwrap();
    assert_eq!(
        EchoService::bind(&echo).echo("test".into()).await?,
        "third:test"
    );
    assert!(a.apply(config("format", json!(false))?).await.is_err());
    assert_eq!(answer(a.node()).await?, "third:world");
    a.close().await?;
    b.close().await?;
    assert!(!dir.0.join("app.sock").exists());
    Ok(())
}

#[tokio::test]
async fn no_implicit_widening_of_private_or_narrow_grants() -> Result<()> {
    let mut b = NodeBuilder::new("b", "b");
    b.peer("a")
        .discover()
        .private("echo")?
        .export::<EchoService>()?;
    assert!(b.start(Target::default()).await.is_err());
    let mut b = NodeBuilder::new("b", "b");
    host::register(
        b.kernel(),
        Manifest::new("s").provide::<EchoService>(0),
        |c| c.provide::<EchoService>(Impl("b".into())),
    )?;
    b.peer("a").discover().private("echo")?;
    let mut a = NodeBuilder::new("a", "a");
    a.peer("b").discover();
    let a = a.start(Target::default()).await?;
    let b = b.start(Target::from_ids(&["s"])).await?;
    let (x, y) = tokio::io::duplex(128);
    let (left, right) = tokio::try_join!(
        a.attach_authenticated("b", x),
        b.attach_authenticated("a", y)
    )?;
    assert!(left.ready().await?.services.is_empty());
    tokio::try_join!(left.close(), right.wait())?;
    Ok(())
}
#[tokio::test]
async fn local_config_errors_are_rejected_before_dialing() -> Result<()> {
    for rows in [
        json!([{"name":"client","id":"duplicate"},{"name":"format","id":"duplicate"}]),
        json!([{"name":"client","id":"client","extra":true}]),
        json!([{"name":"bad","id":"no-factory"}]),
        json!([{"name":"absent:format","id":"unknown"}]),
        json!([{"name":"bridge/dial","id":"peer","config":{"address":"unix:app.sock"}}]),
        json!([{"name":"bridge/dial","id":"peer","config":{"address":"tls://127.0.0.1:0"}}]),
        json!([{"name":"bridge/dial","id":"peer","config":{"address":"tcp://127.0.0.1:0"}}]),
        json!([{"name":"bridge/dial","id":"peer","config":{"address":"unix:a","uid":0,"allow":["format"]}},{"id":"same","name":"format","config":"x"}]),
    ] {
        if let Ok(c) = NodeConfig::parse(&json!({"id":"a","rows":rows}).to_string()) {
            assert!(build()?.start(c).await.is_err(), "{rows}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_local_listener_can_replace_an_authenticated_peer_while_the_old_socket_is_live()
-> Result<()> {
    use tokio::net::{UnixListener, UnixStream};
    let dir = Temp::new()?;
    let uid = fs::metadata(&dir.0)?.uid();
    let path = dir.0.join("control.sock");
    let mut b = NodeBuilder::new("edge", "edge");
    b.peer("control").expect_scope("main")?.takeover();
    let node = b.start(Target::default()).await?;
    let supervisor = node.listen_local("control", UnixListener::bind(&path)?, uid)?;
    let connect = |scope: &'static str| {
        let path = path.clone();
        async move {
            let mut b = NodeBuilder::new("control", scope);
            b.peer("edge");
            let c = b.start(Target::default()).await?;
            let link = c
                .attach_local("edge", UnixStream::connect(path).await?, uid)
                .await?;
            link.ready().await?;
            Result::<_>::Ok((c, link))
        }
    };
    let (_a, first) = connect("main").await?;
    let original = node.wait_ready("control").await?.epoch;
    let invalid = timeout(Duration::from_secs(2), connect("wrong")).await?;
    assert!(invalid.is_err());
    assert_eq!(node.status("control")?.epoch, original);
    let (_b, second) = timeout(Duration::from_secs(2), connect("main")).await??;
    let _ = timeout(Duration::from_secs(2), first.wait()).await?;
    assert_ne!(node.wait_ready("control").await?.epoch, original);
    second.close().await?;
    supervisor.close().await
}

#[tokio::test]
async fn disabling_one_peer_retires_grants_and_resumes_only_the_latest_plan() -> Result<()> {
    let dir = Temp::new()?;
    let config = |disabled: bool, color: &str| {
        let mut value = dir.write(
            "a",
            "b",
            false,
            vec![
                json!({"id":"app","name":"client"}),
                json!({"id":"paint","name":"b:format","config":color}),
            ],
        )?;
        value.rows[0].disabled = disabled;
        Result::<_>::Ok(value)
    };
    let b = build()?.start(dir.write("b", "a", true, vec![])?).await?;
    let mut a = build()?.start(config(true, "first")?).await?;
    assert!(a.node().status("b")?.suspended);
    assert_eq!(b.node().status("a")?.epoch, 0);
    let r = a.apply(config(false, "second")?).await?;
    assert_eq!(r.deferred, ["b"]);
    let generation = timeout(Duration::from_secs(3), a.node().wait_ready("b"))
        .await??
        .epoch;
    assert_eq!(answer(a.node()).await?, "second:world");
    let old = a.node().kernel().service::<AppService>("a").unwrap();
    let mut invalid = config(true, "third")?;
    invalid.rows[0].config["private"] = json!(["echo"]);
    assert!(a.apply(invalid).await.is_err());
    assert_eq!(answer(a.node()).await?, "second:world");
    let r = a.apply(config(true, "third")?).await?;
    assert_eq!(r.suspended, ["b"]);
    assert!(r.deferred.is_empty() && r.ready.is_empty() && r.errors.is_empty());
    assert!(a.node().status("b")?.suspended);
    assert!(!a.node().status("b")?.connected);
    assert!(AppService::bind(&old).go().await.is_err());
    assert!(a.node().kernel().service::<EchoService>("a").is_none());
    assert!(
        a.node()
            .deploy("b", "format", json!("invalid"))
            .await
            .is_err()
    );
    a.apply(config(true, "fourth")?).await?;
    assert_eq!(a.node().status("b")?.epoch, generation);
    assert_eq!(a.node().remote_target("b")?["format"], "fourth");
    a.apply(config(false, "last")?).await?;
    let next = timeout(Duration::from_secs(3), a.node().wait_ready("b")).await??;
    assert!(!next.suspended && next.epoch > generation);
    assert_eq!(answer(a.node()).await?, "last:world");
    assert!(AppService::bind(&old).go().await.is_err());
    a.close().await?;
    b.close().await
}

#[tokio::test]
async fn product_profile_does_not_merge_preinstalled_peer_permissions() -> Result<()> {
    let config = NodeConfig::parse(
        r#"{
      "id":"local",
      "rows":[{"id":"peer","name":"fixture/peer","config":{}}]
    }"#,
    )?;
    let mut product = ProductBuilder::new();
    product.driver("fixture/peer", |_, _, _, _| {
        panic!("duplicate peer must be rejected before the driver starts")
    })?;
    let failure = product
        .start_with(config, |builder, _| {
            builder.peer("peer").discover();
            Ok(())
        })
        .await
        .err()
        .expect("duplicate peer");
    assert!(
        failure.to_string().contains("duplicate bridge peer"),
        "{failure}"
    );
    Ok(())
}

#[tokio::test]
async fn product_profile_decoder_cannot_select_another_factory() -> Result<()> {
    let config = NodeConfig::parse(
        r#"{
      "id":"local",
      "rows":[{"id":"selected","name":"client"}]
    }"#,
    )?;
    let failure = build()?
        .start_with(config, |_, selectors| {
            selectors.selection("client", |_| Ok(host::ComponentSelection::new("private")))
        })
        .await
        .err()
        .expect("wrong factory");
    assert!(
        failure.to_string().contains("selection changed"),
        "{failure}"
    );
    Ok(())
}
