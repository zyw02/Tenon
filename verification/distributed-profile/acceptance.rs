use bridge::{
    Limits, NodeBuilder, Tls,
    routing::{Member, Network, Pool, SourceState},
};
use plugin_host::{Contracts, PluginSource, ProfileAssembly};
use plugin_sdk::{
    affinity::{Binding, BindingStoreService, Principal},
    host::{self, Target},
    prelude::*,
    routing::{NodeRecord, NodeSnapshot, NodeSource, NodeSourceService, Snapshot},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::{
        TcpListener,
        unix::pipe::{Receiver, Sender},
    },
    time::{sleep, timeout},
};

#[path = "fixtures/api.rs"]
mod api;
use api::*;

const POOL: &str = "agents";
const TENANT: &str = "tenant";
const OTHER_POOL: &str = "other-agents";
const OTHER_TENANT: &str = "tenant-b";
const SCOPE: &str = "lab";
const SOURCE: &str = "inventory";
const DIRECTORY: &str = "directory";
const ISSUER: &str = "fixture";
const CONTROLLERS: &[&str] = &["c1", "c2"];

// The large process test has its own certificate set. Keep the five-node
// experiment's trust list small, even when both tests use the same executable.
fn workers() -> Vec<String> {
    if std::env::var("PROFILE_FANOUT").as_deref() == Ok("65") {
        (1..=65).map(|i| format!("w{i:02}")).collect()
    } else {
        vec!["w1".into(), "w2".into()]
    }
}

mod directory;

// Accelerated test-only deadlines for detecting silent links. Leave the
// regular Profile test on the default product settings.
fn config(id: &str) -> Result<NodeBuilder> {
    let mut builder = NodeBuilder::new(id, SCOPE);
    if let Ok(ms) = std::env::var("PROFILE_TIMEOUT_MS") {
        let budget = Duration::from_millis(ms.parse()?);
        builder.limits(Limits {
            timeout: budget,
            heartbeat: budget / 4,
            idle: budget * 3,
            handshake: budget,
            ..Limits::default()
        });
    }
    Ok(builder)
}

#[event(topic = "fixture.inventory.changed", version = "1.0", dispatch = "emit", payload = u64)]
struct InventoryChanged;

