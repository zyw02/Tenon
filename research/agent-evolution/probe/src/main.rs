//! Independent research harness. It does not enable Wasm in the product Agent.
use aios_kernel::{ComponentSelection, Kernel, KernelBuilder, Manifest, Service, ServiceId};
use std::{
    io::{self, BufRead, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

#[cfg_attr(feature = "native", path = "native.rs")]
#[cfg_attr(all(feature = "worker", not(feature = "native")), path = "worker.rs")]
#[cfg_attr(
    all(feature = "wasm", not(any(feature = "native", feature = "worker"))),
    path = "wasm.rs"
)]
#[cfg_attr(
    not(any(feature = "wasm", feature = "worker", feature = "native")),
    path = "linked.rs"
)]
mod backend;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
struct Policy;
struct Lease(Arc<Mutex<Option<backend::Instance>>>);
impl Service for Policy {
    const ID: ServiceId = ServiceId {
        name: "probe.rank",
        major: 1,
    };
    type Api = Lease;
}
impl Lease {
    fn rank(&self, input: u64) -> Result<u32> {
        let choice = self
            .0
            .lock()
            .unwrap()
            .as_mut()
            .ok_or("detached")?
            .call(input)?;
        if choice > 4 {
            return Err("invalid candidate index".into());
        }
        Ok(choice)
    }
}

fn make_kernel(count: Arc<AtomicUsize>) -> Result<Kernel> {
    let host = backend::Host::new()?;
    let mut builder = KernelBuilder::new();
    builder.register_configured(
        Manifest::new("ranker").provides::<Policy>(0),
        move |ctx, name: &String| {
            let instance = host.open(name)?;
            let lease = Lease(Arc::new(Mutex::new(Some(instance))));
            count.fetch_add(1, Ordering::SeqCst);
            let cleanup = lease.0.clone();
            let alive = count.clone();
            ctx.defer(move |_| {
                let state = cleanup.lock().unwrap().take().ok_or("double cleanup")?;
                state.stop()?;
                alive.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            });
            // The host checks validity here. Independent quality evaluation
            // takes place in a separate scope, before any production switch.
            lease.rank(INPUT)?;
            ctx.publish::<Policy>(Box::new(lease))
        },
    )?;
    Ok(builder.build())
}

// Candidate 0 has the highest quality but exceeds the latency budget.
// Candidate 1 is the best eligible alternative.
const INPUT: u64 = 0x0a19_143c_325a_6463;
fn select(k: &Kernel, scope: &str, version: &str) -> Result<()> {
    let name = version.split_once('@').map_or(version, |(label, _)| label);
    if !matches!(
        name,
        "v1" | "v2" | "spin" | "oversized" | "capability" | "bad_output" | "state"
    ) {
        return Err("unknown artifact".into());
    }
    let choice = [ComponentSelection::configured("ranker", version.to_owned())];
    k.commit(k.prepare_configured(scope, &choice)?)?;
    Ok(())
}

fn reap(k: &Kernel) -> Result<()> {
    let report = k.collect_retired(Duration::from_secs(2));
    if report.pending != 0 || report.cleaned.iter().any(|slot| !slot.failures.is_empty()) {
        return Err(format!("failed cleanup: {report:?}").into());
    }
    Ok(())
}
fn route(k: &Kernel, scope: &str, word: u64) -> Result<u32> {
    let p = k.service::<Policy>(scope).ok_or("not active")?;
    p.call(|p, _| p.rank(word))?
}
fn switch_while_busy(k: &Kernel, count: &AtomicUsize, version: &str) -> Result<String> {
    let old = k.service::<Policy>("live").ok_or("not active")?;
    let (admit, wait) = mpsc::sync_channel(1);
    let (finish, park) = mpsc::sync_channel(1);
    std::thread::scope(|s| -> Result<String> {
        let thread = s.spawn(move || -> Result<(u32, u32)> {
            old.call(|old, _| -> Result<(u32, u32)> {
                let a = old.rank(INPUT)?;
                admit.send(())?;
                park.recv_timeout(Duration::from_secs(5))?;
                Ok((a, old.rank(INPUT)?))
            })?
        });
        wait.recv_timeout(Duration::from_secs(5))?;
        let update = select(k, "live", version);
        let during = count.load(Ordering::SeqCst);
        let current = route(k, "live", INPUT);
        finish.send(())?;
        let (a, b) = thread.join().unwrap()?;
        update?;
        let current = current?;
        reap(k)?;
        Ok(format!("{a} {b} {current} {during}"))
    })
}
fn execute(k: &Kernel, count: &AtomicUsize, command: &str) -> Result<String> {
    let args = command.split_ascii_whitespace().collect::<Vec<_>>();
    let started = Instant::now();
    let result = match args.as_slice() {
        ["load", scope, version] => {
            select(k, scope, version)?;
            reap(k)?;
            started.elapsed().as_nanos().to_string()
        }
        ["get", scope, word] => route(k, scope, word.parse()?)?.to_string(),
        ["close", scope] => {
            k.close_scope(scope);
            reap(k)?;
            started.elapsed().as_nanos().to_string()
        }
        ["swap", version] => switch_while_busy(k, count, version)?,
        // Commands in this probe are serialized. Kernel::commit additionally
        // rejects a stale base if the prepared view has been superseded.
        ["promote", revision, digest] => {
            let expected = revision.parse::<u64>()?;
            if k.status("live").revision != expected {
                return Err("stale baseline".into());
            }
            switch_while_busy(k, count, &format!("v2@{digest}"))?
        }
        ["status", scope] => format!(
            "{} {}",
            k.status(scope).revision,
            count.load(Ordering::SeqCst)
        ),
        ["bench", n] => {
            let n = n.parse::<usize>()?;
            let p = k.service::<Policy>("live").ok_or("not active")?;
            let mut hash = 0u64;
            let mut state = 0x9e3779b97f4a7c15u64;
            let t = Instant::now();
            for _ in 0..n {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                let r = p.call(|p, _| p.rank(std::hint::black_box(state)))??;
                hash = hash.rotate_left(7) ^ u64::from(r);
            }
            format!("{} {hash}", t.elapsed().as_nanos())
        }
        _ => return Err("unknown command".into()),
    };
    Ok(result)
}

fn main() -> Result<()> {
    let live = Arc::new(AtomicUsize::new(0));
    let kernel = make_kernel(live.clone())?;
    println!("ready");
    io::stdout().flush()?;
    for line in io::stdin().lock().lines() {
        let cmd = line?;
        match execute(&kernel, &live, &cmd) {
            Ok(v) => println!("ok {v}"),
            Err(e) => println!("err {}", e.to_string().replace(['\n', '\r'], " ")),
        }
        io::stdout().flush()?;
    }
    assert_eq!(live.load(Ordering::SeqCst), 0);
    Ok(())
}
