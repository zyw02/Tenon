//! One I/O thread per managed host. Never run an operator command here.
//! Socket deadlines apply to framing and delivery, never to the host's work.
use super::{CLIENT_WAIT, MAX_REQUEST, same_user};
use serde_json::{Value, json};
use std::{
    io,
    os::unix::net::UnixListener,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener as Listener, UnixStream},
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::{Instant, timeout, timeout_at},
};

const READERS: usize = 16;
const RESPONSES: usize = 32;
const INBOX: usize = 8;
const WRITERS: usize = 4;

pub(super) type Reply = oneshot::Sender<Value>;
pub(super) type FinalReply = Option<(Reply, Value)>;

pub(super) struct Request {
    pub line: String,
    pub reply: Reply,
}

pub(super) fn busy() -> Value {
    json!({"rejected":{"code":"control_busy","message":"control channel busy, command not started"}})
}

pub(super) struct Ingress {
    shared: mpsc::Sender<Request>,
    writers: mpsc::Sender<Request>,
    exclusive: Arc<Mutex<bool>>,
}

pub(super) struct Inbox {
    pub shared: mpsc::Receiver<Request>,
    pub writers: mpsc::Receiver<Request>,
    exclusive: Arc<Mutex<bool>>,
}

pub(super) fn channel() -> (Ingress, Inbox) {
    let (shared, reads) = mpsc::channel(INBOX);
    let (writers, writes) = mpsc::channel(WRITERS);
    let exclusive = Arc::new(Mutex::new(false));
    (
        Ingress {
            shared,
            writers,
            exclusive: exclusive.clone(),
        },
        Inbox {
            shared: reads,
            writers: writes,
            exclusive,
        },
    )
}

impl Request {
    pub fn reject(self) {
        let _ = self.reply.send(busy());
    }
}

impl Ingress {
    fn submit(&self, request: Request) {
        // Competing conditional loads must revalidate in order. Keep a small
        // FIFO independent of reads and calls, including during a commit.
        if matches!(
            request.line.split_whitespace().next(),
            Some("plan" | "load" | "remove" | "retire" | "stop")
        ) {
            if let Err(e) = self.writers.try_send(request) {
                e.into_inner().reject();
            }
            return;
        }
        // The lock covers only this check + try_send. A reader can get a busy
        // reply even during a synchronous loader step.
        let exclusive = self.exclusive.lock().unwrap();
        let rejected = if *exclusive {
            request
        } else if let Err(e) = self.shared.try_send(request) {
            e.into_inner()
        } else {
            return;
        };
        drop(exclusive);
        rejected.reject();
    }
}

impl Inbox {
    pub fn begin_write(&mut self) {
        *self.exclusive.lock().unwrap() = true;
        while let Ok(request) = self.shared.try_recv() {
            request.reject();
        }
    }

    pub fn end_write(&self) {
        *self.exclusive.lock().unwrap() = false;
    }

    pub async fn close(&mut self) {
        self.shared.close();
        self.writers.close();
        for queue in [&mut self.shared, &mut self.writers] {
            while let Some(request) = queue.recv().await {
                request.reject();
            }
        }
    }
}

async fn frame(mut stream: UnixStream, deadline: Instant) -> Option<(UnixStream, String)> {
    let mut data = Vec::new();
    timeout_at(
        deadline,
        (&mut stream)
            .take(MAX_REQUEST as u64 + 1)
            .read_to_end(&mut data),
    )
    .await
    .ok()?
    .ok()?;
    if data.len() > MAX_REQUEST {
        return None;
    }
    Some((stream, String::from_utf8(data).ok()?))
}

async fn deliver(mut stream: UnixStream, reply: oneshot::Receiver<Value>) {
    // Losing the peer cannot withdraw an already submitted command.
    if let Ok(value) = reply.await {
        let _ = timeout(CLIENT_WAIT, stream.write_all(value.to_string().as_bytes())).await;
    }
}

pub(super) fn run(
    listener: UnixListener,
    ingress: Ingress,
    finish: oneshot::Receiver<FinalReply>,
) -> io::Result<()> {
    listener.set_nonblocking(true)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?
        .block_on(accept(listener, ingress, finish))
}