#[service(
    key = "fixture.inventory.input",
    accessor = "inventory_input",
    version = "1.0"
)]
trait InventoryInput {
    fn publish_view(&self, ctx: &Ctx<'_, Call>, snapshot: Option<NodeSnapshot>) -> Result<()>;
}

#[derive(Clone)]
struct Inventory(Arc<Mutex<Option<NodeSnapshot>>>);

impl InventoryInput for Inventory {
    fn publish_view(&self, ctx: &Ctx<'_, Call>, snapshot: Option<NodeSnapshot>) -> Result<()> {
        let revision = snapshot.as_ref().map_or(0, |s| s.revision);
        *self.0.lock().unwrap() = snapshot;
        ctx.publish::<InventoryChanged>(revision)?;
        Ok(())
    }
}

impl NodeSource for Inventory {
    async fn next(&self, ctx: &Ctx<'_, Call>, after: u64) -> Result<Option<NodeSnapshot>> {
        let mut events = ctx.subscribe::<InventoryChanged>()?;
        let update = async {
            loop {
                match self.0.lock().unwrap().as_ref() {
                    Some(view) if view.revision > after => return Ok(Some(view.clone())),
                    None if after > 0 => return Err("inventory offline".into()),
                    _ => {}
                }
                events.wait_async().await?;
            }
        };
        match timeout(Duration::from_millis(400), update).await {
            Ok(view) => view,
            Err(_) if after > 0 => Ok(None),
            Err(_) => Err("no initial inventory".into()),
        }
    }
}

#[service(key = "fixture.ingress", accessor = "ingress", version = "1.0")]
trait Ingress {
    async fn run(
        &self,
        ctx: &Ctx<'_, Call>,
        subject: Option<String>,
        key: String,
        op: Op,
    ) -> Result<Reply>;
}

type Authority = Arc<OnceLock<host::InvocationGrant<Principal>>>;

struct IngressPlugin(Authority);
impl Ingress for IngressPlugin {
    async fn run(
        &self,
        ctx: &Ctx<'_, Call>,
        subject: Option<String>,
        key: String,
        op: Op,
    ) -> Result<Reply> {
        let signed = match subject {
            Some(subject) => Some(
                ctx.with_principal(
                    self.0.get().ok_or("missing ingress grant")?,
                    Principal {
                        issuer: ISSUER.into(),
                        // The fixture supervisor supplies the authenticated user.
                        // The product maps that user to a tenant, never a field
                        // from the document key or a presented binding.
                        isolation: match subject.as_str() {
                            "other-editor" => OTHER_TENANT,
                            "author" | "reviewer" => TENANT,
                            _ => return Err("unrecognized fixture principal".into()),
                        }
                        .into(),
                        subject,
                        expires_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 60,
                    },
                )?,
            ),
            None => None,
        };
        let ctx = signed.as_ref().unwrap_or(ctx);
        ctx.get(ControllerService)?
            .ok_or("controller unavailable")?
            .dispatch(key, op)
            .await
    }
}

#[derive(Serialize, Deserialize)]
enum Frame {
    Inventory(NodeSnapshot),
    LoseSource,
    PauseCommit(directory::Cutpoint),
    Request(Option<String>, String, Op),
    Overlap(String, String),
    Drain,
    LocalBypass,
    Link(String),
    End,
}

fn cert(path: &Path, node: &str) -> Result<Vec<u8>> {
    Ok(fs::read(path.join(node).join(format!("{node}.der")))?)
}

fn identity(path: &Path, node: &str) -> Result<Tls> {
    Tls::new(
        fs::read(path.join(node).join("ca.der"))?,
        vec![cert(path, node)?],
        fs::read(path.join(node).join(format!("{node}.key.der")))?,
    )
}

async fn directory(endpoint: TcpListener, path: &Path) -> Result<()> {
    let mut builder = config("p1")?;
    let directory = directory::Directory::open(Path::new(&std::env::var("PROFILE_STORE")?))?;
    let control = directory.clone();
    host::register(
        builder.kernel(),
        Manifest::new(DIRECTORY).provide_named::<BindingStoreService>(DIRECTORY, 0),
        move |ctx| ctx.provide_named::<BindingStoreService>(DIRECTORY, directory.clone()),
    )?;
    let mut tls = identity(path, "p1")?;
    let workers = workers();
    for peer in CONTROLLERS
        .iter()
        .copied()
        .chain(workers.iter().map(String::as_str))
    {
        tls = tls.trust(peer, cert(path, peer)?)?;
        // This test supervisor stops the old holder of the pinned credential
        // before starting its replacement. A power cut sends no TCP FIN.
        builder
            .peer(peer)
            .takeover()
            .export_methods::<BindingStoreService>(Some(DIRECTORY), BindingStoreService::METHODS)?;
    }
    let node = builder.start(Target::from_ids(&[DIRECTORY])).await?;
    let address = endpoint.local_addr()?;
    let server = node.listen_tls(endpoint, tls)?;
    say(json!(address));
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = input.next_line().await? {
        match serde_json::from_str(&line)? {
            Frame::End => break,
            Frame::Link(peer) => {
                let link = node.status(&peer)?;
                say(json!({"ok": {"ready": link.connected && link.ready, "epoch": link.epoch}}));
            }
            Frame::PauseCommit(at) => {
                control.pause_once(at)?;
                say(json!({"ok": true}));
            }
            _ => return Err("unknown directory command".into()),
        }
    }
    server.close().await?;
    node.set_target(Target::default()).await?;
    Ok(())
}

fn say(value: Value) {
    println!("\n@{value}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "launched by the distributed Profile acceptance test"]
async fn replica() -> Result<()> {
    let id = std::env::var("PROFILE_NODE")?;
    let path = PathBuf::from(std::env::var("PROFILE_CERTS")?);
    let bind = std::env::var("PROFILE_LISTEN").unwrap_or_else(|_| "127.0.0.1:0".into());
    let endpoint = TcpListener::bind(bind).await?;
    if id == "p1" {
        return directory(endpoint, &path).await;
    }
    let front = CONTROLLERS.contains(&id.as_str());
    let address = endpoint.local_addr()?;
    let mut builder = config(&id)?;
    let workers = workers();
    builder.routing_capacity(if front {
        workers.len()
    } else {
        CONTROLLERS.len()
    })?;
    builder.peer("p1").import_methods::<BindingStoreService>(
        "directory.proxy",
        Some(DIRECTORY),
        BindingStoreService::METHODS,
    )?;
    let initial: Option<NodeSnapshot> = serde_json::from_str(&std::env::var("PROFILE_INVENTORY")?)?;
    let inventory = Inventory(Arc::new(Mutex::new(initial)));
    // One outstanding NodeSource::next and one publisher share this
    // component. A one-vCPU guest otherwise defaults to just one slot.
    builder.kernel().service_channel(
        SOURCE,
        host::ChannelLimits::new(2.try_into()?, host::QueueLimits::NONE),
    );
    host::register(
        builder.kernel(),
        Manifest::new(SOURCE)
            .provide_named::<NodeSourceService>(SOURCE, 0)
            .provide::<InventoryInputService>(0)
            .emits::<InventoryChanged>()
            .observes::<InventoryChanged>(),
        move |ctx| {
            ctx.provide::<InventoryInputService>(inventory.clone())?;
            ctx.provide_named::<NodeSourceService>(SOURCE, inventory.clone())
        },
    )?;
    let pool = Pool::<DocumentService>::new(POOL, TENANT, DocumentService::METHODS)?.affinity(
        "documents",
        DIRECTORY,
        ISSUER,
    )?;
    let other = Pool::<DocumentService>::new(OTHER_POOL, OTHER_TENANT, DocumentService::METHODS)?
        .affinity("documents", DIRECTORY, ISSUER)?;
    let authority = Authority::default();
    let mut contracts = Contracts::new();
    contracts
        .add::<DocumentService>()?
        .add::<ControllerService>()?;
    let (base, drain) = if front {
        if workers.len() == 65 {
            // The overlap test exercises two calls through the same plugin
            // even when the entire deployment is pinned to a single CPU.
            for name in ["ingress", "controller"] {
                builder.kernel().service_channel(
                    name,
                    host::ChannelLimits::new(2.try_into()?, host::QueueLimits::NONE),
                );
            }
        }
        contracts
            .add_routed::<DocumentService>(POOL)?
            .add_routed::<DocumentService>(OTHER_POOL)?;
        pool.consume(&mut builder, "router", &["controller"], &[])?;
        other.consume(&mut builder, "other-router", &["controller"], &[])?;
        let grant = authority.clone();
        host::register(
            builder.kernel(),
            Manifest::new("ingress")
                .inject::<ControllerService>(0)
                .provide::<IngressService>(0),
            move |ctx| ctx.provide::<IngressService>(IngressPlugin(grant.clone())),
        )?;
        (
            Target::from_ids(&[SOURCE, "router", "other-router", "ingress"]),
            None,
        )
    } else {
        let drains = [
            pool.provide(&mut builder, "router", &[])?,
            other.provide(&mut builder, "other-router", &[])?,
        ];
        let base = Target::from_ids(&[SOURCE]).with_components(&[
            pool.provider_selection("router"),
            other.provider_selection("other-router"),
        ]);
        (base, Some(drains))
    };
    // The harness only uses its freshly built fixtures and private workspace.
    let role = if front { "controller" } else { "agent" };
    let source = unsafe { PluginSource::trusted(std::env::var("PROFILE_IMAGES")?, role)? };
    let profile = ProfileAssembly::prepare(source, SCOPE, builder.kernel(), contracts)?;
    let node = builder.start(profile.target(base)?).await?;
    if front {
        let service = node
            .kernel()
            .service::<IngressService>(SCOPE)
            .ok_or("missing ingress")?;
        assert!(authority.set(service.grant_invocation()?).is_ok());
    }

    let tls = identity(&path, &id)?.trust("p1", cert(&path, "p1")?)?;
    let connection = node.dial_tls("p1", std::env::var("PROFILE_DIRECTORY")?, "p1.test", tls)?;
    node.wait_ready("p1").await.map_err(|error| {
        format!(
            "directory did not become ready: {error}, link={:?}",
            node.status("p1")
        )
    })?;
    let tls = identity(&path, &id)?;
    let discovery =
        Network::new(&node, tls, Some(endpoint))?.follow(SOURCE, &[SOURCE], move |row| {
            let peer = row.id.as_str();
            if !(if front {
                workers.iter().any(|id| id == peer)
            } else {
                CONTROLLERS.contains(&peer)
            }) {
                return Err("unexpected member".into());
            }
            let pin = cert(&path, peer)?;
            let member = Member::new(peer, SCOPE, &row.incarnation);
            Ok(Some(if front {
                member
                    .dial_tls(
                        row.address.as_deref().ok_or("missing address")?,
                        &format!("{peer}.test"),
                        pin,
                    )
                    .import(POOL)
                    .import(OTHER_POOL)
            } else {
                member.accept_tls(pin).export(POOL).export(OTHER_POOL)
            }))
        })?;
    say(json!(address));
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = input.next_line().await? {
        let result = match serde_json::from_str(&line)? {
            Frame::End => break,
            Frame::Link(peer) => {
                let link = node.status(&peer)?;
                let stats = node.routing_stats();
                json!({"ok": {"ready": link.connected && link.ready, "epoch": link.epoch,
                        "directory_visible": node.kernel().service_named::<BindingStoreService>(SCOPE, DIRECTORY).is_some(),
                        "probes": stats.probes, "hits": stats.locator_hits, "misses": stats.locator_misses,
                        "deferred": stats.deferred_probes, "failed": stats.failed_probes}})
            }
            Frame::PauseCommit(_) => return Err("not a directory".into()),
            frame @ (Frame::Inventory(_) | Frame::LoseSource) => {
                let next = match frame {
                    Frame::Inventory(view) => Some(view),
                    _ => None,
                };
                let revision = next.as_ref().map(|v| v.revision);
                let service = node
                    .kernel()
                    .service::<InventoryInputService>(SCOPE)
                    .ok_or("no inventory input")?;
                InventoryInputService::bind(&service).publish_view(next)?;
                timeout(
                    Duration::from_secs(8),
                    discovery.watch().wait_for(|s| match (revision, *s) {
                        (Some(expected), SourceState::Applied { revision, .. }) => {
                            expected == revision
                        }
                        (None, SourceState::Rejected) => true,
                        _ => false,
                    }),
                )
                .await??;
                json!({"ok": true})
            }
            Frame::Overlap(first, second) => {
                let service = node
                    .kernel()
                    .service::<IngressService>(SCOPE)
                    .ok_or("no ingress")?;
                let api = IngressService::bind(&service);
                let before = node.routing_stats().probes;
                let clock = std::time::Instant::now();
                let edit = |key| {
                    let api = &api;
                    let clock = &clock;
                    async move {
                        let started = clock.elapsed().as_micros();
                        let response =
                            match api.run(Some("author".into()), key, Op::Edit(false)).await {
                                Ok(result) => json!({"ok": result}),
                                Err(error) => json!({"error": error.to_string()}),
                            };
                        json!({"started_us": started, "finished_us": clock.elapsed().as_micros(),
                               "response": response})
                    }
                };
                // Establish actual overlap without guessing how long
                // startup, admission or an authority read will take.
                let (a, b) = tokio::join!(edit(first), async {
                    timeout(Duration::from_secs(4), async {
                        while node.routing_stats().probes == before {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await?;
                    Result::Ok(edit(second).await)
                });
                json!({"ok": [a, b?]})
            }
            Frame::Request(subject, key, op) => {
                let service = node
                    .kernel()
                    .service::<IngressService>(SCOPE)
                    .ok_or("no ingress")?;
                match IngressService::bind(&service).run(subject, key, op).await {
                    Ok(result) => json!({"ok": result}),
                    Err(error) => json!({"error": error.to_string()}),
                }
            }
            Frame::LocalBypass => {
                let service = node
                    .kernel()
                    .service::<DocumentService>(SCOPE)
                    .ok_or("no local document service")?;
                match DocumentService::bind(&service).edit(true).await {
                    Ok(result) => json!({"ok": result}),
                    Err(error) => json!({"error": error.to_string()}),
                }
            }
            Frame::Drain => {
                for gate in drain.as_ref().ok_or("no agent gate")? {
                    gate.stop_new_bindings();
                }
                json!({"ok": true})
            }
        };
        say(result);
    }
    discovery
        .close()
        .await
        .map_err(|error| format!("closing discovery: {error}"))?;
    connection.close().await?;
    node.set_target(Target::default()).await?;
    Ok(())
}

struct Process {
    child: Child,
    input: Sender,
    output: Lines<BufReader<Receiver>>,
    address: String,
}

// Keep the same Tokio feature set as the CLI kit. Enabling an extra
// Cargo feature for child management would produce another plugin ABI.
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Process {
    fn kill(&mut self) -> Result<()> {
        self.child.kill()?;
        self.child.wait()?;
        Ok(())
    }

    async fn start(id: &str, directory: &str, inventory: Option<NodeSnapshot>) -> Result<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .args(["--ignored", "--exact", "replica", "--nocapture"])
            .env("PROFILE_NODE", id)
            .env("PROFILE_DIRECTORY", directory)
            .env("PROFILE_INVENTORY", serde_json::to_string(&inventory)?)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = Sender::from_owned_fd(child.stdin.take().unwrap().into())?;
        let output = BufReader::new(Receiver::from_owned_fd(
            child.stdout.take().unwrap().into(),
        )?)
        .lines();
        let mut process = Self {
            child,
            input,
            output,
            address: String::new(),
        };
        process.address = serde_json::from_value(process.receive().await?)?;
        Ok(process)
    }

    async fn receive(&mut self) -> Result<Value> {
        timeout(Duration::from_secs(15), async {
            while let Some(line) = self.output.next_line().await? {
                if let Some(value) = line.strip_prefix('@') {
                    return Ok(serde_json::from_str(value)?);
                }
                if !line.is_empty() {
                    eprintln!("{line}");
                }
            }
            Err("host process exited before responding".into())
        })
        .await?
    }

    async fn command(&mut self, frame: Frame) -> Result<Value> {
        let mut data = serde_json::to_vec(&frame)?;
        data.push(b'\n');
        self.input.write_all(&data).await?;
        let response = self.receive().await?;
        response
            .get("ok")
            .cloned()
            .ok_or_else(|| response["error"].to_string().into())
    }

    async fn request(&mut self, key: &str, op: Op) -> Result<Reply> {
        self.as_user(Some("author".into()), key, op).await
    }

    async fn wait_directory_withdrawn(&mut self) -> Result<()> {
        timeout(Duration::from_secs(12), async {
            loop {
                let state = self.command(Frame::Link("p1".into())).await?;
                if state["ready"] == false && state["directory_visible"] == false {
                    return Result::Ok(());
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await?
    }

    async fn as_user(&mut self, user: Option<String>, key: &str, op: Op) -> Result<Reply> {
        Ok(serde_json::from_value(
            self.command(Frame::Request(user, key.into(), op)).await?,
        )?)
    }

    async fn view(&mut self, count: usize, accepting: usize) -> Result<Snapshot> {
        timeout(Duration::from_secs(12), async {
            loop {
                let Reply::View(view) = self.as_user(None, "", Op::View).await? else {
                    unreachable!()
                };
                if view.candidates.len() == count
                    && view.accepting().count() == accepting
                    && view.unconfirmed == 0
                {
                    return Ok(view);
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await?
    }

    fn record(&self, name: &str, incarnation: &str) -> NodeRecord {
        let mut record = NodeRecord::new(name, incarnation);
        record.address = Some(self.address.clone());
        record
    }

    async fn stop(mut self) -> Result<()> {
        let mut frame = serde_json::to_vec(&Frame::End)?;
        frame.push(b'\n');
        self.input.write_all(&frame).await?;
        assert!(
            timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(status) = self.child.try_wait()? {
                        return Ok::<_, std::io::Error>(status);
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await??
            .success()
        );
        Ok(())
    }
}

fn view(revision: u64, nodes: &[NodeRecord]) -> NodeSnapshot {
    NodeSnapshot {
        revision,
        nodes: nodes.to_vec(),
    }
}

fn assert_edit(reply: Reply, node: &str, expected: &Binding, subject: &str) {
    let Reply::Edit(actual_node, binding, actual_subject) = reply else {
        panic!("expected edit, got {reply:?}")
    };
    assert_eq!(
        (actual_node.as_str(), &binding, actual_subject.as_str()),
        (node, expected, subject)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the rebuilt image SDK and test certificates; use verification/distributed-profile.py"]
async fn profile_scale_and_affinity() -> Result<()> {
    let broken = unsafe { PluginSource::trusted(std::env::var("PROFILE_IMAGES")?, "broken")? };
    let mut builder = host::builder();
    let mut contracts = Contracts::new();
    contracts.add::<DocumentService>()?;
    assert!(ProfileAssembly::prepare(broken, SCOPE, &mut builder, contracts).is_err());
    assert_eq!(builder.manifests().count(), 0);

    let mut directory = Process::start("p1", "", None).await?;
    let mut w1 = Process::start("w1", &directory.address, None).await?;
    let first = w1.record("w1", "w1-1");
    let mut c1 = Process::start(
        "c1",
        &directory.address,
        Some(view(1, std::slice::from_ref(&first))),
    )
    .await?;
    let front = c1.record("c1", "c1-1");
    w1.command(Frame::Inventory(view(1, std::slice::from_ref(&front))))
        .await?;
    let baseline = c1.view(1, 1).await?;
    let error = w1.command(Frame::LocalBypass).await.unwrap_err();
    assert!(error.to_string().contains("Denied"), "{error}");
    assert!(c1.request("", Op::UndeclaredPool).await.is_err());
    let id1 = baseline.candidates[0].instance.clone();
    let Reply::Binding(binding) = c1.request("existing", Op::Claim(id1.clone())).await? else {
        unreachable!()
    };
    assert_edit(
        c1.request("existing", Op::Edit(true)).await?,
        "w1",
        &binding,
        "author",
    );

    let (mut c2, mut w2) = tokio::try_join!(
        Process::start(
            "c2",
            &directory.address,
            Some(view(1, std::slice::from_ref(&first)))
        ),
        Process::start("w2", &directory.address, None),
    )?;
    let other_front = c2.record("c2", "c2-1");
    let controllers = [front, other_front.clone()];
    let second = w2.record("w2", "w2-1");
    let workers = [first, second.clone()];
    let updated_fronts = view(2, &controllers);
    w1.command(Frame::Inventory(updated_fronts.clone())).await?;
    let cold = c2.view(1, 1).await?;
    assert_eq!(cold.candidates[0].instance, id1);
    assert_edit(
        c2.as_user(Some("reviewer".into()), "existing", Op::Edit(false))
            .await?,
        "w1",
        &binding,
        "reviewer",
    );

    tokio::try_join!(
        c1.command(Frame::Inventory(view(2, &workers))),
        c2.command(Frame::Inventory(view(2, &workers))),
    )?;
    let waiting = c2.view(1, 1).await?;
    let prior_revision = waiting.revision;
    let (observed, _, continuing) = tokio::try_join!(
        c2.request("", Op::Watch(waiting)),
        async {
            sleep(Duration::from_millis(80)).await;
            w2.command(Frame::Inventory(updated_fronts)).await
        },
        c1.as_user(Some("reviewer".into()), "existing", Op::Edit(false)),
    )?;
    let Reply::View(changed) = observed else {
        unreachable!()
    };
    assert!(changed.revision > prior_revision);
    assert_edit(continuing, "w1", &binding, "reviewer");
    let expanded = c2.view(2, 2).await?;
    let id2 = expanded
        .candidates
        .iter()
        .find(|c| c.instance != id1)
        .unwrap()
        .instance
        .clone();
    assert!(
        matches!(c2.request("", Op::Location(id2.clone())).await?, Reply::Location(node) if node == "w2")
    );
    let (left, right) = tokio::try_join!(
        c1.request("race", Op::Claim(id1.clone())),
        c2.request("race", Op::Claim(id2.clone())),
    )?;
    let (Reply::Binding(left), Reply::Binding(right)) = (left, right) else {
        unreachable!()
    };
    assert_eq!(left, right);
    let Reply::Binding(fresh) = c2.request("fresh", Op::Claim(id2.clone())).await? else {
        unreachable!()
    };
    assert_edit(
        c2.request("fresh", Op::Edit(true)).await?,
        "w2",
        &fresh,
        "author",
    );
    assert!(
        c2.as_user(None, "existing", Op::Claim(id1.clone()))
            .await
            .is_err()
    );
    assert!(
        c2.request("existing", Op::Direct(id1.clone()))
            .await
            .is_err()
    );
    let mut forged = binding.clone();
    forged.instance = id2.clone();
    assert!(c2.request("existing", Op::Replay(forged)).await.is_err());

    c1.kill()?;
    w1.command(Frame::Inventory(view(
        3,
        std::slice::from_ref(&other_front),
    )))
    .await?;
    w2.command(Frame::Inventory(view(
        3,
        std::slice::from_ref(&other_front),
    )))
    .await?;
    w1.command(Frame::Drain).await?;
    c2.view(2, 1).await?;
    assert!(
        c2.request("new-on-drained", Op::Claim(id1.clone()))
            .await
            .is_err()
    );
    assert_edit(
        c2.request("existing", Op::Edit(false)).await?,
        "w1",
        &binding,
        "author",
    );
    w1.kill()?;
    c2.command(Frame::Inventory(view(3, std::slice::from_ref(&second))))
        .await?;
    c2.view(1, 1).await?;
    assert!(c2.request("existing", Op::Edit(false)).await.is_err());

    let replacement =
        Process::start("w1", &directory.address, Some(view(1, &[other_front]))).await?;
    let reincarnated = replacement.record("w1", "w1-2");
    c2.command(Frame::Inventory(view(4, &[reincarnated, second])))
        .await?;
    let restarted = c2.view(2, 2).await?;
    assert!(!restarted.candidates.iter().any(|c| c.instance == id1));
    assert!(c2.request("existing", Op::Edit(false)).await.is_err());
    assert!(matches!(
        c2.request("existing", Op::Release(binding)).await?,
        Reply::Released(true)
    ));
    assert!(
        c2.request("existing", Op::Claim(id2.clone()))
            .await
            .is_err()
    );

    // Distinguish a request racing loss of the directory from a new call
    // submitted after both ends have observed withdrawal. Neither can edit.
    let Reply::Binding(cutover) = c2.request("cutover", Op::Claim(id2.clone())).await? else {
        unreachable!()
    };
    assert_edit(
        c2.request("cutover", Op::Edit(true)).await?,
        "w2",
        &cutover,
        "author",
    );
    let Reply::Count(before) = c2.request("", Op::Edits(id2.clone())).await? else {
        unreachable!()
    };
    directory.kill()?;
    let transition = c2
        .request("cutover", Op::Replay(cutover))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        transition.contains("Unavailable") || transition.contains("outcome unknown"),
        "{transition}"
    );
    eprintln!("immediate-dir-loss {transition}");
    tokio::try_join!(c2.wait_directory_withdrawn(), w2.wait_directory_withdrawn())?;
    let unavailable = c2.request("fresh", Op::Replay(fresh)).await.unwrap_err();
    assert!(
        unavailable.to_string().contains("Unavailable"),
        "{unavailable}"
    );
    assert!(matches!(
        c2.request("", Op::Edits(id2.clone())).await?,
        Reply::Count(after) if after == before
    ));
    assert!(
        matches!(c2.request("", Op::Location(id2)).await?, Reply::Location(node) if node == "w2")
    );
    c2.stop().await?;
    w2.stop().await?;
    replacement.stop().await?;
    eprintln!(
        "Profile scale 1→2→1: cold discovery, concurrent claims, drain, reincarnation and directory outage passed"
    );
    Ok(())
}
