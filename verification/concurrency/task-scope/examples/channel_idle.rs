//! Linux: compare both entry points in the same optimized binary.
//! Each process starts the same providers and makes one call to each.
//! No payloads, external runtimes, execution pools or timers.
use aios_kernel::{KernelBuilder, Manifest, Service, ServiceId};

struct Port;
impl Service for Port {
    const ID: ServiceId = ServiceId {
        name: "idle.port",
        major: 1,
    };
    type Api = usize;
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().expect("direct or channels");
    let n: usize = args.next().expect("provider count").parse().unwrap();
    let mut b = match mode.as_str() {
        "direct" => KernelBuilder::new(),
        "channels" => KernelBuilder::with_service_channels(),
        _ => panic!("unknown mode"),
    };
    let mut ids: Vec<&'static str> = Vec::with_capacity(n);
    for i in 0..n {
        let id: &'static str = Box::leak(format!("port-{i}").into_boxed_str());
        ids.push(id);
        b.register(
            Manifest::new(id).provides_named::<Port>(id, 0),
            move |ctx| ctx.provide_named::<Port>(id, Box::new(i)),
        )
        .unwrap();
    }
    let k = b.build();
    k.commit(k.prepare("test", &ids).unwrap()).unwrap();
    for (i, id) in ids.iter().enumerate() {
        let port = k.service_named::<Port>("test", id).unwrap();
        assert_eq!(port.call(|value, _| *value), Ok(i));
        let load = port.load().unwrap();
        assert_eq!(load.is_some(), mode == "channels");
        if let Some(stats) = load {
            assert_eq!((stats.running, stats.queued, stats.peak_running), (0, 0, 1));
        }
    }
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let read = |name: &str| {
        status
            .lines()
            .find(|line| line.starts_with(name))
            .unwrap()
            .split_ascii_whitespace()
            .nth(1)
            .unwrap()
            .parse::<usize>()
            .unwrap()
    };
    assert_eq!(read("Threads:"), 1);
    println!(
        "{mode} {n} {} {} {}",
        read("VmRSS:"),
        read("RssAnon:"),
        read("Threads:")
    );
    k.close_scope("test");
    assert_eq!(
        k.collect_retired(std::time::Duration::from_secs(5)).pending,
        0
    );
}
