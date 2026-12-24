use aios_bridge::{Connection, Node, NodeBuilder, Result};
use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use serde_json::json;
use std::time::Duration;

#[service(key = "echo", version = "1.0", wire)]
trait Echo {
    async fn echo(&self, s: String) -> Result<String>;
    async fn reset(&self) -> Result<bool>;
}
struct EchoImpl(String);
impl Echo for EchoImpl {
    async fn echo(&self, s: String) -> Result<String> {
        Ok(format!("{}:{s}", self.0))
    }
    async fn reset(&self) -> Result<bool> {
        Ok(true)
    }
}
#[service(key = "consumer", version = "1.0", wire)]
trait Consumer {
    async fn use_echo(&self, c: &Ctx<'_, Call>, s: String) -> Result<String>;
}
struct App;
impl Consumer for App {
    async fn use_echo(&self, c: &Ctx<'_, Call>, s: String) -> Result<String> {
        c.echo().echo(s).await
    }
}
fn app(name: &'static str) -> Result<NodeBuilder> {
    let mut a = NodeBuilder::new(name, "product");
    host::register(
        a.kernel(),
        Manifest::new("client")
            .inject::<EchoService>(0)
            .provide::<ConsumerService>(0),
        |c| c.provide::<ConsumerService>(App),
    )?;
    Ok(a)
}
fn provider(name: &'static str) -> Result<NodeBuilder> {
    let mut b = NodeBuilder::new(name, "product2");
    host::register(
        b.kernel(),
        Manifest::new("remote").provide::<EchoService>(0),
        |c| c.provide::<EchoService>(EchoImpl("B".into())),
    )?;
    Ok(b)
}
async fn connect(a: &Node, b: &Node) -> Result<(Connection, Connection)> {
    let (s, t) = tokio::io::duplex(127);
    let (first, second) = tokio::try_join!(
        a.attach_authenticated(b.id(), s),
        b.attach_authenticated(a.id(), t)
    )?;
    tokio::try_join!(first.ready(), second.ready())?;
    Ok((first, second))
}
async fn answer(a: &Node) -> Result<String> {
    let h = a
        .kernel()
        .service::<ConsumerService>(a.scope())
        .ok_or("missing dependent")?;
    ConsumerService::bind(&h).use_echo("one".into()).await
}

#[tokio::test]
async fn remote_mount_registers_and_withdraws_real_dependencies() -> Result<()> {
    let mut a = app("a")?;
    a.peer("b").import::<EchoService>("via.b")?;
    let mut b = provider("b")?;
    b.peer("a")
        .export::<EchoService>()?
        .allow_plugin("echo", "remote")?;
    let a = a.start(Target::from_ids(&["client"])).await?;
    let b = b.start(Target::default()).await?;
    assert!(answer(&a).await.is_err());
    let (first, second) = connect(&a, &b).await?;
    assert!(a.deploy("b", "unknown", json!(null)).await.is_err());
    let status = a.deploy("b", "echo", json!(null)).await?;
    assert!(status.waiting.is_empty());
    assert_eq!(answer(&a).await?, "B:one");
    let old = a.kernel().service::<EchoService>(a.scope()).unwrap();
    assert!(
        a.deploy("b", "echo", json!({"invalid":true}))
            .await
            .is_err()
    );
    assert!(EchoService::bind(&old).reset().await?);
    a.unmount("b", "echo").await?;
    assert!(EchoService::bind(&old).reset().await.is_err());
    assert!(answer(&a).await.is_err());
    a.deploy("b", "echo", json!(null)).await?;
    assert_eq!(answer(&a).await?, "B:one");
    first.close().await?;
    tokio::time::timeout(Duration::from_secs(2), second.wait()).await??;
    assert!(answer(&a).await.is_err());
    assert!(b.kernel().service::<EchoService>(b.scope()).is_none());
    let (_first, _second) = connect(&a, &b).await?;
    assert_eq!(answer(&a).await?, "B:one");
    assert!(EchoService::bind(&old).reset().await.is_err());
    Ok(())
}

async fn eventually(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !ready() {
            tokio::task::yield_now().await
        }
    })
    .await
    .expect("registry failed to converge");
}

