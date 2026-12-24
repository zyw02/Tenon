//! Relay native gateway requests to the selected Agent entry.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use aios_kernel::{Kernel, KernelBuilder, Manifest};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::gateway_lifecycle::{GatewayLease, GatewayLifecycle, GatewayLifecycleSlot};
use crate::{Entry, Result, SteeringReceipt, SteeringStatus, StopSource, Ticket, TurnStatus};

const CLOSED_RUN_LIMIT: usize = 256;
const CLOSED_RUN_LIFETIME: Duration = Duration::from_secs(30);

slot!(Gateway, "gateway.ingress", Ingress);

pub struct Ingress {
    pub path: PathBuf,
}

pub struct OpenClawGateway {
    /// The transport scope may outlive replacements in this Agent scope.
    pub host: Weak<Kernel>,
    pub agent_scope: String,
    pub path: PathBuf,
    pub node: PathBuf,
    pub cli: PathBuf,
    pub directory: PathBuf,
    pub env: Vec<(String, String)>,
}

struct SocketPath(PathBuf);
impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct RunningGateway(Child);
impl Drop for RunningGateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn register_openclaw(builder: &mut KernelBuilder) -> Result<()> {
    builder.register_configured(
        Manifest::new("openclaw-gateway").provides::<Gateway>(0),
        |ctx, config: &OpenClawGateway| {
            let host = config.host.clone();
            let target = config.agent_scope.clone();
            let kernel = host.upgrade().ok_or("Agent kernel is unavailable")?;
            if kernel.service::<Entry>(&target).is_none() {
                return Err("no eligible Agent entry at the Gateway target".into());
            }
            let lifecycle = kernel
                .service::<GatewayLifecycleSlot>(&target)
                .map(|service| service.call(|source, _| source.clone()))
                .transpose()?;
            let listener = UnixListener::bind(&config.path)?;
            let path = SocketPath(config.path.clone());
            fs::set_permissions(&path.0, fs::Permissions::from_mode(0o600))?;
            listener.set_nonblocking(true)?;
            let mut command = Command::new(&config.node);
            command
                .arg(&config.cli)
                .arg("gateway")
                .current_dir(&config.directory)
                .env_clear()
                .env("PATH", "/usr/local/bin:/usr/bin:/bin")
                .envs(config.env.iter().map(|(key, value)| (key, value)))
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
            command.env(
                "AIOS_GATEWAY_RELAY_LIFECYCLE",
                if lifecycle.is_some() { "1" } else { "0" },
            );
            ctx.spawn_critical_on_activation("OpenClaw Gateway", move |task| {
                let _path = path;
                let mut gateway = RunningGateway(command.spawn()?);
                let mut relay = GatewayRelay {
                    lifecycle,
                    lease: None,
                    draining: false,
                    closed_runs: VecDeque::new(),
                };
                let mut pending = Vec::new();
                while !task.is_cancelled() {
                    if let Some(exit) = gateway.0.try_wait()? {
                        return Err(format!("OpenClaw Gateway exited: {exit}").into());
                    }
                    match listener.accept() {
                        Ok((socket, _)) => {
                            serve_request(&host, &target, &mut relay, socket, &mut pending)
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            task.wait(Duration::from_millis(20));
                        }
                        Err(error) => return Err(error.into()),
                    }
                    relay.poll(&host, &target, &mut pending);
                }
                relay.drain();
                pending.retain_mut(|turn| turn.poll(&host, &target, true));
                // Keep accepting lifecycle events while the native server closes.
                if gateway.0.try_wait()?.is_none() {
                    let _ = Command::new("/bin/kill")
                        .arg("-TERM")
                        .arg(gateway.0.id().to_string())
                        .status();
                    let deadline = Instant::now() + Duration::from_secs(4);
                    while Instant::now() < deadline && gateway.0.try_wait()?.is_none() {
                        match listener.accept() {
                            Ok((socket, _)) => {
                                serve_request(&host, &target, &mut relay, socket, &mut pending)
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(20));
                            }
                            Err(error) => return Err(error.into()),
                        }
                    }
                }
                if let Some(lease) = &mut relay.lease {
                    lease.stop("Gateway detached".into());
                }
                Ok(())
            })?;
            ctx.publish::<Gateway>(Box::new(Ingress {
                path: config.path.clone(),
            }))
        },
    )?;
    Ok(())
}

