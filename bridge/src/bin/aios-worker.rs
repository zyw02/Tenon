//! TLS host for a local AIOS stdio runtime. One CLI process can host a whole
//! set of plugins in one language runtime. Only the host reads this file.
use aios_bridge::{Result, Worker};
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let path = args
        .next()
        .ok_or("usage: aios-worker worker.json [--once]")?;
    let once = match args.next() {
        None => false,
        Some(s) if s == "--once" && args.next().is_none() => true,
        _ => return Err("usage: aios-worker worker.json [--once]".into()),
    };
    let worker = Worker::open(path).await?;
    if let Some(addr) = worker.local_addr()? {
        println!("listening on {addr}");
    }
    if once {
        return worker.once().await;
    }
    worker.run().wait().await
}
