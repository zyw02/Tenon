//! Managed control uses the same public CLI as a deployed operator. Raw
//! streams below are only for peers the CLI intentionally cannot produce.
use super::*;
use std::{
    io::{Read, Write},
    net::Shutdown,
    os::{
        linux::net::SocketAddrExt,
        unix::{
            fs::MetadataExt,
            net::{SocketAddr, UnixStream},
        },
    },
    thread,
    time::{Duration, Instant},
};

fn workspace(label: &str, profile: &str) -> Workspace {
    let work =
        Workspace(std::env::temp_dir().join(format!("control-{label}-{}", std::process::id())));
    fs::create_dir(&work.0).unwrap();
    fs::write(work.0.join("startup"), profile).unwrap();
    run(&work.0, &["profile", "default", "--file", "startup"]);
    work
}

fn peer(dir: &Path) -> UnixStream {
    let meta = fs::metadata(dir).unwrap();
    let id = format!("{}:{}:{}:default", meta.uid(), meta.dev(), meta.ino());
    let digest = ring::digest::digest(&ring::digest::SHA256, id.as_bytes());
    let key: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    let address = SocketAddr::from_abstract_name(format!("plugin-runtime-{key}")).unwrap();
    let stream = UnixStream::connect_addr(&address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
}

#[test]
fn partial_frame_neither_blocks_queries_nor_executes_before_eof() {
    let work = workspace("partial", "[]");
    let dir = &work.0;
    let mut host = start(dir, "default");
    let mut slow = peer(dir);
    slow.write_all(b"sto").unwrap();
    assert_eq!(run(dir, &["status"])["pid"], host.0.id());
    // The first request is still open when the second completes.
    slow.write_all(b"p").unwrap();
    slow.shutdown(Shutdown::Write).unwrap();
    let row: Value = serde_json::from_reader(slow).unwrap();
    assert_eq!(row["ok"]["state"], "stopped");
    assert!(host.0.wait().unwrap().success());
    let mut again = start(dir, "default");
    assert_eq!(run(dir, &["stop"])["pid"], again.0.id());
    assert!(again.0.wait().unwrap().success());
}

// The service marks entry and cannot finish successfully until released by
// the test. Use the real service budget as a watchdog, not a latency target.
const GATE: &str = r#"
use plugin_sdk::prelude::*;
use std::{fs, path::Path, time::Duration};

#[service(key = "gate", version = "1.0", accessor = "gate", wire)]
pub trait Gate {
    async fn wait(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<u64>;
    async fn large(&self) -> Result<String>;
    async fn ping(&self) -> Result<bool>;
}

struct Hold;
impl Gate for Hold {
    async fn wait(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<u64> {
        fs::write(format!("entered-{id}"), "").map_err(|e| e.to_string())?;
        while !Path::new("release").exists() && !Path::new(&format!("release-{id}")).exists() {
            ctx.sleep(Duration::from_millis(2)).await?;
        }
        fs::write(format!("returned-{id}"), "").map_err(|e| e.to_string())?;
        Ok(id)
    }
    async fn large(&self) -> Result<String> { Ok("x".repeat(2 * 1024 * 1024)) }
    async fn ping(&self) -> Result<bool> { Ok(true) }
}

#[plugin(name = "gate", provide(GateService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    use std::io::Write;
    let mut log = fs::OpenOptions::new().create(true).append(true).open("events")
        .map_err(|e| e.to_string())?;
    writeln!(log, "started a").map_err(|e| e.to_string())?;
    ctx.defer(move |_| {
        if Path::new("hold-cleanup").exists() {
            fs::write("cleaning", "").map_err(|e| e.to_string())?;
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while Path::new("hold-cleanup").exists() {
                if std::time::Instant::now() > until { return Err("cleanup watchdog".into()); }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        writeln!(log, "cleaned a").map_err(|e| e.to_string())
    });
    ctx.provide::<GateService>(Hold)
}
"#;

fn fixture(label: &str) -> Workspace {
    let work = workspace(
        label,
        r#"[{"id":"gate","name":"a","scheduling":{"maxInFlight":32,
        "queueCapacity":0,"queueBytes":0,"timeoutMs":30000,
        "replicas":{"min":1,"max":1},"scaling":"fixed"}}]"#,
    );
    let file = work.0.join("gate.rs");
    fs::write(&file, GATE).unwrap();
    install_source(&work.0, "default", "a", &file);
    work
}

fn launch(dir: &Path, args: &[&str]) -> Resident {
    Resident(
        cli(dir)
            .args(args)
            .args(["--plugins", ".", "--json"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    )
}

fn receive(mut client: Resident, ok: bool) -> Value {
    let mut row: Value = serde_json::from_reader(client.0.stdout.take().unwrap()).unwrap();
    let log = std::io::read_to_string(client.0.stderr.take().unwrap()).unwrap();
    assert_eq!(client.0.wait().unwrap().success(), ok, "{row} {log}");
    assert_eq!(row["ok"], ok, "{row}");
    row[if ok { "result" } else { "error" }].take()
}

fn await_marker(dir: &Path, mark: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !dir.join(mark).exists() {
        assert!(Instant::now() < deadline, "missing {mark}");
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn live_queries_complete_inside_a_held_call() {
    let work = fixture("live");
    let dir = &work.0;
    let mut host = start_with(prepared_kernel(), dir, "default");
    let before = run(dir, &["inspect", "gate"]);
    let revision = before["observed_revision"].as_u64().unwrap();
    let mut call = launch(dir, &["call", "gate", "wait", "1"]);
    await_marker(dir, "entered-1");
    assert_eq!(run(dir, &["status"])["pid"], host.0.id());
    assert!(
        call.0.try_wait().unwrap().is_none(),
        "status waited for the call"
    );
    assert_eq!(
        run(dir, &["services"])["services"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let why = run(dir, &["explain", "gate"]);
    assert_eq!(why["plugins"]["gate"]["load"]["running"], 1, "{why}");
    let inspection = run(dir, &["inspect", "gate"]);
    assert_eq!(inspection["current"]["name"], "a");
    assert_eq!(inspection["policy"], before["policy"]);
    assert_eq!(inspection["observed_revision"], revision);
    let lock = fs::File::open(dir).unwrap();
    lock.try_lock().unwrap();
    denied_request(
        dir,
        "default",
        &["inspect", "gate"],
        "plugin directory is busy",
    );
    assert_eq!(run(dir, &["explain"])["profile_unavailable"], true);
    drop(lock);
    assert!(!dir.join("returned-1").exists());
    fs::write(dir.join("release"), "").unwrap();
    assert_eq!(receive(call, true)["result"], 1);
    assert_eq!(run(dir, &["stop"])["loaded"], 0);
    assert!(host.0.wait().unwrap().success());
}

#[test]
fn bad_frames_never_run_a_prefix_or_poison_the_next_request() {
    let work = workspace("frames", "[]");
    let dir = &work.0;
    let mut host = start(dir, "default");
    let send = |data: &[u8]| {
        let mut client = peer(dir);
        client.write_all(data).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        std::io::read_to_string(client).unwrap()
    };
    assert!(send(b"stop\xff").is_empty());
    let mut too_big = vec![b' '; 1024 * 1024 + 1];
    too_big[..4].copy_from_slice(b"stop");
    assert!(send(&too_big).is_empty());
    too_big[..6].copy_from_slice(b"status");
    let valid: Value = serde_json::from_str(&send(&too_big[..1024 * 1024])).unwrap();
    assert_eq!(valid["ok"]["pid"], host.0.id());
    for line in ["", "stop now", "call a b [", "load a --if-plan t extra"] {
        let bad: Value = serde_json::from_str(&send(line.as_bytes())).unwrap();
        assert!(bad["error"].is_string(), "{bad}");
    }
    assert_eq!(run(dir, &["stop"])["loaded"], 0);
    assert!(host.0.wait().unwrap().success());
}

fn busy(dir: &Path, args: &[&str]) {
    let error = receive(launch(dir, args), false);
    assert_eq!(error["code"], "control_busy", "{error}");
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn saturation_reserves_queries_and_a_writer_then_closes_call_admission() {
    let work = fixture("saturation");
    let dir = &work.0;
    let mut host = start_with(prepared_kernel(), dir, "default");
    let mut calls = vec![];
    for i in 0..16 {
        calls.push(launch(dir, &["call", "gate", "wait", &i.to_string()]));
        await_marker(dir, &format!("entered-{i}"));
    }
    let why = run(dir, &["explain", "gate"]);
    assert_eq!(why["plugins"]["gate"]["load"]["running"], 16, "{why}");
    busy(dir, &["call", "gate", "wait", "16"]);
    assert!(!dir.join("entered-16").exists());

    // Leave one call slot available. Only the pending plan can close it.
    fs::write(dir.join("release-15"), "").unwrap();
    assert_eq!(receive(calls.pop().unwrap(), true)["result"], 15);
    let ping = ["call", "gate", "ping", "null"];
    assert_eq!(run(dir, &ping)["result"], true);
    let mut plan = launch(dir, &["plan", "a"]);
    wait_admission(dir, &ping, false);
    let remove = launch(dir, &["remove", "gate"]);
    assert_eq!(run(dir, &["status"])["pid"], host.0.id());
    assert!(plan.0.try_wait().unwrap().is_none());
    fs::write(dir.join("release"), "").unwrap();
    for (id, call) in calls.into_iter().enumerate() {
        assert_eq!(receive(call, true)["result"], id);
    }
    assert!(receive(plan, true)["token"].is_string());
    let removal = receive(remove, true);
    assert_eq!(removal["removed"], "gate");
    let receipt = &removal["receipt"];
    assert_eq!(receipt["published"], true);
    assert_eq!(receipt["revision"], removal["revision"]);
    for stage in ["publication", "retirement", "release"] {
        assert_eq!(receipt[stage], "completed", "{receipt}");
    }
    assert_eq!(run(dir, &["load", "a"])["selected"], "gate");
    assert_eq!(run(dir, &ping)["result"], true);
    assert_eq!(run(dir, &["stop"])["loaded"], 0);
    assert!(host.0.wait().unwrap().success());
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn a_client_not_reading_a_large_reply_does_not_block_status() {
    let work = fixture("blocked-write");
    let dir = &work.0;
    let mut host = start_with(prepared_kernel(), dir, "default");
    let blocked = || {
        let mut slow = peer(dir);
        slow.write_all(b"call gate large null").unwrap();
        slow.shutdown(Shutdown::Write).unwrap();
        let mut first = [0];
        slow.read_exact(&mut first).unwrap();
        (slow, first.to_vec())
    };
    let (mut slow, mut buf) = blocked();
    assert_eq!(run(dir, &["status"])["pid"], host.0.id());
    slow.read_to_end(&mut buf).unwrap();
    let row: Value = serde_json::from_slice(&buf).unwrap();
    assert_eq!(row["ok"]["result"].as_str().unwrap().len(), 2 * 1024 * 1024);

    // A successful stop should free the profile for an immediate restart,
    // even while the previous process is draining a different client's reply.
    let (mut slow, mut buf) = blocked();
    assert_eq!(run(dir, &["stop"])["loaded"], 0);
    let mut again = start_with(prepared_kernel(), dir, "default");
    slow.read_to_end(&mut buf).unwrap();
    let row: Value = serde_json::from_slice(&buf).unwrap();
    assert_eq!(row["ok"]["result"].as_str().unwrap().len(), 2 * 1024 * 1024);
    assert!(host.0.wait().unwrap().success());
    assert_eq!(run(dir, &["stop"])["pid"], again.0.id());
    assert!(again.0.wait().unwrap().success());
}

fn terminate(host: &mut Resident, signal: i32) {
    assert!(host.0.try_wait().unwrap().is_none());
    // SAFETY: this test owns the unreaped child. The PID is still reserved.
    assert_eq!(unsafe { libc::kill(host.0.id() as i32, signal) }, 0);
}

// Poll only side-effect-free probes. No mutation is ever resubmitted.
fn wait_admission(dir: &Path, args: &[&str], admitted: bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let out = cli(dir)
            .args(args)
            .args(["--plugins", ".", "--json"])
            .output()
            .unwrap();
        let row: Value = serde_json::from_slice(&out.stdout).unwrap();
        if !out.status.success() {
            assert_eq!(row["error"]["code"], "control_busy", "{row}");
        }
        if out.status.success() == admitted {
            return row["result"].clone();
        }
        assert!(Instant::now() < deadline, "{row}");
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn lost_load_client_does_not_cancel_or_replay_publication() {
    let work = fixture("lost-load");
    let dir = &work.0;
    let file = dir.join("gate.rs");
    fs::write(
        &file,
        GATE.replace("started a", "started b")
            .replace("cleaned a", "cleaned b"),
    )
    .unwrap();
    install_source(dir, "default", "b", &file);
    for interrupt in [false, true] {
        fs::write(dir.join("events"), "").unwrap();
        fs::write(dir.join("hold-cleanup"), "").unwrap();
        let mut host = start_with(prepared_kernel(), dir, "default");
        let load = launch(dir, &["load", "b"]);
        await_marker(dir, "cleaning");
        drop(load);
        busy(dir, &["status"]);
        busy(dir, &["call", "gate", "ping", "null"]);
        if interrupt {
            terminate(&mut host, libc::SIGINT);
        }
        fs::remove_file(dir.join("hold-cleanup")).unwrap();
        if !interrupt {
            assert_eq!(
                wait_admission(dir, &["status"], true)["selected"]["gate"],
                "b"
            );
            assert_eq!(run(dir, &["stop"])["loaded"], 0);
        }
        assert!(host.0.wait().unwrap().success());
        let events = fs::read_to_string(dir.join("events")).unwrap();
        for event in ["started a", "started b", "cleaned a", "cleaned b"] {
            assert_eq!(
                events.lines().filter(|&s| s == event).count(),
                1,
                "{events}"
            );
        }
        fs::remove_file(dir.join("cleaning")).unwrap();
    }
}

#[test]
#[ignore = "requires PLUGIN_SDK_HOME from kernel prepare and rustc on PATH"]
fn stop_waits_for_cleanup_and_term_drains_calls_with_an_unfinished_frame() {
    let work = fixture("drain");
    let dir = &work.0;
    let mut host = start_with(prepared_kernel(), dir, "default");
    fs::write(dir.join("hold-cleanup"), "").unwrap();
    let first = launch(dir, &["call", "gate", "wait", "1"]);
    await_marker(dir, "entered-1");
    let mut stop = launch(dir, &["stop"]);
    wait_admission(dir, &["call", "gate", "ping", "null"], false);
    assert_eq!(run(dir, &["status"])["pid"], host.0.id());
    assert!(!dir.join("cleaning").exists());
    fs::write(dir.join("release-1"), "").unwrap();
    assert_eq!(receive(first, true)["result"], 1);
    await_marker(dir, "cleaning");
    busy(dir, &["status"]);
    assert!(stop.0.try_wait().unwrap().is_none());
    fs::remove_file(dir.join("hold-cleanup")).unwrap();
    let receipt = receive(stop, true);
    assert_eq!(receipt["state"], "stopped");
    assert_eq!(receipt["loaded"], 0);
    assert_eq!(receipt["pid"], host.0.id());
    assert_eq!(
        fs::read_to_string(dir.join("events")).unwrap(),
        "started a\ncleaned a\n"
    );
    assert!(host.0.wait().unwrap().success());

    let mut host = start_with(prepared_kernel(), dir, "default");
    let mut slow = peer(dir);
    slow.write_all(b"remove gate").unwrap();
    let call = launch(dir, &["call", "gate", "wait", "2"]);
    await_marker(dir, "entered-2");
    terminate(&mut host, libc::SIGTERM);
    wait_admission(dir, &["status"], false);
    assert!(host.0.try_wait().unwrap().is_none());
    fs::write(dir.join("release"), "").unwrap();
    assert_eq!(receive(call, true)["result"], 2);
    assert!(host.0.wait().unwrap().success());
    assert!(dir.join("returned-2").exists());
    assert_eq!(
        fs::read_to_string(dir.join("events"))
            .unwrap()
            .lines()
            .count(),
        4
    );
    let mut again = start_with(prepared_kernel(), dir, "default");
    assert_eq!(run(dir, &["stop"])["pid"], again.0.id());
    assert!(again.0.wait().unwrap().success());
}