struct GatewayRelay {
    lifecycle: Option<Arc<GatewayLifecycle>>,
    lease: Option<GatewayLease>,
    draining: bool,
    closed_runs: VecDeque<(Instant, GatewayRun)>,
}

impl GatewayRelay {
    fn notify(&mut self, event: LifecycleFrame) -> Result<Value> {
        let lifecycle = self
            .lifecycle
            .as_ref()
            .ok_or("Gateway lifecycle relay is not enabled")?;
        match event {
            LifecycleFrame::Start { port } => {
                if self.draining || self.lease.is_some() {
                    return Err("Gateway already started or is draining".into());
                }
                self.lease = Some(lifecycle.started(port)?);
            }
            LifecycleFrame::Drain => self.drain(),
            LifecycleFrame::Stop { reason } => {
                self.drain();
                if let Some(lease) = &mut self.lease {
                    lease.stop(reason.unwrap_or_else(|| "Gateway stopped".into()));
                }
            }
        }
        Ok(json!({"accepted": true}))
    }

    fn drain(&mut self) {
        self.draining = true;
        if let Some(lease) = &self.lease {
            lease.drain();
        }
    }

    fn poll(&mut self, host: &Weak<Kernel>, target: &str, pending: &mut Vec<Observation>) {
        self.expire_closed_runs();
        pending.retain_mut(|observation| {
            if observation.poll(host, target, self.draining) {
                return true;
            }
            if let ObservationKind::Run(run) = &observation.kind
                && run.native.is_some()
            {
                // A native stop can arrive after the separate cancellation stream settles.
                if self.closed_runs.len() == CLOSED_RUN_LIMIT {
                    self.closed_runs.pop_front();
                }
                self.closed_runs.push_back((Instant::now(), run.clone()));
            }
            false
        });
    }

    fn expire_closed_runs(&mut self) {
        while self
            .closed_runs
            .front()
            .is_some_and(|(closed, _)| closed.elapsed() >= CLOSED_RUN_LIFETIME)
        {
            self.closed_runs.pop_front();
        }
    }

    fn observe_stop(
        &mut self,
        host: &Weak<Kernel>,
        target: &str,
        pending: &mut [Observation],
        stop: NativeStop,
    ) -> Result<usize> {
        self.expire_closed_runs();
        let tickets = stop.tickets(
            pending
                .iter()
                .filter_map(|observation| observation.kind.run())
                .chain(self.closed_runs.iter().map(|(_, run)| run)),
        );
        if tickets.is_empty() {
            return Ok(0);
        }
        with_entry(host, target, |entry, ctx| {
            entry.observe_stop(ctx, stop.source, &tickets);
            Ok(())
        })?;
        let turns: BTreeSet<_> = tickets.iter().map(|ticket| ticket.turn).collect();
        for run in pending
            .iter_mut()
            .filter_map(|observation| observation.kind.run_mut())
            .chain(self.closed_runs.iter_mut().map(|(_, run)| run))
        {
            if turns.contains(&run.ticket.turn) {
                run.stop_reported = true;
            }
        }
        Ok(tickets.len())
    }
}

