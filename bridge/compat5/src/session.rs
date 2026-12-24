//! A single owner for the two sequence spaces. Never block this loop on
//! the answer to an application call: it may need a nested call in reverse.
use super::*;
use bridge::sdk::envelope::{Body, Envelope, Failure, Outcome, PROTOCOL_VERSION, Stage};
use futures_util::{SinkExt, StreamExt};
use tokio::{
    io::{AsyncRead, AsyncWrite, DuplexStream},
    time::{Instant, timeout},
};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
use values::*;
mod rows;
mod services;
type Rows = BTreeMap<String, Value>;
type Methods = BTreeMap<String, String>;

fn strings(v: &Value) -> Result<BTreeSet<String>> {
    if v.is_null() {
        return Ok(Default::default());
    }
    Ok(serde_json::from_value(v.clone())?)
}
fn args(v: &Value) -> Result<Vec<Value>> {
    match decode(v)? {
        Value::Array(a) => Ok(a),
        _ => Err("expected arguments".into()),
    }
}
#[derive(Clone)]
struct Ticket {
    id: String,
    number: u64,
    lease: u64,
    version: String,
}
enum Command {
    Offers,
    Mount,
    Publish(String, Offer),
    Withdraw(String, u64),
    Schema(String),
    Activate(String, Value, String),
    Change(String, Value),
    Remove(String),
    Call(Ticket),
    Release,
}
struct Pending {
    task: Command,
    root: String,
    deadline: Instant,
    awaiting: Option<u64>,
}
#[derive(Clone)]
enum Binding {
    Target(String),
    Functions(BTreeMap<String, u64>),
    Object(u64),
}
struct Imported {
    offer: Offer,
    binding: Binding,
}
struct Invocation {
    ticket: Ticket,
    path: Vec<String>,
    cancelled: bool,
}
struct Loading {
    serial: u64,
    rows: Rows,
    reverting: bool,
}
struct LocalEdit {
    id: String,
    rows: BTreeMap<String, (String, Value)>,
}
#[derive(Default)]
struct State {
    id: String,
    peer: String,
    scope: String,
    as_node: bool,
    settled: bool,
    host: Option<Hello>,
    aliases: BTreeMap<String, String>,
    contracts: BTreeMap<String, Offer>,
    ws: VecDeque<Value>,
    native: VecDeque<Frame>,
    timeout: Duration,
    max: usize,
    limit: usize,
    issued: u64,
    received: u64,
    serial: u64,
    sequence: u64,
    refs: u64,
    req: u64,
    pending: BTreeMap<String, Pending>,
    awaited: BTreeMap<String, String>,
    callbacks: BTreeMap<String, Invocation>,
    remote: BTreeMap<String, Imported>,
    versions: BTreeMap<String, u64>,
    catalog: Catalog,
    revision: u64,
    published: BTreeMap<String, Offer>,
    exported: BTreeMap<u64, (String, String, u64)>,
    enabled: BTreeSet<String>,
    link_epoch: u64,
    mounting: bool,
    busy: bool,
    requested: Rows,
    schemas: BTreeMap<String, Value>,
    rows: BTreeMap<String, (String, Value)>,
    next_row: u64,
    failures: BTreeMap<String, u8>,
    draft: Option<Loading>,
    confirmed: u64,
    waiting: Vec<String>,
    local: BTreeMap<String, (String, Value)>,
    edit: Option<LocalEdit>,
    local_serial: u64,
    discarded: BTreeSet<String>,
}
impl State {
    fn initialize(
        node: &Node,
        peer: &str,
        scope: &str,
        aliases: &BTreeMap<String, String>,
        hello: &Value,
    ) -> Result<Self> {
        if hello["op"] != "hello" || hello["endpoint"] != peer || hello["version"] != 5 {
            return Err("unexpected protocol-5 endpoint".into());
        }
        let capabilities = strings(&hello["capabilities"])?;
        let mut contracts = BTreeMap::new();
        for o in node.import_shapes(peer)? {
            if o.key.name.is_none() && contracts.insert(o.key.service.clone(), o).is_some() {
                return Err("protocol 5 needs a single unambiguous major version per name".into());
            }
        }
        let as_node = capabilities.contains("node");
        let mut state = Self {
            id: node.id().to_string(),
            peer: peer.into(),
            scope: scope.into(),
            aliases: aliases.clone(),
            as_node,
            settled: capabilities.contains("settled-invoke"),
            contracts,
            max: node.limits().max_frame,
            limit: node.limits().pending,
            timeout: node.limits().timeout,
            ..Default::default()
        };
        if as_node {
            let families = ["services", "mount", "rows", "row", "hosts", "release"];
            let since: BTreeMap<_, _> = families.iter().map(|v| (*v, 1)).collect();
            state.control(
                "link.offers",
                json!([{"families":families,"version":1,"since":since}]),
                Command::Offers,
            )?;
        } else {
            state.control(
                "mount",
                json!({"runtime":peer,"plugins":[]}),
                Command::Mount,
            )?;
        }
        Ok(state)
    }
    fn output(&mut self, frame: Value) {
        self.ws.push_back(frame);
    }
    fn success(&mut self, id: &str, value: Value) {
        self.output(json!({"op":"return","id":id,"value":value}));
    }
    fn refuse(&mut self, id: &str, message: &str) {
        self.output(
            json!({"op":"throw","id":id,"error":{"name":"BindingError","message":message}}),
        );
    }
    fn request(
        &mut self,
        mut item: Value,
        task: Command,
        original: Option<(String, u64)>,
    ) -> Result<()> {
        if self.pending.len() >= self.limit + 16 || self.issued >= MAX_REVISION {
            return Err("external session is full".into());
        }
        self.issued += 1;
        let id = format!("{}:{}", self.id, self.issued);
        item["id"] = json!(id);
        if self.settled && item["op"] != "await" && item["sync"] != true {
            item["settled"] = json!(true);
        }
        let (root, awaiting) = match original {
            Some((r, n)) => (r, Some(n)),
            None => (id.clone(), None),
        };
        if let Command::Call(t) = &task {
            self.awaited.insert(t.id.clone(), id.clone());
        } else if !matches!(task, Command::Release) {
            self.busy = true;
        }
        self.output(item);
        self.pending.insert(
            id,
            Pending {
                task,
                root,
                deadline: Instant::now() + self.timeout,
                awaiting,
            },
        );
        Ok(())
    }
    fn control(&mut self, method: &str, args: Value, task: Command) -> Result<()> {
        self.request(
            json!({"op":"invoke","target":"","method":method,"path":[],"args":data(args)}),
            task,
            None,
        )
    }
    fn finish(&mut self, f: &Value) -> Result<()> {
        let id = text(&f["id"])?;
        if self.discarded.remove(id) {
            return Ok(());
        }
        let Some(p) = self.pending.remove(id) else {
            return Err("unknown external reply".into());
        };
        if let Some(n) = p.awaiting {
            self.release(n);
        }
        if f["op"] == "return"
            && f["value"]["type"] == "reference"
            && f["value"]["value"]["kind"] == "future"
        {
            if p.awaiting.is_some() {
                return Err("nested future is unsupported".into());
            }
            let n = reference(&f["value"], "future")?;
            return self.request(
                json!({"op":"await","reference":n,"path":[]}),
                p.task,
                Some((p.root, n)),
            );
        }
        let value = if f["op"] == "return" {
            decode(&f["value"])
        } else {
            Err("peer rejected the operation".into())
        };
        match p.task {
            Command::Call(t) => {
                self.awaited.remove(&t.id);
                self.answer(&t, value, true)
            }
            Command::Release => Ok(()),
            task => {
                self.busy = false;
                self.complete(task, value)
            }
        }
    }
    fn local_frame(&mut self, f: Frame) -> Result<bool> {
        match f.tag {
            Tag::Hello => {
                if self.host.is_some() || f.serial != 0 {
                    return Err("duplicate greeting".into());
                }
                let host: Hello = f.parse()?;
                if host.protocol != VERSION || host.sender != self.id || host.recipient != self.peer
                {
                    return Err("invalid local hello".into());
                }
                self.host = Some(host);
                self.native.push_back(Frame::control(
                    Tag::Hello,
                    0,
                    &Hello {
                        protocol: VERSION.into(),
                        sender: self.peer.clone(),
                        recipient: self.id.clone(),
                        scope: self.scope.clone(),
                        epoch: 1,
                        max_frame: self.max as u32,
                    },
                )?);
                self.publish()?;
            }
            Tag::Catalog => {
                if f.serial <= self.revision {
                    return Ok(false);
                }
                if self.revision == 0 {
                    self.local_serial = 1;
                    self.native
                        .push_back(Frame::control(Tag::Desired, 1, &Rows::new())?);
                }
                self.revision = f.serial;
                self.catalog = f.parse()?;
            }
            Tag::Desired => {
                if self.draft.is_some() || f.serial <= self.confirmed {
                    return Err("interleaved deployment".into());
                }
                let rows: Rows = f.parse()?;
                self.failures.clear();
                self.draft = Some(Loading {
                    serial: f.serial,
                    rows,
                    reverting: false,
                });
            }
            Tag::Ack => self.receipt(f.serial, f.parse()?)?,
            Tag::Request => self.invoke(f)?,
            Tag::Response => self.result(f)?,
            Tag::Cancel => self.cancel(f)?,
            Tag::Ping => self
                .native
                .push_back(Frame::new(Tag::Pong, f.serial, 0, vec![])),
            Tag::Finish => {
                self.native.push_back(Frame::new(Tag::Finish, 1, 0, vec![]));
                return Ok(true);
            }
            _ => return Err("unsupported local frame".into()),
        }
        self.reconcile()?;
        Ok(false)
    }
    fn incoming(&mut self, item: Value) -> Result<()> {
        match item["op"].as_str() {
            Some("return" | "throw" | "ack") => self.finish(&item)?,
            Some("release") => {
                let n = item["reference"].as_u64().ok_or("invalid release")?;
                if item["count"] != 1 || self.exported.remove(&n).is_none() {
                    return Err("unknown grant".into());
                }
            }
            Some("cancel") => self.stop(text(&item["id"])?)?,
            Some("call" | "invoke") => {
                let id = text(&item["id"])?;
                let (peer, s) = id.split_once(':').ok_or("invalid peer request id")?;
                let n = s.parse::<u64>()?;
                if peer != self.peer || n <= self.received || n > MAX_REVISION || n.to_string() != s
                {
                    return Err("replayed external request".into());
                }
                self.received = n;
                if item["op"] == "invoke" && item["target"] == "" {
                    match self.operation(id, text(&item["method"])?, &item["args"]) {
                        Ok(Some(value)) => self.success(id, value),
                        Ok(None) => {}
                        Err(_) => self.refuse(id, "unsupported or invalid operation"),
                    }
                } else if self.callback(id, &item).is_err() {
                    self.refuse(id, "service or method not granted");
                }
            }
            _ => return Err("unsupported external frame".into()),
        }
        self.reconcile()
    }

