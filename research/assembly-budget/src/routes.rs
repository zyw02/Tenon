use super::work;
use aios_kernel::{ComponentSelection, Kernel, KernelBuilder, ScopeLimits, Target};
#[cfg(not(feature = "dynamic"))]
use aios_kernel::{Manifest, Service, ServiceId};
use std::io::{self, BufRead};
use std::time::{Duration, Instant};

#[cfg(feature = "dynamic")]
use plugin_dylib_host::Tool;

#[cfg(not(feature = "dynamic"))]
struct Tool;
#[cfg(not(feature = "dynamic"))]
impl Service for Tool {
    const ID: ServiceId = ServiceId {
        name: "bench.text",
        major: 1,
    };
    type Api = dyn Fn(String) -> String + Send + Sync;
}

#[cfg(feature = "dynamic")]
fn trusted(path: &str, digest: &str) -> [u8; 32] {
    let code = std::fs::read(path).unwrap();
    let hash = ring::digest::digest(&ring::digest::SHA256, &code);
    let actual: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(actual, digest);
    hash.as_ref().try_into().unwrap()
}

#[cfg(feature = "dynamic")]
fn prepare(b: &mut KernelBuilder) -> ComponentSelection<'static> {
    use plugin_dylib_host::{Artifact, Host};
    let host = Host::new(4 << 20, 2, Duration::from_secs(3)).unwrap();
    host.register(b, "check", false).unwrap();
    // SAFETY: a reviewed test artifact sealed and rechecked by the loader;
    // its digest is pinned at build time by build.sh.
    let artifact = unsafe {
        Artifact::approved(
            "hash.so".into(),
            trusted("hash.so", env!("DY_HASH")),
            String::new(),
        )
    };
    ComponentSelection::configured_value("check", artifact)
}

#[cfg(not(feature = "dynamic"))]
fn prepare(b: &mut KernelBuilder) -> ComponentSelection<'static> {
    use std::sync::{Arc, Mutex};
    b.register(
        Manifest::new("check").provides_named::<Tool>("check", 0),
        |ctx| {
            let process = Arc::new(Mutex::new(Some(scheduled())));
            let cleanup = process.clone();
            ctx.defer(move |_| {
                drop(cleanup.lock().unwrap().take());
                Ok(())
            });
            ctx.publish_named::<Tool>(
                "check",
                Box::new(move |data: String| process.lock().unwrap().as_mut().unwrap()(data)),
            )
        },
    )
    .unwrap();
    ComponentSelection::new("check")
}

#[cfg(feature = "worker")]
fn scheduled() -> impl FnMut(String) -> String + Send {
    use std::{
        io::{BufReader, Write},
        process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    };
    struct ChildTool {
        child: Child,
        input: Option<ChildStdin>,
        out: BufReader<ChildStdout>,
    }
    impl Drop for ChildTool {
        fn drop(&mut self) {
            self.input.take();
            assert!(self.child.wait().unwrap().success());
        }
    }
    let mut cmd = match std::env::args().nth(1).unwrap().as_str() {
        "node" => {
            let mut c = Command::new(std::env::var("AB_NODE").unwrap());
            c.arg("child.js");
            c
        }
        "rust" => Command::new("./hash-child"),
        _ => panic!("expected worker mode"),
    };
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut worker = ChildTool {
        input: child.stdin.take(),
        out: BufReader::new(child.stdout.take().unwrap()),
        child,
    };
    let mut line = String::new();
    worker.out.read_line(&mut line).unwrap();
    assert_eq!(line, "ready\n");
    move |mut value| {
        value.push('\n');
        worker
            .input
            .as_mut()
            .unwrap()
            .write_all(value.as_bytes())
            .unwrap();
        let mut answer = String::new();
        assert!(worker.out.read_line(&mut answer).unwrap() > 0);
        assert_eq!(answer.pop(), Some('\n'));
        answer
    }
}

#[cfg(any(feature = "aot", feature = "interpreter"))]
fn scheduled() -> Box<dyn FnMut(String) -> String + Send> {
    use std::sync::mpsc::{SyncSender, sync_channel};
    if !std::env::args().nth(1).unwrap().ends_with("-thread") {
        return Box::new(backend());
    }
    // Hold the engine fixed and measure just the extra thread handoff.
    let (tx, rx) = sync_channel::<(String, SyncSender<String>)>(1);
    let (ready, started) = sync_channel(1);
    let owner = std::thread::spawn(move || {
        let mut execute = backend();
        ready.send(()).unwrap();
        for (input, reply) in rx {
            reply.send(execute(input)).unwrap();
        }
    });
    started.recv().unwrap();
    struct Lane(
        Option<SyncSender<(String, SyncSender<String>)>>,
        Option<std::thread::JoinHandle<()>>,
    );
    impl Drop for Lane {
        fn drop(&mut self) {
            drop(self.0.take());
            self.1.take().unwrap().join().unwrap();
        }
    }
    let lane = Lane(Some(tx), Some(owner));
    Box::new(move |input| {
        let (reply, result) = sync_channel(1);
        lane.0.as_ref().unwrap().send((input, reply)).unwrap();
        result.recv_timeout(Duration::from_secs(4)).unwrap()
    })
}