#[derive(Deserialize)]
#[serde(
    tag = "gateway_lifecycle",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum LifecycleFrame {
    Start { port: u16 },
    Drain,
    Stop { reason: Option<String> },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TurnRequest {
    session: String,
    key: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum RunRequest {
    Start {
        session: String,
        key: String,
        text: String,
        native_agent: Option<String>,
    },
    Steer {
        run: String,
        key: String,
        text: String,
    },
    Cancel {
        run: String,
    },
    RunStopped(NativeStop),
    PrepareReset {
        session: String,
        request: String,
        previous_boundary: Option<String>,
    },
    PendingReset {
        session: String,
    },
    FinishReset {
        session: String,
        request: String,
    },
}

#[derive(Clone, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(deny_unknown_fields)]
struct NativeSession {
    agent_id: String,
    session_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeStop {
    source: StopSource,
    sessions: Vec<NativeSession>,
    run_ids: Vec<String>,
}

impl NativeStop {
    fn tickets<'a>(&self, runs: impl Iterator<Item = &'a GatewayRun>) -> Vec<Ticket> {
        let sessions: BTreeSet<_> = self.sessions.iter().collect();
        let requested: BTreeSet<_> = self.run_ids.iter().map(String::as_str).collect();
        let mut matched: BTreeMap<&str, Option<(&Ticket, bool)>> = BTreeMap::new();
        for run in runs {
            let Some(native) = &run.native else { continue };
            if !sessions.contains(&native.session) || !requested.contains(native.id.as_str()) {
                continue;
            }
            matched
                .entry(&native.id)
                .and_modify(|known| match known {
                    Some((ticket, reported)) if *ticket == &run.ticket => {
                        *reported |= run.stop_reported
                    }
                    // The native event has no epoch with which to disambiguate a reused ID.
                    Some(_) => *known = None,
                    None => {}
                })
                .or_insert(Some((&run.ticket, run.stop_reported)));
        }
        self.run_ids
            .iter()
            .filter_map(|id| {
                let (ticket, reported) = matched.remove(id.as_str()).flatten()?;
                (!reported).then(|| ticket.clone())
            })
            .collect()
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Request {
    Lifecycle(LifecycleFrame),
    Run(RunRequest),
    Turn(TurnRequest),
}

fn serve_request(
    host: &Weak<Kernel>,
    target: &str,
    relay: &mut GatewayRelay,
    mut stream: UnixStream,
    pending: &mut Vec<Observation>,
) {
    let request = match read_request(&mut stream) {
        Ok(request) => request,
        Err(error) => return reply(&mut stream, Err(error)),
    };
    match request {
        Request::Lifecycle(event) => reply(&mut stream, relay.notify(event)),
        _ if relay.draining => reply(&mut stream, Err("Gateway is draining".into())),
        Request::Turn(request) => {
            let ticket = match submit(host, target, request) {
                Ok(ticket) => ticket,
                Err(error) => return reply(&mut stream, Err(error)),
            };
            pending.push(Observation {
                stream,
                kind: ObservationKind::Legacy(ticket),
                deadline: Some(Instant::now() + Duration::from_secs(25)),
            });
        }
        Request::Run(request) => {
            let result = admit_run_request(host, target, request, pending, relay);
            match result {
                Ok((ack, Some(kind))) => {
                    // The open observer connection bounds the native handle's authority.
                    if write_frame(&mut stream, &ack).is_ok() {
                        pending.push(Observation {
                            stream,
                            kind,
                            deadline: None,
                        });
                    }
                }
                Ok((ack, None)) => reply(&mut stream, Ok(ack)),
                Err(error) => reply(&mut stream, Err(error)),
            }
        }
    }
}

fn admit_run_request(
    host: &Weak<Kernel>,
    target: &str,
    request: RunRequest,
    pending: &mut [Observation],
    relay: &mut GatewayRelay,
) -> Result<(Value, Option<ObservationKind>)> {
    match request {
        RunRequest::Start {
            session,
            key,
            text,
            native_agent,
        } => {
            let native = native_agent
                .map(|agent_id| -> Result<NativeRun> {
                    let (session_id, session_key) = session
                        .split_once('/')
                        .ok_or("missing native session key")?;
                    if agent_id.is_empty() || session_id.is_empty() || session_key.is_empty() {
                        return Err("invalid native run identity".into());
                    }
                    Ok(NativeRun {
                        id: key.clone(),
                        session: NativeSession {
                            agent_id,
                            session_key: session_key.into(),
                        },
                    })
                })
                .transpose()?;
            let mut random = [0_u8; 16];
            fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
            let run = format!("{:032x}", u128::from_be_bytes(random));
            let ticket = with_entry(host, target, |entry, ctx| {
                entry.submit_from_gateway(ctx, &session, key, text)
            })?;
            let ack = json!({ "run": &run, "turn": ticket.turn });
            Ok((
                ack,
                Some(ObservationKind::Run(GatewayRun {
                    handle: run,
                    ticket,
                    native,
                    stop_reported: false,
                })),
            ))
        }
        RunRequest::Steer { run, key, text } => {
            let ticket = active_ticket(pending, &run)?;
            let receipt = with_entry(host, target, |entry, ctx| {
                entry.steer(ctx, ticket, key, text)
            })?;
            let ack = json!({ "accepted": true, "sequence": receipt.sequence });
            Ok((ack, Some(ObservationKind::Steering(receipt))))
        }
        RunRequest::Cancel { run } => {
            let ticket = active_ticket(pending, &run)?;
            let accepted = with_entry(host, target, |entry, ctx| {
                entry.cancel_from_gateway(ctx, ticket)
            })?;
            Ok((json!({ "accepted": accepted }), None))
        }
        RunRequest::RunStopped(stop) => {
            let observed = relay.observe_stop(host, target, pending, stop)?;
            Ok((json!({ "observed": observed }), None))
        }
        RunRequest::PrepareReset {
            session,
            request,
            previous_boundary,
        } => {
            let prepared = with_entry(host, target, |entry, ctx| {
                entry.prepare_gateway_reset(ctx, &session, request, previous_boundary)
            })?;
            Ok((json!({ "prepared": prepared }), None))
        }
        RunRequest::PendingReset { session } => {
            let state = with_entry(host, target, |entry, ctx| {
                entry.gateway_reset_state(ctx, &session)
            })?;
            Ok((state, None))
        }
        RunRequest::FinishReset { session, request } => {
            let epoch = with_entry(host, target, |entry, ctx| {
                entry.finish_gateway_reset(ctx, &session, &request)
            })?;
            Ok((json!({ "epoch": epoch }), None))
        }
    }
}

fn active_ticket<'a>(pending: &'a [Observation], run: &str) -> Result<&'a Ticket> {
    pending
        .iter()
        .filter_map(|observation| observation.kind.run())
        .find(|active| active.handle == run)
        .map(|active| &active.ticket)
        .ok_or_else(|| "unknown Gateway run".into())
}

fn write_frame(stream: &mut UnixStream, value: &Value) -> Result<()> {
    serde_json::to_writer(&mut *stream, value)?;
    stream.write_all(b"\n")?;
    Ok(())
}

fn reply(stream: &mut UnixStream, result: Result<Value>) {
    let result = result.unwrap_or_else(|error| json!({ "error": error.to_string() }));
    let _ = write_frame(stream, &result);
}

fn read_request(stream: &mut UnixStream) -> Result<Request> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut bytes = Vec::new();
    BufReader::new(&mut *stream)
        .take(65_537)
        .read_until(b'\n', &mut bytes)?;
    if bytes.len() > 65_536 {
        return Err("Gateway request too large".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn submit(host: &Weak<Kernel>, target: &str, request: TurnRequest) -> Result<Ticket> {
    with_entry(host, target, |entry, ctx| {
        entry.submit(ctx, &request.session, request.key, request.text)
    })
}

fn with_entry<T>(
    host: &Weak<Kernel>,
    target: &str,
    call: impl FnOnce(&crate::AgentEntry, aios_kernel::CallContext<'_>) -> Result<T>,
) -> Result<T> {
    let kernel = host.upgrade().ok_or("Agent kernel is unavailable")?;
    kernel
        .service::<Entry>(target)
        .ok_or("Agent entry unavailable")?
        .call(call)?
}

enum ObservationKind {
    Legacy(Ticket),
    Run(GatewayRun),
    Steering(SteeringReceipt),
}

#[derive(Clone)]
struct GatewayRun {
    handle: String,
    ticket: Ticket,
    native: Option<NativeRun>,
    stop_reported: bool,
}

#[derive(Clone)]
struct NativeRun {
    id: String,
    session: NativeSession,
}

struct Observation {
    stream: UnixStream,
    kind: ObservationKind,
    deadline: Option<Instant>,
}

impl ObservationKind {
    fn run(&self) -> Option<&GatewayRun> {
        match self {
            Self::Run(run) => Some(run),
            _ => None,
        }
    }

    fn run_mut(&mut self) -> Option<&mut GatewayRun> {
        match self {
            Self::Run(run) => Some(run),
            _ => None,
        }
    }

    fn status(&self, host: &Weak<Kernel>, target: &str) -> Result<Option<Value>> {
        with_entry(host, target, |entry, ctx| match self {
            Self::Legacy(ticket) => match entry.follow(ctx, ticket)? {
                TurnStatus::Pending => Ok(None),
                TurnStatus::Completed(text) => {
                    Ok(Some(json!({ "answer": text, "turn": ticket.turn })))
                }
                TurnStatus::Cancelled => Err("turn cancelled".into()),
                TurnStatus::Interrupted => {
                    Err("turn interrupted; effects may require reconciliation".into())
                }
                TurnStatus::Failed(reason) => Err(reason.into()),
            },
            Self::Run(run) => match entry.follow(ctx, &run.ticket)? {
                TurnStatus::Pending => Ok(None),
                status => Ok(Some(serde_json::to_value(status)?)),
            },
            Self::Steering(receipt) => match entry.follow_steering(ctx, receipt)? {
                SteeringStatus::Queued => Ok(None),
                status => Ok(Some(serde_json::to_value(status)?)),
            },
        })
    }
}

impl Observation {
    fn poll(&mut self, host: &Weak<Kernel>, target: &str, draining: bool) -> bool {
        let response = match self.kind.status(host, target) {
            Ok(Some(status)) => Ok(status),
            Ok(None) if !draining && self.deadline.is_none_or(|until| Instant::now() < until) => {
                // Streaming clients keep the duplex socket open while observing.
                // The legacy CLI may half-close immediately after sending its frame.
                return self.deadline.is_some() || self.observer_connected();
            }
            Ok(None) => Err("observation ended before completion".into()),
            Err(error) => Err(error),
        };
        reply(&mut self.stream, response);
        false
    }

    fn observer_connected(&mut self) -> bool {
        if self.stream.set_nonblocking(true).is_err() {
            return false;
        }
        let probe = self.stream.read(&mut [0_u8; 1]);
        self.stream.set_nonblocking(false).is_ok()
            && probe.is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_native_stop_cannot_choose_between_reused_run_ids_across_session_epochs() {
        let session = NativeSession {
            agent_id: "main".into(),
            session_key: "session".into(),
        };
        let earlier = GatewayRun {
            handle: "previous-handle".into(),
            ticket: Ticket {
                session: "session-id/session".into(),
                epoch: 0,
                turn: 7,
            },
            native: Some(NativeRun {
                id: "reused-run-id".into(),
                session: session.clone(),
            }),
            stop_reported: true,
        };
        let mut current = earlier.clone();
        current.handle = "current-handle".into();
        current.ticket.epoch = 1;
        current.ticket.turn = 8;
        current.stop_reported = false;
        let stop = NativeStop {
            source: StopSource::Client,
            sessions: vec![session],
            run_ids: vec!["reused-run-id".into()],
        };
        assert!(stop.tickets([&earlier, &current].into_iter()).is_empty());
        assert_eq!(
            stop.tickets(std::iter::once(&current)),
            vec![current.ticket]
        );
    }
}