    fn operation(&mut self, id: &str, method: &str, input: &Value) -> Result<Option<Value>> {
        match method {
            "service" | "services.announce" | "services.withdraw" => {
                self.advertisement(method, input)?
            }
            "link.offers" if self.as_node => {
                let params = args(input)?;
                let next = params.first().ok_or("empty offers")?;
                let version = next["version"].as_u64().ok_or("invalid offer generation")?;
                if version > self.link_epoch {
                    let enabled = strings(&next["families"])?;
                    if !enabled.contains("services") {
                        self.published.clear();
                    }
                    self.enabled = enabled;
                    self.link_epoch = version;
                }
            }
            "mount" => {
                return Ok(Some(data(
                    json!({"services":{},"features":["rows.v2","hosts","leaf","scopes","rows.announce"],"plugins":null}),
                )));
            }
            "hosts.provide" | "hosts.withdraw" | "release" if self.as_node => {}
            "rows.schema" | "rows.load" | "rows.update" | "rows.unload" if self.as_node => {
                return self.local_change(id, method, args(input)?);
            }
            "rows.failed" | "rows.ended" => {
                let a = args(input)?;
                let row = text(a.first().ok_or("missing row")?)?;
                // A late notification for an old incarnation is harmless.
                if let Some(alias) = self
                    .rows
                    .iter()
                    .find(|(_, (r, _))| r == row)
                    .map(|(a, _)| a.clone())
                {
                    self.rows.remove(&alias);
                    let count = self.failures.entry(alias).or_default();
                    *count = count.saturating_add(1);
                }
            }
            _ => return Err("unsupported operation".into()),
        }
        Ok(Some(undefined()))
    }
}

