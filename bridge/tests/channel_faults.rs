//! Acceptance for authenticated channel failures and owned process reclamation.

#![recursion_limit = "256"]

#[cfg(all(unix, feature = "frame-codec"))]
mod channel {
    use bridge::{
        Connection, Limits, Node, NodeBuilder, OutcomeUnknown, Result,
        protocol::{Frame, Tag},
    };
    use plugin_sdk::{
        channel::RemoteError,
        host::{self, CallOptions, ServiceHandle, Target},
        prelude::*,
    };
    use serde_json::Value;
    #[cfg(feature = "references")]
    use serde_json::json;
    use std::{
        io,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering::SeqCst},
        },
        time::{Duration, Instant},
    };
    use tokio::{
        net::UnixStream,
        sync::{mpsc, watch},
        task::JoinHandle,
        time::timeout,
    };

    const LIMITS: Limits = Limits {
        max_frame: 64 << 10,
        buffered_bytes: 1 << 20,
        pending: 64,
        heartbeat: Duration::from_millis(50),
        idle: Duration::from_millis(700),
        timeout: Duration::from_millis(1100),
        handshake: Duration::from_secs(3),
    };

    #[service(key = "fault.write", version = "1.0", wire)]
    trait Writer {
        async fn record(&self, label: String) -> Result<(usize, String)>;
        fn record_sync(&self, label: String) -> Result<(usize, String)>;
    }

    #[derive(Default)]
    struct Effects {
        calls: Mutex<Vec<String>>,
        starts: AtomicUsize,
        stops: AtomicUsize,
        #[cfg(feature = "references")]
        publisher: Mutex<Option<bridge::references::Publisher>>,
    }

    impl Writer for Arc<Effects> {
        async fn record(&self, label: String) -> Result<(usize, String)> {
            self.record_sync(label)
        }

        fn record_sync(&self, label: String) -> Result<(usize, String)> {
            let mut calls = self.calls.lock().unwrap();
            calls.push(label.clone());
            Ok((calls.len(), label))
        }
    }

    #[service(key = "fault.healthy", version = "1.0", wire)]
    trait Healthy {
        async fn ping(&self) -> Result<bool>;
    }

    struct Witness;
    impl Healthy for Witness {
        async fn ping(&self) -> Result<bool> {
            Ok(true)
        }
    }

    async fn controller() -> Result<Node> {
        let mut b = NodeBuilder::new("controller", "controller");
        b.limits(LIMITS);
        let edge = b.peer("edge").import::<WriterService>("edge-writes")?;
        #[cfg(feature = "references")]
        edge.import::<bridge::references::ReferencesService>("edge-references")?;
        edge.request("write", Value::Null)?;
        b.peer("witness").import::<HealthyService>("peer-health")?;
        b.start(Target::default()).await
    }

    async fn edge(effects: Arc<Effects>) -> Result<Node> {
        let mut b = NodeBuilder::new("edge", "edge");
        b.limits(LIMITS)
            .deadline_clock_skew(Duration::from_millis(250));
        let peer = b
            .peer("controller")
            .allow_plugin("write", "effect")?
            .export::<WriterService>()?;
        #[cfg(feature = "references")]
        let refs = peer.share_references(None, 4)?;
        #[cfg(not(feature = "references"))]
        let _ = peer;
        let manifest = Manifest::new("effect").provide::<WriterService>(0);
        #[cfg(feature = "references")]
        let manifest = manifest.provide::<bridge::references::ReferencesService>(0);
        host::register(b.kernel(), manifest, move |ctx| {
            let cleanup = effects.clone();
            ctx.defer(move |_| {
                cleanup.stops.fetch_add(1, SeqCst);
                Ok(())
            });
            #[cfg(feature = "references")]
            {
                *effects.publisher.lock().unwrap() = Some(refs.provide(ctx)?);
            }
            effects.starts.fetch_add(1, SeqCst);
            ctx.provide::<WriterService>(effects.clone())
        })?;
        b.start(Target::default()).await
    }

    async fn witness() -> Result<Node> {
        let mut b = NodeBuilder::new("witness", "witness");
        b.limits(LIMITS);
        b.peer("controller").export::<HealthyService>()?;
        host::register(
            b.kernel(),
            Manifest::new("witness").provide::<HealthyService>(0),
            |ctx| ctx.provide::<HealthyService>(Witness),
        )?;
        b.start(Target::from_ids(&["witness"])).await
    }

    async fn direct(a: &Node, b: &Node) -> Result<(Connection, Connection)> {
        // Both socket ends are chosen and held by the fixture, as with an
        // inherited authenticated channel. The peers still exchange Bridge hello.
        let (left, right) = UnixStream::pair()?;
        let (a, b) = tokio::try_join!(
            a.attach_authenticated(b.id(), left),
            b.attach_authenticated(a.id(), right)
        )?;
        tokio::try_join!(a.ready(), b.ready())?;
        Ok((a, b))
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Fault {
        Pass,
        ReversePair,
        DropReply,
        HalfOpen,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Observed {
        Held(u64),
        Reordered { first: u64, second: u64 },
        Dropped(u64),
        SilentReply(u64),
    }

    struct Relay {
        fault: watch::Sender<Fault>,
        received: mpsc::UnboundedReceiver<Observed>,
        task: JoinHandle<Result<()>>,
    }

    impl Relay {
        async fn observe(&mut self) -> Result<Observed> {
            timeout(Duration::from_secs(2), self.received.recv())
                .await?
                .ok_or("fault relay unexpectedly ended".into())
        }
    }

    impl Drop for Relay {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn through_faults(a: &Node, b: &Node) -> Result<(Connection, Connection, Relay)> {
        let (left, incoming) = UnixStream::pair()?;
        let (outgoing, right) = UnixStream::pair()?;
        let (fault, mode) = watch::channel(Fault::Pass);
        let (sent, received) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let (mut a_rx, mut a_tx) = incoming.into_split();
            let (mut b_rx, mut b_tx) = outgoing.into_split();
            let down = async {
                let mut held: Option<Frame> = None;
                let mut dropped = false;
                loop {
                    let frame = match Frame::read(&mut b_rx, LIMITS.max_frame).await {
                        Ok(frame) => frame,
                        Err(error)
                            if error
                                .downcast_ref::<io::Error>()
                                .is_some_and(|e| e.kind() == io::ErrorKind::UnexpectedEof) =>
                        {
                            return Ok(());
                        }
                        Err(error) => return Err(error),
                    };
                    let fault = *mode.borrow();
                    if fault == Fault::HalfOpen {
                        // Keep the sockets alive and keep forwarding A → B.
                        // No application frame or heartbeat reaches A from B.
                        if frame.tag == Tag::Response {
                            sent.send(Observed::SilentReply(frame.serial))?;
                        }
                        continue;
                    }
                    if frame.tag != Tag::Response {
                        frame.write(&mut a_tx, LIMITS.max_frame).await?;
                        continue;
                    }
                    match fault {
                        Fault::ReversePair if held.is_none() => {
                            sent.send(Observed::Held(frame.serial))?;
                            held = Some(frame);
                        }
                        Fault::ReversePair => {
                            let earlier = held.take().unwrap();
                            frame.write(&mut a_tx, LIMITS.max_frame).await?;
                            earlier.write(&mut a_tx, LIMITS.max_frame).await?;
                            sent.send(Observed::Reordered {
                                first: frame.serial,
                                second: earlier.serial,
                            })?;
                        }
                        Fault::DropReply if !dropped => {
                            sent.send(Observed::Dropped(frame.serial))?;
                            dropped = true;
                        }
                        _ => frame.write(&mut a_tx, LIMITS.max_frame).await?,
                    }
                }
            };
            tokio::select! {
                result = down => result,
                result = tokio::io::copy(&mut a_rx, &mut b_tx) => { result?; Ok(()) },
            }
        });
        let relay = Relay {
            fault,
            received,
            task,
        };
        let (a, b) = tokio::try_join!(
            a.attach_authenticated(b.id(), left),
            b.attach_authenticated(a.id(), right)
        )?;
        tokio::try_join!(a.ready(), b.ready())?;
        Ok((a, b, relay))
    }

    fn writer(node: &Node) -> Result<ServiceHandle<WriterService>> {
        node.kernel()
            .service::<WriterService>(node.scope())
            .ok_or("writer is not installed".into())
    }

    fn record(node: &Node, value: &'static str) -> JoinHandle<Result<(usize, String)>> {
        let caller = node.clone();
        tokio::spawn(async move {
            WriterService::bind(&writer(&caller)?)
                .record(value.into())
                .await
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reordered_lost_and_half_open_replies_preserve_application_outcomes() -> Result<()> {
        timeout(Duration::from_secs(15), exercise()).await?
    }

    async fn exercise() -> Result<()> {
        let effects = Arc::new(Effects::default());
        let a = controller().await?;
        let b = edge(effects.clone()).await?;
        let healthy = witness().await?;
        let (aw, wa) = direct(&a, &healthy).await?;
        let witness_epoch = aw.epoch();
        let health = a.kernel().service::<HealthyService>(a.scope()).unwrap();
        let health = HealthyService::bind(&health);
        let (ab, ba, mut proxy) = through_faults(&a, &b).await?;
        let epoch = ab.epoch();
        let old = writer(&a)?;
        let old = WriterService::bind(&old);
        assert_eq!(effects.starts.load(SeqCst), 1);
        assert!(health.ping().await?);

        #[cfg(feature = "references")]
        let saved = {
            use bridge::references::{Operation, ReferencesService};
            let saved = effects
                .publisher
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .function(|_, args| Box::pin(async move { Ok(args) }))?;
            let service = a.kernel().service::<ReferencesService>(a.scope()).unwrap();
            assert_eq!(
                ReferencesService::bind(&service)
                    .invoke(saved.clone(), Operation::Call(json!("before")))
                    .await?,
                json!("before")
            );
            saved
        };

        proxy.fault.send(Fault::ReversePair)?;
        let first = record(&a, "first");
        let Observed::Held(held) = proxy.observe().await? else {
            return Err("first response was not held".into());
        };
        assert!(!first.is_finished());
        let second = record(&a, "second");
        let Observed::Reordered {
            first: written,
            second: delayed,
        } = proxy.observe().await?
        else {
            return Err("responses were not reordered".into());
        };
        assert_eq!(delayed, held);
        assert_ne!(written, delayed);
        assert_eq!(first.await??, (1, "first".into()));
        assert_eq!(second.await??, (2, "second".into()));

        proxy.fault.send(Fault::DropReply)?;
        let lost = record(&a, "drop-reply");
        assert!(matches!(proxy.observe().await?, Observed::Dropped(_)));
        let error = lost
            .await?
            .expect_err("the reply was discarded without closing the channel");
        assert!(error.is::<OutcomeUnknown>(), "{error:?}");
        #[cfg(feature = "routing")]
        {
            use plugin_sdk::routing::{Classify, ExecutionCertainty, FailureKind};
            let failure = async { Result::<()>::Err(error) }
                .classified()
                .await
                .unwrap_err();
            // The portable SDK receives an owned failure instead of the
            // producer's local type or poll marker.
            assert_eq!(failure.kind, FailureKind::OutcomeUnknown);
            assert_eq!(failure.execution(), ExecutionCertainty::Unknown);
        }
        assert_eq!(a.status("edge")?.epoch, epoch);
        assert!(a.status("edge")?.ready);
        assert_eq!(
            old.record("after-drop".into()).await?,
            (4, "after-drop".into())
        );

        proxy.fault.send(Fault::HalfOpen)?;
        let stalled = record(&a, "half-open");
        assert!(matches!(proxy.observe().await?, Observed::SilentReply(_)));
        assert!(!proxy.task.is_finished());
        assert!(health.ping().await?);
        let error = stalled
            .await?
            .expect_err("one direction stopped delivering messages");
        assert!(error.is::<OutcomeUnknown>(), "{error:?}");
        let (local, remote, relay) = tokio::join!(ab.wait(), ba.wait(), &mut proxy.task);
        // Idle expiry on A and an EOF on B are expected. In either case the
        // owned connection tasks have completed before we reconnect.
        let idle = local.expect_err("half-open channel ended without an idle timeout");
        assert!(idle.is::<tokio::time::error::Elapsed>(), "{idle:?}");
        if let Err(error) = remote {
            assert!(
                error.downcast_ref::<io::Error>().is_some_and(|e| matches!(
                    e.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionReset
                )),
                "{error:?}"
            );
        }
        relay??;
        assert!(a.link_load("edge")?.is_none() && b.link_load("controller")?.is_none());
        assert!(!a.status("edge")?.connected && a.status("edge")?.services.is_empty());
        assert!(writer(&a).is_err());
        assert!(b.kernel().service::<WriterService>(b.scope()).is_none());
        assert_eq!(effects.stops.load(SeqCst), 1);

        let (ab, ba, mut proxy) = through_faults(&a, &b).await?;
        assert_ne!(ab.epoch(), epoch);
        assert!(old.record("stale-service".into()).await.is_err());
        #[cfg(feature = "references")]
        {
            use bridge::references::{Operation, ReferencesService};
            let fresh_refs = a.kernel().service::<ReferencesService>(a.scope()).unwrap();
            assert!(
                ReferencesService::bind(&fresh_refs)
                    .invoke(saved, Operation::Call(Value::Null))
                    .await
                    .is_err()
            );
        }
        assert_eq!(effects.starts.load(SeqCst), 2);
        let current = writer(&a)?;
        let sent = a.link_load("edge")?.unwrap().sent;
        let early = WriterService::bind_with(
            &current,
            CallOptions::default().with_deadline(Instant::now()),
        );
        let error = early
            .record("expired-before-send".into())
            .await
            .unwrap_err();
        assert!(error.is::<CallError>(), "{error:?}");
        assert_eq!(a.link_load("edge")?.unwrap().sent, sent);
        let denied = WriterService::bind_with(
            &current,
            CallOptions::default().with_deadline(Instant::now() + Duration::from_millis(170)),
        );
        let error = denied.record("rejected-on-wire".into()).await.unwrap_err();
        assert!(
            error
                .downcast_ref::<RemoteError>()
                .is_some_and(RemoteError::confirmed_not_started),
            "{error:?}"
        );
        assert_eq!(a.link_load("edge")?.unwrap().sent, sent + 1);
        assert_eq!(
            WriterService::bind(&current)
                .record("after-reconnect".into())
                .await?,
            (6, "after-reconnect".into())
        );
        let caller = a.clone();
        let denied_sync = tokio::task::spawn_blocking(move || {
            WriterService::bind_with(
                &writer(&caller)?,
                CallOptions::default().with_deadline(Instant::now() + Duration::from_millis(170)),
            )
            .record_sync("sync-rejected-on-wire".into())
        })
        .await?
        .unwrap_err();
        assert!(
            denied_sync
                .downcast_ref::<RemoteError>()
                .is_some_and(RemoteError::confirmed_not_started),
            "{denied_sync:?}"
        );
        proxy.fault.send(Fault::DropReply)?;
        let caller = a.clone();
        let lost_sync = tokio::task::spawn_blocking(move || {
            WriterService::bind(&writer(&caller)?).record_sync("sync-drop-reply".into())
        });
        assert!(matches!(proxy.observe().await?, Observed::Dropped(_)));
        let error = lost_sync
            .await?
            .expect_err("synchronous call did not receive its reply");
        assert!(error.is::<OutcomeUnknown>(), "{error:?}");
        assert_eq!(
            effects.calls.lock().unwrap().as_slice(),
            [
                "first",
                "second",
                "drop-reply",
                "after-drop",
                "half-open",
                "after-reconnect",
                "sync-drop-reply",
            ]
        );
        assert_eq!(a.status("witness")?.epoch, witness_epoch);
        assert!(health.ping().await?);
        proxy.fault.send(Fault::Pass)?;
        tokio::try_join!(ab.close(), ba.wait(), aw.close(), wa.wait())?;
        (&mut proxy.task).await??;
        assert_eq!(effects.stops.load(SeqCst), 2);
        println!(
            "reordered replies; async and synchronous response loss were OutcomeUnknown; no replays; exactly seven writes and two retirements"
        );
        Ok(())
    }

    #[cfg(feature = "routing")]
    #[tokio::test]
    async fn authoritative_member_removal_reaps_its_channel_and_remote_activation() -> Result<()> {
        use bridge::routing::Member;
        let mut a = NodeBuilder::new("controller", "controller");
        a.routing_capacity(1)?
            .request_member_plugin("member", "active")?;
        let a = a.start(Target::default()).await?;
        let mut b = NodeBuilder::new("member", "member");
        let active = Arc::new(AtomicUsize::new(0));
        let count = active.clone();
        host::register(b.kernel(), Manifest::new("active"), move |ctx| {
            count.fetch_add(1, SeqCst);
            let count = count.clone();
            ctx.defer(move |_| {
                count.fetch_sub(1, SeqCst);
                Ok(())
            });
            Ok(())
        })?;
        b.peer("controller").allow_plugin("active", "active")?;
        let b = b.start(Target::default()).await?;
        let mut previous = 0;
        for round in 0..8 {
            a.set_routing_members(
                round * 2 + 1,
                vec![Member::new("member", "member", &format!("pod-{round}"))],
            )
            .await?;
            let (ab, ba) = direct(&a, &b).await?;
            assert_ne!(ab.epoch(), previous);
            previous = ab.epoch();
            assert_eq!(active.load(SeqCst), 1);
            assert_eq!(a.routing_links().1.len(), 1);
            a.set_routing_members(round * 2 + 2, vec![]).await?;
            let _ = timeout(Duration::from_secs(2), async {
                tokio::join!(ab.wait(), ba.wait())
            })
            .await?;
            assert!(a.routing_links().1.is_empty());
            assert!(a.routing_members().1.is_empty());
            assert!(a.status("member").is_err());
            assert_eq!(active.load(SeqCst), 0);
        }
        println!(
            "eight authenticated member replacements; every withdrawn channel and activation was reaped"
        );
        Ok(())
    }
}

#[cfg(all(target_os = "linux", feature = "process"))]
mod reclamation {
    use bridge::{Limits, NodeConfig, ProductBuilder, Result};
    use plugin_sdk::{host, prelude::*};
    use serde_json::json;
    use std::{
        collections::BTreeSet,
        fs, io,
        path::Path,
        time::{Duration, Instant},
    };
    use tokio::time::{sleep, timeout};

    #[service(key = "lookup", version = "1.0", wire)]
    trait Lookup {
        async fn label(&self, id: u64) -> Result<String>;
    }

    #[service(key = "render", version = "1.0", wire)]
    trait Render {
        async fn format(&self, id: u64) -> Result<String>;
        async fn pid(&self) -> Result<u32>;
    }

    struct Store;
    impl Lookup for Store {
        async fn label(&self, id: u64) -> Result<String> {
            Ok(format!("item-{id}"))
        }
    }

    #[derive(Debug)]
    struct ProcessCounters {
        descriptors: usize,
        threads: usize,
        children: BTreeSet<u32>,
    }

    fn counters() -> Result<ProcessCounters> {
        // Process PPid covers children started by any executor thread and
        // includes zombies until wait has actually reaped them.
        let own = std::process::id();
        let mut children = BTreeSet::new();
        for process in fs::read_dir("/proc")? {
            let process = process?;
            let Ok(pid) = process.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let path = process.path().join("stat");
            let raw = match fs::read(path) {
                Ok(raw) => raw,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let parent = raw
                .iter()
                .rposition(|byte| *byte == b')')
                .and_then(|end| std::str::from_utf8(&raw[end + 1..]).ok())
                .and_then(|fields| fields.split_ascii_whitespace().nth(1));
            if parent.and_then(|parent| parent.parse().ok()) == Some(own) {
                children.insert(pid);
            }
        }
        Ok(ProcessCounters {
            descriptors: fs::read_dir("/proc/self/fd")?.count(),
            threads: fs::read_dir("/proc/self/task")?.count(),
            children,
        })
    }

    async fn cycle(silent: bool) -> Result<ProcessCounters> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let worker = root.join("examples/lang/worker.py");
        let mut args = vec!["-ISB".to_owned()];
        let handshake = if silent {
            // Exercise the real connector timeout/kill/reap path with a
            // locally owned child that keeps stdio open but never greets.
            args.extend(["-c".to_owned(), "import time; time.sleep(120)".to_owned()]);
            Duration::from_millis(300)
        } else {
            args.push(
                worker
                    .to_str()
                    .ok_or("non-UTF-8 test workspace")?
                    .to_owned(),
            );
            Duration::from_secs(3)
        };
        let profile = NodeConfig::parse(
            &json!({"id":"main","rows":[
                {"id":"edge","name":"bridge/spawn","config":{"driver":{
                    "program":"/usr/bin/python3","cwd":root,"args":args,"restart":false
                }}},
                {"id":"lookup","name":"lookup"},
                {"id":"paint","name":"edge:format","config":"blue"}
            ]})
            .to_string(),
        )?;
        let mut builder = ProductBuilder::new();
        builder.limits(Limits {
            handshake,
            ..Limits::default()
        });
        host::register(
            builder.kernel(),
            Manifest::new("lookup").provide::<LookupService>(0),
            |ctx| ctx.provide::<LookupService>(Store),
        )?;
        host::register(
            builder.kernel(),
            Manifest::new("consumer").inject::<RenderService>(0),
            |_| Ok(()),
        )?;
        let product = builder.start(profile).await?;
        let present = timeout(Duration::from_secs(2), async {
            loop {
                let sample = counters()?;
                if !sample.children.is_empty() {
                    return Result::<_>::Ok(sample);
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await??;
        assert_eq!(
            present.children.len(),
            1,
            "expected exactly the owned worker: {present:?}"
        );
        if silent {
            let mut state = product.node().watch("edge")?;
            timeout(
                Duration::from_secs(4),
                state.wait_for(|s| s.error.is_some()),
            )
            .await??;
            assert!(!state.borrow().connected);
            let error = product
                .close()
                .await
                .expect_err("silent child should fail its handshake");
            assert!(error.is::<tokio::time::error::Elapsed>(), "{error:?}");
        } else {
            product.node().wait_ready("edge").await?;
            let handle = product
                .node()
                .kernel()
                .service::<RenderService>("main")
                .unwrap();
            let render = RenderService::bind(&handle);
            assert!(present.children.contains(&render.pid().await?));
            assert_eq!(render.format(41).await?, "blue/item-41");
            product.close().await?;
        }
        Ok(present)
    }

    async fn settled(baseline: &ProcessCounters) -> Result<ProcessCounters> {
        timeout(Duration::from_secs(2), async {
            loop {
                let sample = counters()?;
                if sample.children.is_empty()
                    && sample.descriptors <= baseline.descriptors + 2
                    && sample.threads <= baseline.threads + 1
                {
                    return Result::<_>::Ok(sample);
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|error| format!("{error}; counters did not settle: {:?}", counters()))?
    }

    #[tokio::test]
    #[ignore = "run alone as a 60-second Linux child/FD/thread reclamation acceptance"]
    async fn reaps_normal_and_unresponsive_children_over_one_minute() -> Result<()> {
        let initial = counters()?;
        assert!(initial.children.is_empty());
        cycle(false).await?;
        cycle(true).await?;
        let baseline = settled(&initial).await?;
        let start = Instant::now();
        let mut paired = 0;
        let mut max_live = (baseline.descriptors, baseline.threads);
        let mut max_settled = max_live;
        while start.elapsed() < Duration::from_secs(60) {
            for silent in [false, true] {
                let live = cycle(silent).await?;
                max_live.0 = max_live.0.max(live.descriptors);
                max_live.1 = max_live.1.max(live.threads);
                let retired = settled(&baseline).await?;
                max_settled.0 = max_settled.0.max(retired.descriptors);
                max_settled.1 = max_settled.1.max(retired.threads);
            }
            paired += 1;
        }
        assert!(
            paired >= 10,
            "only {paired} complete pairs in the soak window"
        );
        let end = counters()?;
        assert!(end.children.is_empty());
        println!(
            "{paired} normal and {paired} timed-out children in {:?}; baseline {baseline:?}; max live FD/thread {max_live:?}; max settled FD/thread {max_settled:?}; final {end:?}",
            start.elapsed()
        );
        Ok(())
    }
}