async fn accept(
    listener: UnixListener,
    ingress: Ingress,
    mut finish: oneshot::Receiver<FinalReply>,
) -> io::Result<()> {
    let listener = Listener::from_std(listener)?;
    let mut readers = JoinSet::new();
    let mut responses = JoinSet::new();
    let stop = loop {
        tokio::select! {
            biased;
            // A closed inbox still returns busy during shutdown and cleanup.
            final_reply = &mut finish => break final_reply.unwrap_or(None),
            Some(done) = responses.join_next() => done?,
            Some(done) = readers.join_next() => {
                let Some((stream, line)) = done? else { continue };
                let (reply, rx) = oneshot::channel();
                if responses.len() < RESPONSES {
                    ingress.submit(Request { line, reply });
                } else {
                    let _ = reply.send(busy());
                }
                responses.spawn(deliver(stream, rx));
            }
            next = listener.accept(), if readers.len() < READERS
                && readers.len() + responses.len() < READERS + RESPONSES => {
                let (stream, _) = match next {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    other => other?,
                };
                if same_user(&stream).is_ok() {
                    readers.spawn(frame(stream, Instant::now() + CLIENT_WAIT));
                }
            }
        }
    };
    // Release the address before reporting a completed stop. Existing
    // connections can finish sending replies without holding the profile.
    drop(listener);
    readers.shutdown().await;
    if let Some((reply, value)) = stop {
        let _ = reply.send(value);
    }
    while let Some(done) = responses.join_next().await {
        done?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn full_inbox_and_exclusive_gate_reject_without_enqueuing() {
        let (ingress, mut requests) = channel();
        let submit = |line: &str| {
            let (reply, result) = oneshot::channel();
            ingress.submit(Request {
                line: line.to_owned(),
                reply,
            });
            result
        };
        let mut reads: Vec<_> = (0..INBOX).map(|_| submit("status")).collect();
        assert_eq!(submit("services").await.unwrap(), busy());
        let first = submit("plan a");
        requests.begin_write();
        for reply in reads.drain(..) {
            assert_eq!(reply.await.unwrap(), busy());
        }
        assert_eq!(submit("call a get null").await.unwrap(), busy());
        assert_eq!(submit("status").await.unwrap(), busy());
        let writes = ["load b --if-plan t", "remove p", "retire p id"];
        assert_eq!(writes.len() + 1, WRITERS);
        let rest = writes.map(submit);
        assert_eq!(submit("stop").await.unwrap(), busy());
        requests.end_write();
        for (n, rx) in std::iter::once(first).chain(rest).enumerate() {
            let item = requests.writers.try_recv().unwrap();
            assert_eq!(item.line, if n == 0 { "plan a" } else { writes[n - 1] });
            item.reply.send(json!(n)).unwrap();
            assert_eq!(rx.await.unwrap(), n);
        }
        let stop = submit("stop");
        let read = submit("status");
        requests.close().await;
        for rx in [stop, read, submit("status"), submit("stop")] {
            assert_eq!(rx.await.unwrap(), busy());
        }
    }

    #[tokio::test]
    async fn stalled_io_expires_but_waiting_for_the_command_is_not_socket_io() {
        let (mut partial, read) = UnixStream::pair().unwrap();
        partial.write_all(b"sto").await.unwrap();
        let (write, _no_reader) = UnixStream::pair().unwrap();
        let (tx, rx) = oneshot::channel();
        tx.send(Value::String("x".repeat(2 * 1024 * 1024))).unwrap();
        let (mut client, slow) = UnixStream::pair().unwrap();
        let (reply, waiting) = oneshot::channel();
        let pending = tokio::spawn(deliver(slow, waiting));
        timeout(CLIENT_WAIT + Duration::from_secs(10), async {
            let (request, ()) = tokio::join!(
                frame(read, Instant::now() + CLIENT_WAIT),
                deliver(write, rx)
            );
            assert!(request.is_none());
            reply.send(json!({"ok":true})).unwrap();
            pending.await.unwrap();
            let mut data = String::new();
            client.read_to_string(&mut data).await.unwrap();
            assert_eq!(data, r#"{"ok":true}"#);
        })
        .await
        .unwrap();
    }
}