mod pump;
pub(super) async fn serve<S: AsyncRead + AsyncWrite + Unpin + Send>(
    node: &Node,
    peer: &str,
    scope: &str,
    aliases: &BTreeMap<String, String>,
    mut socket: WebSocketStream<S>,
    stop: CancellationToken,
) -> Result<()> {
    let limits = node.limits();
    let open = async {
        let greeting = json!({
            "op":"hello","version":5,"endpoint":node.id(),
            "implementation":{"name":"aios","version":env!("CARGO_PKG_VERSION")},
            "capabilities":["node","reentrant-sync","sync-stack","settled-invoke"]
        });
        socket
            .send(Message::Text(greeting.to_string().into()))
            .await?;
        let Some(Ok(Message::Text(frame))) = socket.next().await else {
            return Err("missing peer hello".into());
        };
        let mut state =
            State::initialize(node, peer, scope, aliases, &serde_json::from_str(&frame)?)?;
        let (host, mut channel) = tokio::io::duplex(limits.max_frame.min(64 << 10));
        let greet = async {
            let hello = Frame::read(&mut channel, 4096).await?;
            if hello.tag != Tag::Hello {
                return Err("missing local hello".into());
            }
            state.local_frame(hello)?;
            state
                .native
                .pop_front()
                .ok_or("missing handshake response")?
                .write(&mut channel, limits.max_frame)
                .await
        };
        let (link, ()) = tokio::try_join!(node.attach_authenticated(peer, host), greet)?;
        Result::Ok((state, link, channel))
    };
    let (state, link, channel) = tokio::select! {
        _=stop.cancelled()=>return Ok(()),
        result=timeout(limits.handshake,open)=>result??,
    };
    let work = pump::relay(state, socket, channel, limits);
    tokio::pin!(work);
    tokio::select! {
        result=&mut work=>{let done=link.wait().await; result.and(done)},
        _=stop.cancelled()=>{
            timeout(limits.handshake,async{tokio::try_join!(link.close(),&mut work)}).await??;
            Ok(())
        }
    }
}
