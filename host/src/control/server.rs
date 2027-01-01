//! One host owner. Only service calls overlap, and all of them borrow the
//! same host immutably. No detached tasks can outlive a selection.
use super::{
    address, rejection,
    transport::{self, Inbox, Reply, Request},
};
use futures_util::{StreamExt, stream::FuturesUnordered};
use plugin_host::{Host, Result};
use serde_json::{Value, json};
use std::{io, os::unix::net::UnixListener, path::Path, pin::Pin, thread};
use tokio::sync::oneshot;

const CALLS: usize = 16;

fn receipt(result: Result<Value>) -> Value {
    match result {
        Ok(value) => json!({"ok":value}),
        Err(error) => rejection(error.as_ref()),
    }
}

impl Request {
    async fn shared(self, host: &Host) {
        let result = host.shared_command(&self.line).await;
        let _ = self.reply.send(receipt(result));
    }
}

// Only the first writer can reserve the next turn. Queries still see the
// live selection while earlier calls drain. Give completions and shutdown
// precedence over more input, including a continuous stream of queries.
async fn shared(
    host: &Host,
    requests: &mut Inbox,
    mut signal: Pin<&mut impl Future<Output = ()>>,
) -> Option<Request> {
    let mut calls = FuturesUnordered::new();
    let mut writer = None;
    while writer.is_none() || !calls.is_empty() {
        tokio::select! {
            biased;
            _ = &mut signal => {
                requests.close().await;
                break;
            }
            Some(()) = calls.next(), if !calls.is_empty() => {}
            next = requests.writers.recv(), if writer.is_none() => {
                let Some(request) = next else { break };
                writer = Some(request);
            }
            next = requests.shared.recv() => {
                let Some(request) = next else { break };
                match request.line.split_whitespace().next() {
                    Some("call" | "render" | "action" | "stats" | "source") => {
                        if writer.is_none() && calls.len() < CALLS {
                            calls.push(request.shared(host));
                        } else {
                            request.reject();
                        }
                    }
                    // Only queries and malformed commands. No mutable access.
                    _ => request.shared(host).await,
                }
            }
        }
    }
    while calls.next().await.is_some() {}
    writer
}

struct Worker {
    finish: oneshot::Sender<transport::FinalReply>,
    thread: thread::JoinHandle<io::Result<()>>,
}

pub(crate) struct Endpoint {
    listener: UnixListener,
    worker: Option<Worker>,
    stop: Option<Reply>,
}

impl Endpoint {
    pub fn bind(dir: &Path, profile: &str) -> Result<Self> {
        let listener = UnixListener::bind_addr(&address(dir, profile)?)
            .map_err(|e| format!("cannot serve profile {profile} in {}: {e}", dir.display()))?;
        Ok(Self {
            listener,
            worker: None,
            stop: None,
        })
    }

    pub async fn serve(&mut self, host: &mut Host, signal: impl Future<Output = ()>) -> Result<()> {
        let (ingress, mut requests) = transport::channel();
        let listener = self.listener.try_clone()?;
        let (finish, done) = oneshot::channel();
        self.worker = Some(Worker {
            finish,
            thread: thread::Builder::new()
                .name("local-control".into())
                .spawn(move || transport::run(listener, ingress, done))?,
        });
        tokio::pin!(signal);
        while let Some(request) = shared(host, &mut requests, signal.as_mut()).await {
            requests.begin_write();
            // Never race a commit against a signal or a lost client.
            let result = if request.line == "stop" {
                match host.prepare_planned_stop().await {
                    Ok(()) => {
                        requests.close().await;
                        self.stop = Some(request.reply);
                        return Ok(());
                    }
                    Err(error) => Err(error),
                }
            } else {
                host.command(&request.line).await
            };
            requests.end_write();
            let _ = request.reply.send(receipt(result));
            if requests.writers.is_closed() {
                break;
            }
        }
        Ok(())
    }

    pub fn finish(self, shutdown: &Result<()>, status: Value) -> Result<()> {
        // The worker drops the last listener before acknowledging stop.
        drop(self.listener);
        if let Some(worker) = self.worker {
            let stop = self.stop.map(|reply| {
                let result = match shutdown {
                    Ok(()) => json!({"ok": status}),
                    Err(e) => rejection(e.as_ref()),
                };
                (reply, result)
            });
            let _ = worker.finish.send(stop);
            worker
                .thread
                .join()
                .map_err(|_| "local control reader panicked")??;
        }
        Ok(())
    }
}