#[cfg(feature = "interpreter")]
fn backend() -> impl FnMut(String) -> String + Send {
    let mut config = wasmi::Config::default();
    config.consume_fuel(true);
    let engine = wasmi::Engine::new(&config);
    let module = wasmi::Module::new(&engine, &std::fs::read("hash.wasm").unwrap()[..]).unwrap();
    let mut store = wasmi::Store::new(&engine, ());
    store.set_fuel(10_000_000).unwrap();
    let linker = wasmi::Linker::new(&engine);
    let instance = linker.instantiate_and_start(&mut store, &module).unwrap();
    let memory = instance.get_memory(&store, "memory").unwrap();
    let buf = instance
        .get_typed_func::<(), i32>(&store, "buffer")
        .unwrap()
        .call(&mut store, ())
        .unwrap() as usize;
    let run = instance.get_typed_func::<i32, i32>(&store, "run").unwrap();
    move |s| {
        store.set_fuel(10_000_000).unwrap();
        memory.write(&mut store, buf, s.as_bytes()).unwrap();
        (run.call(&mut store, s.len() as i32).unwrap() as u32).to_string()
    }
}

#[cfg(feature = "aot")]
fn backend() -> impl FnMut(String) -> String + Send {
    use ring::digest::{SHA256, digest};
    let mut config = wasmtime::Config::new();
    config.consume_fuel(true);
    let engine = wasmtime::Engine::new(&config).unwrap();
    let code = std::fs::read("hash.cwasm").unwrap();
    let sha: String = digest(&SHA256, &code)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(sha, env!("AOT_HASH"));
    // SAFETY: exact bytes produced by our local packer and verified above
    // against a digest embedded at build time. Never deserialize untrusted AOT.
    let module = unsafe { wasmtime::Module::deserialize(&engine, &code) }.unwrap();
    let mut store = wasmtime::Store::new(&engine, ());
    store.set_fuel(10_000_000).unwrap();
    let instance = wasmtime::Instance::new(&mut store, &module, &[]).unwrap();
    let memory = instance.get_memory(&mut store, "memory").unwrap();
    let buf = instance
        .get_typed_func::<(), i32>(&mut store, "buffer")
        .unwrap()
        .call(&mut store, ())
        .unwrap() as usize;
    let run = instance
        .get_typed_func::<i32, i32>(&mut store, "run")
        .unwrap();
    move |s| {
        store.set_fuel(10_000_000).unwrap();
        memory.write(&mut store, buf, s.as_bytes()).unwrap();
        (run.call(&mut store, s.len() as i32).unwrap() as u32).to_string()
    }
}

fn calls(k: &Kernel, n: usize, size: usize) {
    // The same 26 inputs and same host-side validation for all paths.
    let data: Vec<_> = (0..26u8)
        .map(|i| {
            let s = String::from_utf8(vec![b'a' + i; size]).unwrap();
            let expected = work::checksum(s.as_bytes()).to_string();
            (s, expected)
        })
        .collect();
    let target = k.service_named::<Tool>("bench", "check").unwrap();
    let mut ns = Vec::with_capacity(n);
    for i in 0..n {
        let (value, expected) = &data[i % 26];
        let input = value.clone();
        let start = Instant::now();
        let output = target
            .call(|tool, _| {
                #[cfg(feature = "dynamic")]
                {
                    tool.call(plugin_dylib_host::Request {
                        call_id: String::new(),
                        text: input,
                    })
                    .unwrap()
                    .text
                }
                #[cfg(not(feature = "dynamic"))]
                {
                    tool(input)
                }
            })
            .unwrap();
        ns.push(start.elapsed().as_nanos());
        assert_eq!(&output, expected);
    }
    ns.sort_unstable();
    println!(
        "{} {} {}",
        n,
        ns[(n * 50).div_ceil(100) - 1],
        ns[(n * 95).div_ceil(100) - 1]
    );
}

pub fn run() {
    let mut b = KernelBuilder::new();
    let choice = prepare(&mut b);
    let k = b.build();
    k.open_scope("bench", ScopeLimits::default()).unwrap();
    k.set_target("bench", Target::new(&[choice])).unwrap();
    println!("ready");
    for cmd in io::stdin().lock().lines() {
        match cmd.unwrap().as_str() {
            "warm" => calls(&k, 256, 1024),
            "small" => calls(&k, 1024, 1024),
            "large" => calls(&k, 128, 65536),
            "end" => break,
            _ => panic!("unknown command"),
        }
    }
    k.set_target("bench", Target::from_ids(&[])).unwrap();
    assert_eq!(k.collect_retired(Duration::from_secs(3)).pending, 0);
}
