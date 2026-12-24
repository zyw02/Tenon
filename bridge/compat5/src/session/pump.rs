use super::*;
use bridge::Limits;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

struct Buffered {
    item: Message,
    _permit: OwnedSemaphorePermit,
}

pub(super) async fn relay<S: AsyncRead + AsyncWrite + Unpin + Send>(
    mut state: State,
    socket: WebSocketStream<S>,
    channel: DuplexStream,
    limits: Limits,
) -> Result<()> {
    let (mut sink, mut stream) = socket.split();
    let (mut rx, mut tx) = tokio::io::split(channel);
    let (queue, mut out) = mpsc::channel::<Buffered>(limits.pending * 2 + 16);
    let budget = Arc::new(Semaphore::new(limits.buffered_bytes));
    let writer = async {
        while let Some(next) = out.recv().await {
            timeout(limits.idle, sink.send(next.item)).await??;
        }
        let _ = timeout(limits.handshake, sink.close()).await;
        Result::Ok(())
    };
    // The writer and reader are polled independently. Neither peer needs
    // to finish sending a large message before starting to drain its input.
    let reader = async move {
        let send = |item: Message| -> Result<()> {
            if item.len() > limits.max_frame {
                return Err("external frame too large".into());
            }
            let permit = budget.clone().try_acquire_many_owned(item.len() as u32)?;
            queue
                .try_send(Buffered {
                    item,
                    _permit: permit,
                })
                .map_err(|_| "external writer overloaded")?;
            Ok(())
        };
        let mut last = Instant::now();
        let mut ping = last;
        let mut pulse = tokio::time::interval(limits.heartbeat.min(limits.timeout));
        pulse.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut closing = false;
        let mut remote_closed = false;
        loop {
            let read = Frame::read(&mut rx, limits.max_frame);
            tokio::pin!(read);
            loop {
                while let Some(frame) = state.native.pop_front() {
                    timeout(limits.idle, frame.write(&mut tx, limits.max_frame)).await??;
                }
                while let Some(frame) = state.ws.pop_front() {
                    send(Message::Text(serde_json::to_string(&frame)?.into()))?;
                }
                if closing {
                    return Ok(());
                }
                // Keep the in-progress length-prefixed read alive on a
                // heartbeat or WebSocket frame. Partial reads cannot restart.
                tokio::select! {
                    local=&mut read=>{
                        let frame=local?;
                        if remote_closed {
                            if frame.tag==Tag::Finish { return Ok(()) }
                        } else { closing=state.local_frame(frame)?; }
                        break
                    }
                    external=stream.next(), if !remote_closed=>{
                        last=Instant::now();
                        match external.ok_or("external stream ended")??{
                            Message::Text(v)=>state.incoming(serde_json::from_str(&v)?)?,
                            Message::Ping(_) | Message::Pong(_)=>{},
                            Message::Close(_)=>{
                                remote_closed=true;
                                state.native.push_back(Frame::new(Tag::Finish,1,0,Vec::new()));
                            }
                            _=>return Err("expected a protocol-5 text frame".into()),
                        }
                    }
                    _=pulse.tick()=>{
                        let now=Instant::now();
                        if last.elapsed()>=limits.idle || state.pending.values().any(|p|p.deadline<=now){
                            return Err("external peer timed out".into());
                        }
                        if !remote_closed && ping.elapsed()>=limits.heartbeat{
                            send(Message::Ping(Default::default()))?;
                            ping=now;
                        }
                    }
                }
            }
        }
    };
    tokio::try_join!(reader, writer)?;
    Ok(())
}
