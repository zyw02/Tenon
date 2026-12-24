//! Controlled local experiment, single-threaded from the caller's perspective.
use std::{
    hint::black_box,
    io::{self, BufRead, Write},
    time::Instant,
};

#[cfg(feature = "aot")]
mod timecfg;
#[cfg(any(
    feature = "interpreter",
    feature = "aot",
    not(any(feature = "direct", feature = "native", feature = "worker"))
))]
mod work;

#[cfg_attr(feature = "native", path = "native.rs")]
#[cfg_attr(feature = "direct", path = "direct.rs")]
#[cfg_attr(feature = "worker", path = "worker.rs")]
#[cfg_attr(feature = "interpreter", path = "wasmi.rs")]
#[cfg_attr(feature = "aot", path = "wasmtime.rs")]
#[cfg_attr(
    not(any(
        feature = "native",
        feature = "worker",
        feature = "direct",
        feature = "aot",
        feature = "interpreter"
    )),
    path = "linked.rs"
)]
mod backend;

#[cfg(any(feature = "interpreter", feature = "aot"))]
const FUEL: u64 = 40_000_000;
const MAX: i32 = 270336;

#[cfg(any(
    feature = "aot",
    feature = "interpreter",
    feature = "native",
    feature = "direct",
    feature = "worker"
))]
fn digest(file: &str) -> &'static str {
    include_str!(env!("HP_DIGESTS"))
        .lines()
        .find_map(|line| {
            let (hex, name) = line.split_once("  ")?;
            (name == file).then_some(hex)
        })
        .expect("unapproved fixture")
}
#[cfg(any(
    feature = "aot",
    feature = "interpreter",
    feature = "native",
    feature = "direct",
    feature = "worker"
))]
fn check_file(name: &str) -> Vec<u8> {
    let expected = digest(name);
    let data = std::fs::read(name).unwrap();
    let got = ring::digest::digest(&ring::digest::SHA256, &data);
    assert!(
        got.as_ref()
            .iter()
            .enumerate()
            .all(|(i, &byte)| u8::from_str_radix(&expected[2 * i..2 * i + 2], 16).unwrap() == byte)
    );
    data
}

#[cfg(any(feature = "interpreter", feature = "aot"))]
fn host_observe(n: u32) -> u32 {
    if n == u32::MAX {
        std::thread::sleep(std::time::Duration::from_millis(40));
        return 1;
    }
    work::observed(n)
}

fn main() {
    let policy = std::env::args().nth(1).unwrap();
    let mut host: Option<backend::Backend> = None;
    println!("ready");
    io::stdout().flush().unwrap();
    for line in io::stdin().lock().lines() {
        let line = line.unwrap();
        let mut tokens = line.split_whitespace();
        match tokens.next().unwrap() {
            #[cfg(all(feature = "aot", not(any(feature = "component", feature = "jit"))))]
            "mismatch" => println!("{}", backend::mismatch()),
            "start" => {
                assert!(host.is_none());
                let t = Instant::now();
                let mut active = backend::Backend::start(&policy);
                let value = active.call(&[0, 1, 0, 0, 0]).unwrap();
                println!("{} {}", t.elapsed().as_nanos(), value);
                host = Some(active);
            }
            "call" => {
                let id = tokens.next().unwrap().parse::<usize>().unwrap();
                let n = tokens.next().unwrap().parse::<usize>().unwrap();
                let data = std::fs::read(format!("in-{id}")).unwrap();
                assert!(data.len() <= MAX as usize && n > 0 && n <= 1_000_000);
                let host = host.as_mut().unwrap();
                let t = Instant::now();
                let mut result = 0u64;
                for _ in 0..n {
                    result = result.wrapping_add(black_box(host.call(black_box(&data)).unwrap()));
                }
                println!("{} {result}", t.elapsed().as_nanos());
            }
            "test" => {
                let op = tokens.next().unwrap().parse::<u8>().unwrap();
                let t = Instant::now();
                let response = host.as_mut().unwrap().call(&[op, 0, 0, 0, 0]);
                let ns = t.elapsed().as_nanos();
                match response {
                    Ok(v) => println!("{ns} ok {v}"),
                    Err(e) => println!("{ns} err {}", e.replace(['\n', '\r'], " ")),
                }
            }
            "stop" => {
                let t = Instant::now();
                drop(host.take().unwrap());
                println!("{}", t.elapsed().as_nanos());
            }
            _ => panic!("unknown test"),
        }
        io::stdout().flush().unwrap();
    }
}
