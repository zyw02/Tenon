//! Private, test-only ingress for the container lab. One request per TCP
//! connection for independent balancing. Operator actions are never exposed.
use super::*;
use tokio::{
    io::AsyncReadExt,
    net::TcpStream,
    task::{JoinHandle, JoinSet},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Incoming {
    token: String,
    query: Query,
    #[serde(default)]
    follow: bool,
}

pub(super) async fn invoke(node: &Node, tenant: &str, query: Query) -> Result<Value> {
    let alias = TENANTS
        .into_iter()
        .find(|(s, ..)| *s == tenant)
        .ok_or("unauthorized")?
        .0;
    let handle = node
        .kernel()
        .service_named::<SessionService>(node.scope(), alias)
        .ok_or("no session")?;
    match SessionService::bind(&handle).issue(query).await {
        Ok(result) => Ok(result),
        Err(e) => Ok(json!({"failure":e.to_string()})),
    }
}

async fn handle(
    node: Node,
    mut stream: TcpStream,
    auth: Arc<BTreeMap<String, Id>>,
    counters: Arc<Counters>,
) -> Result<()> {
    let mut line = Vec::new();
    let mut read = BufReader::new((&mut stream).take(4096));
    let len = timeout(Duration::from_secs(5), read.read_until(b'\n', &mut line)).await??;
    // HAProxy readiness check
    if len == 0 {
        return Ok(());
    }
    let mut reply = json!({"failure":"unauthorized"});
    let mut counted = false;
    if line.ends_with(b"\n")
        && let Ok(input) = serde_json::from_slice::<Incoming>(&line)
        && let Some(&alias) = auth.get(&input.token)
        && matches!(
            input.query,
            Query::Echo(..) | Query::Start(..) | Query::Append(..) | Query::Since(..)
        )
    {
        if !input.follow {
            counters.received.fetch_add(1, Ordering::Relaxed);
            counted = true;
            // This one-request protocol requires a full-duplex connection
            // until the reply. A departing caller drops the typed invocation.
            // Only a still-queued remote handler may lose its reservation.
            let mut eof = [0; 1];
            tokio::select! {
                _ = stream.read(&mut eof) => return Ok(()),
                result = invoke(&node, alias, input.query) => reply = result?,
            }
        } else if let Query::Since(key, cursor) = input.query {
            return timeout(
                Duration::from_secs(60),
                follow(&node, alias, &mut stream, key, cursor),
            )
            .await?;
        }
    }
    let response = json!({"entry":node.id(),"reply":reply});
    stream.write_all(format!("{response}\n").as_bytes()).await?;
    if counted {
        counters.answered.fetch_add(1, Ordering::Relaxed);
    }
    stream.shutdown().await?;
    Ok(())
}

// A real long-lived TCP response with a per-event resume cursor. This
// fixture is intentionally outside the kernel and has no notification log
// of its own. Any ingress replica can continue from a committed cursor.
async fn follow(
    node: &Node,
    tenant: Id,
    stream: &mut TcpStream,
    key: String,
    mut cursor: i64,
) -> Result<()> {
    let mut probe = [0; 1];
    loop {
        let page = invoke(node, tenant, Query::Since(key.clone(), cursor)).await?;
        for event in serde_json::from_value::<Vec<Record>>(page)? {
            assert!(event.cursor > cursor);
            cursor = event.cursor;
            let response = json!({"entry":node.id(),"event":event});
            stream.write_all(format!("{response}\n").as_bytes()).await?;
        }
        tokio::select! {
            _ = stream.read(&mut probe) => return Ok(()),
            _ = sleep(Duration::from_millis(200)) => {}
        }
    }
}

pub(super) async fn serve(node: Node, counters: Arc<Counters>) -> Result<JoinHandle<()>> {
    let auth = Arc::new(BTreeMap::from([
        (std::env::var("ROUTING_RED")?, "red"),
        (std::env::var("ROUTING_BLUE")?, "blue"),
    ]));
    assert_eq!(auth.len(), 2);
    let socket = tokio::net::TcpSocket::new_v4()?;
    socket.set_reuseaddr(true)?;
    socket.bind("0.0.0.0:8080".parse()?)?;
    let listener = socket.listen(4096)?;
    Ok(tokio::spawn(async move {
        let mut calls = JoinSet::<Result<()>>::new();
        loop {
            tokio::select! {
                Some(result)=calls.join_next(),if !calls.is_empty()=>{result.expect("ingress task panicked").ok();}
                accepted=listener.accept(), if calls.len()<4096=>{
                    let Ok((stream,_))=accepted else {break};
                    calls.spawn(handle(node.clone(), stream, auth.clone(), counters.clone()));
                }
            }
        }
    }))
}
