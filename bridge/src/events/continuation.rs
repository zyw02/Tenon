//! One-shot reverse calls for borrowed async next(). The future stays on
//! the source stack. A remote invocation can only request its own next step.
use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::oneshot;

type Reply = oneshot::Sender<Result<Value>>;
struct Entry {
    parent: Option<String>,
    handoff: oneshot::Sender<Reply>,
}
#[derive(Default)]
pub(crate) struct Steps(Mutex<BTreeMap<String, Entry>>);

struct Guard<'a>(&'a Steps, String);
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        lock(&self.0.0).remove(&self.1);
    }
}

impl Steps {
    pub fn bind(&self, id: &str, payload: &Value) -> Result<()> {
        if payload.get("phase").and_then(Value::as_str) != Some("waterfall") {
            return Ok(());
        }
        let ticket = payload
            .get("requestId")
            .and_then(Value::as_str)
            .ok_or("missing ticket")?;
        let mut map = lock(&self.0);
        let entry = map.get_mut(ticket).ok_or("inactive ticket")?;
        if entry.parent.is_some() {
            return Err("ticket already bound".into());
        }
        entry.parent = Some(id.into());
        Ok(())
    }
    pub fn allows(&self, ticket: &Value, parent: Option<&str>) -> bool {
        let (Some(id), Some(parent)) = (ticket.as_str(), parent) else {
            return false;
        };
        lock(&self.0)
            .get(id)
            .is_some_and(|s| s.parent.as_deref() == Some(parent))
    }
    pub async fn proceed(&self, ticket: String) -> Result<Value> {
        let entry = lock(&self.0)
            .remove(&ticket)
            .ok_or("inactive continuation")?;
        let (tx, rx) = oneshot::channel();
        entry.handoff.send(tx).map_err(|_| "continuation expired")?;
        rx.await?
    }
}
pub(super) async fn around<V: Serialize + DeserializeOwned + Send>(
    dest: Route,
    topic: Topic,
    data: Value,
    ctx: &Ctx<'_, Call>,
    next: impl Future<Output = Result<V>>,
) -> Result<V> {
    let wire = dest.wire.clone();
    static TICKET: AtomicU64 = AtomicU64::new(1);
    let id = TICKET
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |x| x.checked_add(1))
        .map_err(|_| "continuation exhausted")?;
    let ticket = format!("next-{id}");
    let body = Body::Hook {
        request_id: ticket.clone(),
        hook: topic.name.clone(),
        phase: "waterfall".into(),
        payload: data,
    };
    let (tx, rx) = oneshot::channel();
    lock(&wire.steps.0).insert(
        ticket.clone(),
        Entry {
            parent: None,
            handoff: tx,
        },
    );
    let _guard = Guard(&wire.steps, ticket);
    let call = forward(dest, &topic, body, ctx);
    tokio::pin!(call);
    let resume = async {
        if let Ok(tx) = rx.await {
            let result = next.await.and_then(|v| Ok(serde_json::to_value(v)?));
            let _ = tx.send(result);
        }
    };
    // Keep polling the remote exchange while next() makes progress. If the
    // remote short-circuits or the caller goes away, drop the unused future.
    let reply = tokio::select! {
        r=&mut call=>r?,
        _=resume=>call.await?,
    };
    Ok(serde_json::from_value(reply)?)
}

pub(super) async fn proceed<V: DeserializeOwned>(
    wire: Arc<Wire>,
    ticket: String,
    ctx: &Ctx<'_, Call>,
) -> Result<V> {
    let grant = Outgoing {
        wire: wire.clone(),
        lease: INBOX,
        methods: Arc::new(BTreeSet::from(["proceed".into()])),
    };
    let peer = Remote::<InboxService>::new(wire.local.identity()?, wire.peer.identity()?, grant)
        .named(&wire.local.id);
    let answer = peer
        .request("proceed", Value::String(ticket), Some(ctx))
        .await?;
    Ok(serde_json::from_value(answer)?)
}
