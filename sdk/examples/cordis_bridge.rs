//! One request and one nested callback over stdin/stdout. This example uses
//! a sequential, process-local test transport. Production transports multiplex
//! replies by requestId, enforce a frame budget and authenticate both peers.
use plugin_sdk::{
    channel::{Endpoint, Exchange, Identity, Parent, Remote},
    envelope::Envelope,
    host::{self, Target},
    prelude::*,
};
use std::io::{BufRead, Read, Write};
fn send(message: &Envelope) -> Result<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(&message.encode()?)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}
fn read() -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let n = std::io::stdin()
        .lock()
        .take(65537)
        .read_until(b'\n', &mut buf)?;
    if n == 0 || n > 65536 || buf.last() != Some(&b'\n') {
        return Err("expected a frame <= 64 KiB".into());
    }
    Ok(buf)
}
struct Pipe;
impl Exchange for Pipe {
    fn exchange<'a>(&'a self, req: Envelope, _: Parent<'a>) -> ServiceFuture<'a, Result<Envelope>> {
        Box::pin(async move {
            send(&req)?;
            Envelope::decode(&read()?)
        })
    }
}
#[service(key = "memory", version = "1.0", wire)]
trait Memory {
    async fn search(&self, ctx: &Ctx<'_, Call>, query: String) -> Result<String>;
}
#[service(key = "lookup", version = "1.0", wire)]
trait Lookup {
    async fn run(&self, ctx: &Ctx<'_, Call>, query: String) -> Result<String>;
}
struct Reader;
impl Lookup for Reader {
    async fn run(&self, ctx: &Ctx<'_, Call>, query: String) -> Result<String> {
        let answer = ctx.memory().search(query).await?;
        Ok(format!("lookup({answer})"))
    }
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let local = Identity::new("rust", "app", 1)?;
    let peer = Identity::new("cordis", "app", 2)?;
    let mut b = host::builder();
    let (a, bound) = (local.clone(), peer.clone());
    host::register(
        &mut b,
        Manifest::new("bridge").provide::<MemoryService>(0),
        move |c| {
            c.provide::<MemoryService>(Remote::<MemoryService>::new(a.clone(), bound.clone(), Pipe))
        },
    )?;
    host::register(
        &mut b,
        Manifest::new("lookup")
            .inject::<MemoryService>(0)
            .provide::<LookupService>(0),
        |c| c.provide::<LookupService>(Reader),
    )?;
    let k = b.build();
    k.set_target("app", Target::from_ids(&["lookup", "bridge"]))?;
    let ingress = Endpoint::bind(
        k.service::<LookupService>("app").ok_or("lookup")?,
        local,
        peer,
        &["run"],
    )?;
    // First line is the host's installation metadata, before the first S3
    // frame. A real product supplies this grant via its trusted configuration.
    println!("{}", ingress.grant());
    std::io::stdout().flush()?;
    send(&ingress.receive(&read()?).await?)?;
    let load = ingress.load()?.ok_or("missing channel")?;
    assert_eq!((load.admitted, load.running, load.queued), (1, 0, 0));
    k.set_target("app", Target::default())?;
    Ok(())
}