#[tokio::test]
async fn isolated_services_and_unselected_factories_never_cross_a_link() -> Result<()> {
    let mut a = app("a")?;
    a.peer("b").import::<EchoService>("via.b")?;
    let mut b = provider("b")?;
    b.peer("a").export::<EchoService>()?;
    let a = a.start(Target::from_ids(&["client"])).await?;
    let b = b
        .start(Target::from_ids(&["remote"]).isolate::<EchoService>(None))
        .await?;
    let (_x, _y) = connect(&a, &b).await?;
    assert!(answer(&a).await.is_err());
    b.set_target(Target::from_ids(&["remote"])).await?;
    eventually(|| a.kernel().service::<ConsumerService>("product").is_some()).await;
    assert_eq!(answer(&a).await?, "B:one");
    a.set_target(Target::from_ids(&["client"]).isolate::<EchoService>(None))
        .await?;
    assert!(answer(&a).await.is_err());
    a.set_target(Target::from_ids(&["client"])).await?;
    assert_eq!(answer(&a).await?, "B:one");
    b.set_target(Target::default()).await?;
    eventually(|| a.kernel().service::<ConsumerService>("product").is_none()).await;
    Ok(())
}

#[tokio::test]
async fn explicit_alias_limits_methods_and_never_overrides_local_service() -> Result<()> {
    let mut a = app("a")?;
    host::register(
        a.kernel(),
        Manifest::new("local").provide::<EchoService>(0),
        |c| c.provide::<EchoService>(EchoImpl("local".into())),
    )?;
    a.peer("b")
        .import_as::<EchoService>("via.b", None, Some("other"), &["echo"])?;
    let mut b = provider("b")?;
    b.peer("a").export::<EchoService>()?;
    let a = a.start(Target::from_ids(&["client", "local"])).await?;
    let b = b.start(Target::from_ids(&["remote"])).await?;
    let (_x, _y) = connect(&a, &b).await?;
    assert_eq!(answer(&a).await?, "local:one");
    let h = a
        .kernel()
        .service_named::<EchoService>(a.scope(), "other")
        .unwrap();
    let client = EchoService::bind(&h);
    assert_eq!(client.echo("two".into()).await?, "B:two");
    assert!(client.reset().await.is_err());
    Ok(())
}

#[tokio::test]
async fn local_then_shortest_then_deterministic_peer_order_and_no_loop() -> Result<()> {
    let mut a = app("main")?;
    host::register(
        a.kernel(),
        Manifest::new("local").provide::<EchoService>(0),
        |c| c.provide::<EchoService>(EchoImpl("local".into())),
    )?;
    a.peer("relay")
        .import::<EchoService>("via.relay")?
        .relay::<EchoService>(None, &["echo", "reset"])?;
    a.peer("z").import::<EchoService>("via.z")?;
    let mut b = provider("base")?;
    b.peer("relay").export::<EchoService>()?;
    let mut relay = app("relay")?;
    relay.peer("base").import::<EchoService>("via.base")?;
    relay
        .peer("main")
        .relay::<EchoService>(None, &["echo", "reset"])?
        .import::<EchoService>("via.main")?;
    let mut z = NodeBuilder::new("z", "alt");
    host::register(
        z.kernel(),
        Manifest::new("z").provide::<EchoService>(0),
        |c| c.provide::<EchoService>(EchoImpl("direct".into())),
    )?;
    z.peer("main").export::<EchoService>()?;
    let a = a.start(Target::from_ids(&["client"])).await?;
    let b = b.start(Target::from_ids(&["remote"])).await?;
    let relay = relay.start(Target::from_ids(&["client"])).await?;
    let z = z.start(Target::from_ids(&["z"])).await?;
    let (_r, _s) = connect(&relay, &b).await?;
    let (_main, _mid) = connect(&a, &relay).await?;
    assert_eq!(answer(&a).await?, "B:one");
    let old = a.kernel().service::<EchoService>(a.scope()).unwrap();
    let (direct, reverse) = connect(&a, &z).await?;
    assert_eq!(answer(&a).await?, "direct:one");
    assert!(EchoService::bind(&old).reset().await.is_err());
    a.set_target(Target::from_ids(&["local", "client"])).await?;
    assert_eq!(answer(&a).await?, "local:one");
    a.set_target(Target::from_ids(&["client"])).await?;
    assert_eq!(answer(&a).await?, "direct:one");
    direct.close().await?;
    reverse.wait().await?;
    assert_eq!(answer(&a).await?, "B:one");
    b.set_target(Target::default()).await?;
    eventually(|| a.kernel().service::<EchoService>("product").is_none()).await;
    assert!(
        relay
            .kernel()
            .service::<EchoService>(relay.scope())
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn unavailable_alias_does_not_block_approved_rows_and_dependency_recovery_updates_status()
-> Result<()> {
    let mut a = provider("a")?;
    a.peer("b")
        .export::<EchoService>()?
        .import::<ConsumerService>("b.client")?
        .request("missing", json!(null))?
        .request("run", json!(null))?;
    let mut b = app("b")?;
    b.peer("a")
        .import::<EchoService>("a.echo")?
        .export::<ConsumerService>()?
        .allow_plugin("run", "client")?;
    let a = a.start(Target::default()).await?;
    let b = b.start(Target::default()).await?;
    let (_x, _y) = connect(&a, &b).await?;
    assert_eq!(a.status("b")?.unavailable, ["missing"]);
    assert_eq!(a.status("b")?.waiting, ["run"]);
    a.set_target(Target::from_ids(&["remote"])).await?;
    eventually(|| {
        a.status("b").unwrap().waiting.is_empty()
            && a.kernel().service::<ConsumerService>(a.scope()).is_some()
    })
    .await;
    assert_eq!(answer(&a).await?, "B:one");
    a.set_target(Target::default()).await?;
    eventually(|| a.status("b").unwrap().waiting == ["run"]).await;
    assert!(answer(&a).await.is_err());
    Ok(())
}
#[tokio::test]
async fn idempotent_config_keeps_instance_and_replacement_invalidates_only_its_handle() -> Result<()>
{
    let mut a = app("a")?;
    a.peer("b").import::<EchoService>("via.b")?;
    let mut b = provider("b")?;
    b.kernel().register_configured::<String>(
        Manifest::new("config").provide::<EchoService>(0),
        |c, value| {
            if value == "bad" {
                return Err("startup rejected".into());
            }
            c.provide::<EchoService>(EchoImpl(value.clone()).into())
        },
    )?;
    host::register(b.kernel(), Manifest::new("independent"), |_c| Ok(()))?;
    b.peer("a")
        .export::<EchoService>()?
        .allow_configured("echo", "config", |v| {
            Ok(v.as_str().ok_or("string required")?.to_string())
        })?;
    let a = a.start(Target::from_ids(&["client"])).await?;
    let b = b.start(Target::default()).await?;
    let (_x, _y) = connect(&a, &b).await?;
    a.deploy("b", "echo", json!("first")).await?;
    let old = a.kernel().service::<ConsumerService>(a.scope()).unwrap();
    let client = ConsumerService::bind(&old);
    a.deploy("b", "echo", json!("first")).await?;
    b.set_target(Target::from_ids(&["independent"])).await?;
    assert_eq!(client.use_echo("1".into()).await?, "first:1");
    assert!(a.deploy("b", "echo", json!("bad")).await.is_err());
    assert_eq!(client.use_echo("2".into()).await?, "first:2");
    a.deploy("b", "echo", json!("new")).await?;
    assert_eq!(answer(&a).await?, "new:one");
    assert!(client.use_echo("3".into()).await.is_err());
    Ok(())
}

#[tokio::test]
async fn group_update_is_atomic_and_allowed_only_for_local_catalog_entries() -> Result<()> {
    let mut a = app("a")?;
    a.peer("b")
        .expect_scope("product2")?
        .import::<EchoService>("via.b")?;
    let mut b = provider("b")?;
    b.kernel().register_configured::<String>(
        Manifest::new("provider").provide::<EchoService>(0),
        |ctx, config| ctx.provide::<EchoService>(EchoImpl(config.clone()).into()),
    )?;
    b.kernel().register_configured::<bool>(
        Manifest::new("dependent").inject::<EchoService>(0),
        |_, enabled| {
            if *enabled {
                Ok(())
            } else {
                Err("startup failure".into())
            }
        },
    )?;
    b.peer("a")
        .export::<EchoService>()?
        .allow_configured("printer", "provider", |v| {
            Ok(v.as_str().ok_or("expected format")?.to_string())
        })?
        .allow_configured("hook", "dependent", |v| {
            Ok(v.as_bool().ok_or("expected flag")?)
        })?;
    let a = a.start(Target::from_ids(&["client"])).await?;
    let b = b.start(Target::default()).await?;
    let (_x, _y) = connect(&a, &b).await?;
    let first = serde_json::from_value::<std::collections::BTreeMap<_, _>>(
        json!({"printer":"1","hook":true}),
    )?;
    let status = a.set_remote_target("b", first.clone()).await?;
    assert_eq!(status.services.len(), 1);
    assert_eq!(status.services[0].key, "echo");
    assert_eq!(status.services[0].path, ["b"]);
    let handle = a.kernel().service::<EchoService>("product").unwrap();
    let revision = b.kernel().registry(b.scope()).unwrap().revision();
    for bad in [
        json!({"printer":"2","hook":false}),
        json!({"printer":"3","hook":"invalid"}),
        json!({"remote":null}),
    ] {
        assert!(
            a.set_remote_target("b", serde_json::from_value(bad)?)
                .await
                .is_err()
        );
        assert_eq!(b.kernel().registry(b.scope()).unwrap().revision(), revision);
        assert_eq!(
            EchoService::bind(&handle).echo("valid".into()).await?,
            "1:valid"
        );
        assert_eq!(a.remote_target("b")?, first);
    }
    a.set_remote_target(
        "b",
        serde_json::from_value(json!({"printer":"2","hook":true}))?,
    )
    .await?;
    assert_eq!(answer(&a).await?, "2:one");
    assert!(EchoService::bind(&handle).reset().await.is_err());
    a.set_remote_target("b", Default::default()).await?;
    assert!(
        b.kernel()
            .registry(b.scope())
            .unwrap()
            .components
            .is_empty()
    );
    assert!(answer(&a).await.is_err());
    Ok(())
}

#[tokio::test]
async fn preexisting_call_finishes_on_old_provider_while_new_calls_see_replacement() -> Result<()> {
    use std::sync::Arc;
    use tokio::sync::Semaphore;
    struct Paused(String, Arc<Semaphore>, Arc<Semaphore>);
    impl Echo for Paused {
        async fn echo(&self, value: String) -> Result<String> {
            if self.0 == "old" {
                self.1.add_permits(1);
                self.2.acquire().await?.forget();
            }
            Ok(format!("{}:{value}", self.0))
        }
        async fn reset(&self) -> Result<bool> {
            Ok(true)
        }
    }
    let entered = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let mut a = app("a")?;
    let mut b = NodeBuilder::new("b", "device");
    let (started, wait) = (entered.clone(), release.clone());
    b.kernel().register_configured::<String>(
        Manifest::new("live").provide::<EchoService>(0),
        move |c, color| {
            c.provide::<EchoService>(Paused(color.clone(), started.clone(), wait.clone()).into())
        },
    )?;
    a.peer("b")
        .import::<EchoService>("via.b")?
        .request("text", json!("old"))?;
    b.peer("a")
        .export::<EchoService>()?
        .allow_configured("text", "live", |v| Ok(v.as_str().unwrap().to_owned()))?;
    let a = a.start(Target::from_ids(&["client"])).await?;
    let b = b.start(Target::default()).await?;
    let (_x, _y) = connect(&a, &b).await?;
    let call = a.clone();
    let work = tokio::spawn(async move { answer(&call).await });
    tokio::time::timeout(Duration::from_secs(2), entered.acquire())
        .await??
        .forget();
    tokio::time::timeout(Duration::from_secs(3), a.deploy("b", "text", json!("new"))).await??;
    assert_eq!(answer(&a).await?, "new:one");
    release.add_permits(1);
    assert_eq!(work.await??, "old:one");
    Ok(())
}
#[tokio::test]
async fn local_credential_scope_and_reserved_slots_are_checked_before_use() -> Result<()> {
    let mut a = app("a")?;
    a.peer("b")
        .expect_scope("wrong")?
        .import::<EchoService>("proxy")?;
    let mut b = provider("b")?;
    b.peer("a").allow_plugin("echo", "remote")?;
    let a = a.start(Target::default()).await?;
    let b = b.start(Target::default()).await?;
    assert!(connect(&a, &b).await.is_err());
    assert!(!a.status("b")?.connected);
    assert!(a.set_target(Target::from_ids(&["proxy"])).await.is_err());
    assert!(b.set_target(Target::from_ids(&["remote"])).await.is_err());
    #[cfg(unix)]
    {
        let (local, _) = tokio::net::UnixStream::pair()?;
        let wrong = local.peer_cred()?.uid().wrapping_add(1);
        assert!(a.attach_local("b", local, wrong).await.is_err());
    }
    Ok(())
}
#[tokio::test]
async fn a_subset_export_does_not_satisfy_a_broader_import() -> Result<()> {
    let mut a = app("a")?;
    a.peer("b").import::<EchoService>("via.b")?;
    let mut b = provider("b")?;
    b.peer("a").export_methods::<EchoService>(None, &["echo"])?;
    let a = a.start(Target::from_ids(&["client"])).await?;
    let b = b.start(Target::from_ids(&["remote"])).await?;
    let (_x, _y) = connect(&a, &b).await?;
    assert_eq!(a.status("b")?.declined, ["via.b"]);
    assert!(answer(&a).await.is_err());
    Ok(())
}

#[tokio::test]
async fn several_links_share_one_kernel_registry_wait_and_resync_after_reconnect() -> Result<()> {
    let mut server = provider("s")?;
    server
        .kernel()
        .async_event_wait_limit(std::num::NonZeroUsize::MIN);
    for name in ["a", "b", "c"] {
        server.peer(name).export::<EchoService>()?;
    }
    let s = server.start(Target::default()).await?;
    let mut clients = vec![];
    for name in ["a", "b", "c"] {
        let mut client = app(name)?;
        client.peer("s").import::<EchoService>("remote")?;
        let node = client.start(Target::from_ids(&["client"])).await?;
        let links = connect(&node, &s).await?;
        clients.push((node, links));
    }
    s.set_target(Target::from_ids(&["remote"])).await?;
    for (client, _) in &clients {
        eventually(|| {
            client
                .kernel()
                .service::<EchoService>(client.scope())
                .is_some()
        })
        .await;
        assert_eq!(answer(client).await?, "B:one");
    }
    s.set_target(Target::default()).await?;
    for (client, _) in &clients {
        eventually(|| {
            client
                .kernel()
                .service::<EchoService>(client.scope())
                .is_none()
        })
        .await;
    }
    for (_, (a, b)) in clients {
        a.close().await?;
        b.wait().await?;
    }
    let mut a = app("a")?;
    a.peer("s").import::<EchoService>("remote")?;
    let a = a.start(Target::from_ids(&["client"])).await?;
    let (_l, _r) = connect(&a, &s).await?;
    s.set_target(Target::from_ids(&["remote"])).await?;
    eventually(|| a.kernel().service::<EchoService>(a.scope()).is_some()).await;
    assert_eq!(answer(&a).await?, "B:one");
    Ok(())
}

#[service(key = "independent", version = "1.0")]
trait Independent {
    async fn check(&self, pause: bool) -> Result<usize>;
}

#[tokio::test]
async fn disconnect_with_full_retirement_budget_keeps_the_local_branch_live() -> Result<()> {
    use std::sync::Arc;
    use tokio::sync::Semaphore;
    struct Sibling(Arc<Semaphore>, Arc<Semaphore>);
    impl Independent for Sibling {
        async fn check(&self, pause: bool) -> Result<usize> {
            if pause {
                self.0.add_permits(1);
                self.1.acquire().await?.forget();
            }
            Ok(11)
        }
    }
    let mut control = app("a")?;
    let mut device = provider("b")?;
    let entered = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let (ready, gate) = (entered.clone(), release.clone());
    device
        .kernel()
        .retirement_limit(std::num::NonZeroUsize::MIN);
    host::register(
        device.kernel(),
        Manifest::new("local").provide::<IndependentService>(0),
        move |c| c.provide::<IndependentService>(Sibling(ready.clone(), gate.clone())),
    )?;
    control.peer("b").import::<EchoService>("b.echo")?;
    device
        .peer("a")
        .allow_plugin("echo", "remote")?
        .export::<EchoService>()?;
    let a = control.start(Target::from_ids(&["client"])).await?;
    let b = device.start(Target::from_ids(&["local"])).await?;
    let (x, y) = connect(&a, &b).await?;
    let local = b.kernel().service::<IndependentService>(b.scope()).unwrap();
    let other = b.clone();
    let active = tokio::spawn(async move {
        let h = other
            .kernel()
            .service::<IndependentService>(other.scope())
            .unwrap();
        IndependentService::bind(&h).check(true).await
    });
    tokio::time::timeout(Duration::from_secs(2), entered.acquire())
        .await??
        .forget();
    a.deploy("b", "echo", json!(null)).await?;
    assert_eq!(answer(&a).await?, "B:one");
    assert_eq!(b.kernel().scope_usage(b.scope()).unwrap().retirements, 1);
    let expired = b.kernel().service::<EchoService>(b.scope()).unwrap();
    // Simulate a crashed process rather than a graceful goodbye.
    drop(x);
    let result = tokio::time::timeout(Duration::from_secs(3), y.wait()).await?;
    assert!(result.is_err(), "unclean EOF");
    assert!(!b.status("a")?.connected);
    assert_eq!(b.kernel().status(b.scope()).components, ["local"]);
    assert!(EchoService::bind(&expired).reset().await.is_err());
    release.add_permits(1);
    assert_eq!(active.await??, 11);
    eventually(|| {
        b.kernel()
            .registry(b.scope())
            .is_some_and(|r| r.components.len() == 1)
    })
    .await;
    assert_eq!(IndependentService::bind(&local).check(false).await?, 11);
    eventually(|| !a.status("b").unwrap().connected).await;
    let (_x, _y) = connect(&a, &b).await?;
    assert_eq!(answer(&a).await?, "B:one");
    assert!(EchoService::bind(&expired).reset().await.is_err());
    Ok(())
}
