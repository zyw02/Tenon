//! Native `web` profile (`standard` preset) anonymous `web_fetch` split.
//!
//! Native B keeps its stock `@deepseek-ai/dsh-web-fetch-http` row. Split B only
//! disables that row while A mounts the unmodified package and mirrors its
//! single `dsh.web.registerFetchProvider` registration into B's WebRuntime;
//! `tool-web` and the `standard` preset are untouched on both sides.

#[allow(dead_code)]
mod common;

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use common::TestResult;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinHandle,
};
use unified_adapter_dsh::{
    DshHost, SplitComponent, WEB_AGENT_TEST_CONTRACT, WebProviderWorkerOptions, default_dsh_root,
    plugin_worker_spec, web_agent_test_contract, web_provider_worker_spec,
};
use unified_adapter_interop::{CallOptions, Interop, InteropError, WorkerHandle, WorkerSpec};

const FINAL_TEXT: &str = "AIOS_DSH_WEB_FETCH_FINAL_7C41B9";
const REAL_FINAL_TEXT: &str = "AIOS_WEB_REAL_FETCH_DONE";
const DEFAULT_USER_AGENT: &str = "deepseek-harness/0.0.1 (+https://github.com/deepseek-ai)";
const DEFAULT_ACCEPT: &str = "text/html,application/xhtml+xml,text/*;q=0.9,application/json;q=0.8";
const RUN_TIMEOUT: Duration = Duration::from_secs(180);

fn manifest_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

fn node_24() -> PathBuf {
    if let Some(node) = std::env::var_os("AIOS_NODE") {
        return node.into();
    }
    let pinned = PathBuf::from("/home/10361094/.config/nvm/versions/node/v24.22.3/bin/node");
    if pinned.exists() {
        pinned
    } else {
        "node".into()
    }
}

fn process_alive(pid: u32) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn any_process_args_contain(fragment: &str) -> bool {
    let output = Command::new("ps")
        .args(["-eo", "args="])
        .output()
        .expect("ps must execute for process leak checks");
    assert!(
        output.status.success(),
        "ps failed during process leak check"
    );
    let lines = String::from_utf8(output.stdout).expect("ps output must be UTF-8");
    lines
        .lines()
        .any(|line| line.contains(fragment) && !line.contains("ps -eo args="))
}

#[derive(Clone)]
struct LoggedRequest {
    path: String,
    headers: BTreeMap<String, String>,
}

#[derive(Clone)]
struct HttpServerState {
    requests: Arc<Mutex<Vec<LoggedRequest>>>,
    hold_disconnects: Arc<AtomicUsize>,
    marker: String,
    origin: String,
    other_origin: String,
}

struct LocalHttpServer {
    addr: SocketAddr,
    other_addr: SocketAddr,
    requests: Arc<Mutex<Vec<LoggedRequest>>>,
    hold_disconnects: Arc<AtomicUsize>,
    shutdown: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl Drop for LocalHttpServer {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl LocalHttpServer {
    async fn start(marker: &str) -> TestResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let other_listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let other_addr = other_listener.local_addr()?;
        let requests: Arc<Mutex<Vec<LoggedRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let hold_disconnects = Arc::new(AtomicUsize::new(0));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let state = HttpServerState {
            requests: Arc::clone(&requests),
            hold_disconnects: Arc::clone(&hold_disconnects),
            marker: marker.to_owned(),
            origin: format!("http://{addr}"),
            other_origin: format!("http://{other_addr}"),
        };
        let task = tokio::spawn(async move {
            let mut shutdown_rx = shutdown_rx;
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let mut conn_shutdown = shutdown_rx.clone();
                        let conn_state = state.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, conn_state, &mut conn_shutdown).await;
                        });
                    }
                    accepted = other_listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let mut conn_shutdown = shutdown_rx.clone();
                        let conn_state = state.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, conn_state, &mut conn_shutdown).await;
                        });
                    }
                }
            }
        });
        Ok(Self {
            addr,
            other_addr,
            requests,
            hold_disconnects,
            shutdown: shutdown_tx,
            task: Some(task),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn recorded(&self) -> Vec<(String, String)> {
        self.requests
            .lock()
            .expect("http request log")
            .iter()
            .map(|entry| {
                (
                    entry.path.clone(),
                    entry.headers.get("user-agent").cloned().unwrap_or_default(),
                )
            })
            .collect()
    }

    fn last_headers(&self, path: &str) -> Option<BTreeMap<String, String>> {
        self.requests
            .lock()
            .expect("http request log")
            .iter()
            .rev()
            .find(|entry| entry.path == path)
            .map(|entry| entry.headers.clone())
    }

    fn path_count(&self, path: &str) -> usize {
        self.requests
            .lock()
            .expect("http request log")
            .iter()
            .filter(|entry| entry.path == path)
            .count()
    }

    fn hold_disconnects(&self) -> usize {
        self.hold_disconnects.load(Ordering::SeqCst)
    }

    async fn shutdown(mut self) -> TestResult<()> {
        let _ = self.shutdown.send(true);
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
        assert!(
            TcpStream::connect(self.addr).await.is_err(),
            "local HTTP listener {} still accepts connections after shutdown",
            self.addr
        );
        assert!(
            TcpStream::connect(self.other_addr).await.is_err(),
            "local cross-origin listener {} still accepts connections after shutdown",
            self.other_addr
        );
        Ok(())
    }
}

fn stream_body() -> &'static str {
    // 128 deterministic ASCII bytes.
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: Option<&str>,
    extra_headers: &str,
    body: &[u8],
) {
    let content_type_line = content_type
        .map(|value| format!("Content-Type: {value}\r\n"))
        .unwrap_or_default();
    let head = format!(
        "HTTP/1.1 {status} Status\r\n{content_type_line}{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.shutdown().await;
}

async fn write_chunked(stream: &mut TcpStream, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.write_all(b"\r\n0\r\n\r\n").await;
    let _ = stream.shutdown().await;
}

async fn wait_until_client_disconnects(
    stream: &mut TcpStream,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    let mut probe = [0_u8; 1];
    loop {
        let read = tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return false;
                }
                continue;
            }
            read = stream.read(&mut probe) => read,
        };
        match read {
            Ok(0) | Err(_) => return true,
            Ok(_) => {}
        }
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    state: HttpServerState,
    shutdown: &mut watch::Receiver<bool>,
) {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        let read = tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return;
                }
                continue;
            }
            read = stream.read(&mut chunk) => read,
        };
        let Ok(n) = read else { return };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|window| window == b"\r\n\r\n") || buf.len() > 65_536 {
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf).into_owned();
    let path = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("")
        .to_owned();
    let headers = head
        .lines()
        .skip(1)
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect::<BTreeMap<_, _>>();
    state
        .requests
        .lock()
        .expect("http request log")
        .push(LoggedRequest {
            path: path.clone(),
            headers,
        });

    let plain = Some("text/plain; charset=utf-8");
    if path == "/ok" {
        write_response(
            &mut stream,
            200,
            plain,
            "",
            format!("{}\n", state.marker).as_bytes(),
        )
        .await;
    } else if path == "/headers" {
        write_response(&mut stream, 200, plain, "", b"header-check").await;
    } else if let Some(code) = path
        .strip_prefix("/status/")
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|code| (200..=599).contains(code))
    {
        write_response(
            &mut stream,
            code,
            plain,
            "",
            format!("status body {code}").as_bytes(),
        )
        .await;
    } else if let Some(code) = path
        .strip_prefix("/redirect/")
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|code| matches!(code, 301 | 302 | 303 | 307 | 308))
    {
        let location = format!("/final/{code}");
        write_response(
            &mut stream,
            code,
            plain,
            &format!("Location: {location}\r\n"),
            b"",
        )
        .await;
    } else if let Some(code) = path.strip_prefix("/final/") {
        write_response(
            &mut stream,
            200,
            plain,
            "",
            format!("redirect-final-{code} {}", state.marker).as_bytes(),
        )
        .await;
    } else if path == "/chain/0" || path == "/chain/1" {
        let next = if path == "/chain/0" {
            "/chain/1"
        } else {
            "/chain/2"
        };
        write_response(
            &mut stream,
            302,
            plain,
            &format!("Location: {next}\r\n"),
            b"",
        )
        .await;
    } else if path == "/chain/2" {
        write_response(
            &mut stream,
            200,
            plain,
            "",
            format!("chain-complete {}", state.marker).as_bytes(),
        )
        .await;
    } else if path == "/redirect-loop" {
        write_response(&mut stream, 302, plain, "Location: /redirect-loop\r\n", b"").await;
    } else if path == "/redirect-missing-location" {
        write_response(&mut stream, 302, plain, "", b"").await;
    } else if path == "/redirect-cross" {
        let location = format!("{}/cross-target", state.other_origin);
        write_response(
            &mut stream,
            302,
            plain,
            &format!("Location: {location}\r\n"),
            b"",
        )
        .await;
    } else if path == "/redirect-non-http" {
        write_response(
            &mut stream,
            302,
            plain,
            "Location: ftp://127.0.0.1/blocked\r\n",
            b"",
        )
        .await;
    } else if path == "/redirect-userinfo" {
        let authority = state.origin.trim_start_matches("http://");
        let location = format!("http://user:secret@{authority}/ok");
        write_response(
            &mut stream,
            302,
            plain,
            &format!("Location: {location}\r\n"),
            b"",
        )
        .await;
    } else if path == "/redirect-overlong" {
        let location = format!("/{}", "a".repeat(2_100));
        write_response(
            &mut stream,
            302,
            plain,
            &format!("Location: {location}\r\n"),
            b"",
        )
        .await;
    } else if path == "/types/html" {
        write_response(
            &mut stream,
            200,
            Some("text/html; charset=utf-8"),
            "",
            format!("<p>{} html</p>", state.marker).as_bytes(),
        )
        .await;
    } else if path == "/types/xhtml" {
        write_response(
            &mut stream,
            200,
            Some("application/xhtml+xml"),
            "",
            format!("<p>{} xhtml</p>", state.marker).as_bytes(),
        )
        .await;
    } else if path == "/types/text" {
        write_response(
            &mut stream,
            200,
            Some("text/csv; charset=utf-8"),
            "",
            format!("{},plain", state.marker).as_bytes(),
        )
        .await;
    } else if path == "/types/json" {
        write_response(
            &mut stream,
            200,
            Some("application/json"),
            "",
            format!("{{\"tag\":\"{}\"}}", state.marker).as_bytes(),
        )
        .await;
    } else if path == "/types/vendor-json" {
        write_response(
            &mut stream,
            200,
            Some("application/vnd.aios+json"),
            "",
            format!("{{\"vendor\":\"{}\"}}", state.marker).as_bytes(),
        )
        .await;
    } else if path == "/types/xml" {
        write_response(
            &mut stream,
            200,
            Some("application/xml"),
            "",
            format!("<tag>{}</tag>", state.marker).as_bytes(),
        )
        .await;
    } else if path == "/types/vendor-xml" {
        write_response(
            &mut stream,
            200,
            Some("application/vnd.aios+xml; charset=utf-8"),
            "",
            format!("<vendor>{}</vendor>", state.marker).as_bytes(),
        )
        .await;
    } else if path == "/types/unsupported" {
        write_response(
            &mut stream,
            200,
            Some("application/octet-stream"),
            "",
            b"\x00\x01\x02binary",
        )
        .await;
    } else if path == "/types/missing-content-type" {
        write_response(&mut stream, 200, None, "", b"no content type").await;
    } else if path == "/types/bad-charset" {
        write_response(
            &mut stream,
            200,
            Some("text/plain; charset=not-a-real-charset"),
            "",
            b"charset body",
        )
        .await;
    } else if path == "/types/recovered-charset-ok" {
        write_response(
            &mut stream,
            200,
            Some("text/plain; charset=utf-8, not-a-charset"),
            "",
            b"recovered utf-8 body",
        )
        .await;
    } else if path == "/types/recovered-charset-invalid-utf8" {
        // A UTF-8 label among malformed charset tokens recovers a fatal UTF-8
        // decoder; invalid body bytes must then fail decoding.
        write_response(
            &mut stream,
            200,
            Some("text/plain; charset=utf-8, not-a-charset"),
            "",
            b"prefix\xff\xfe\xc3(",
        )
        .await;
    } else if path == "/caps/chars" {
        let body = "x".repeat(100_050);
        write_response(&mut stream, 200, plain, "", body.as_bytes()).await;
    } else if path == "/caps/declared-too-large" {
        // Send only headers declaring a body over the default 5,000,000-byte cap,
        // then keep the socket open until the provider's precheck cancels it.
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 5000001\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.flush().await;
        wait_until_client_disconnects(&mut stream, shutdown).await;
    } else if path == "/caps/declared-small" {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 100\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.flush().await;
        wait_until_client_disconnects(&mut stream, shutdown).await;
    } else if path == "/caps/stream" {
        write_chunked(&mut stream, stream_body().as_bytes()).await;
    } else if path == "/caps/exact" {
        write_chunked(&mut stream, &stream_body().as_bytes()[..48]).await;
    } else if path == "/caps/chars-small" {
        write_response(
            &mut stream,
            200,
            plain,
            "",
            b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ12345678",
        )
        .await;
    } else if path == "/reset" {
        // Drop the TCP stream before sending any response bytes.
    } else if let Some(ms) = path
        .strip_prefix("/delay/")
        .and_then(|value| value.parse::<u64>().ok())
    {
        let mut timer = Box::pin(tokio::time::sleep(Duration::from_millis(ms.min(15_000))));
        let mut probe = [0_u8; 1];
        loop {
            tokio::select! {
                _ = &mut timer => break,
                read = stream.read(&mut probe) => {
                    if read.unwrap_or(0) == 0 { return; }
                }
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() { return; }
                }
            }
        }
        write_response(
            &mut stream,
            200,
            plain,
            "",
            format!("delayed {}", state.marker).as_bytes(),
        )
        .await;
    } else if path == "/hold" {
        // Never answer a held request. A genuine client abort/close is
        // observable independently of B's Agent RPC failing.
        if wait_until_client_disconnects(&mut stream, shutdown).await {
            state.hold_disconnects.fetch_add(1, Ordering::SeqCst);
        }
    } else {
        // Unknown paths fail fast and deterministically instead of hanging.
        write_response(&mut stream, 404, plain, "", b"unknown route").await;
    }
}

fn fetch_calls_yaml(url: &str) -> String {
    serde_json::to_string(&json!([{ "name": "web_fetch", "arguments": { "url": url } }]))
        .expect("serialize mock calls")
}

fn generate_web_overlay(
    directory: &Path,
    split: bool,
    real: bool,
    fetch_url: &str,
    name: &str,
) -> TestResult<PathBuf> {
    let mut yaml = String::new();
    if split {
        // Split's sole business change: remove B's stock HTTP fetch provider.
        yaml.push_str("- id: web-fetch-http\n  disabled: true\n");
    }
    let (title_provider, title_model) = if real {
        ("deepseek-official", "deepseek-flash")
    } else {
        ("mock", "scripted-title")
    };
    yaml.push_str(&format!(
        "- id: session-title-llm\n  config:\n    targetWords: 5\n    targetCjkCharacters: 10\n    maxInputBytes: 4096\n    maxOutputTokens: 64\n    timeoutMs: 60000\n    provider: {title_provider}\n    model: {title_model}\n"
    ));
    yaml.push_str(
        "- id: session-log-deepseek\n  config:\n    enabled: false\n    maxBytes: 8388608\n",
    );
    yaml.push_str(&format!(
        "- insert:\n    - id: dsh-web-test-driver\n      name: '{}'\n      config:\n        worker: !!js process.env.AIOS_INTEROP_WORKER\n        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n        token: !!js process.env.AIOS_INTEROP_TOKEN\n        version: '1'\n",
        manifest_path("tests/fixtures/web-driver-plugin.mjs").display()
    ));
    if !real {
        yaml.push_str(&format!(
            "    - id: mock-llm\n      name: '{}'\n      config:\n        dshRoot: !!js process.env.AIOS_DSH_ROOT\n        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n        script:\n          calls: {}\n          finalText: '{}'\n",
            manifest_path("tests/fixtures/mock-llm.mjs").display(),
            fetch_calls_yaml(fetch_url),
            FINAL_TEXT,
        ));
    } else {
        yaml.push_str(
            "- id: llm-deepseek\n  config:\n    thinking: disabled\n    maxTokens: 512\n",
        );
    }
    let overlay = directory.join(name);
    std::fs::write(&overlay, yaml)?;
    Ok(overlay)
}

fn rewrite_split_fetch_url(overlay: &Path, url: &str) -> TestResult<()> {
    let text = std::fs::read_to_string(overlay)?;
    let replaced = regex_free_replace_call(&text, url)?;
    std::fs::write(overlay, replaced)?;
    Ok(())
}

fn regex_free_replace_call(text: &str, url: &str) -> TestResult<String> {
    let start = text
        .find("          calls: ")
        .ok_or("overlay lost mock calls")?;
    let value_start = start + "          calls: ".len();
    let line_end = text[value_start..]
        .find('\n')
        .map_or(text.len(), |offset| value_start + offset);
    let mut out = String::with_capacity(text.len() + url.len());
    out.push_str(&text[..value_start]);
    out.push_str(&fetch_calls_yaml(url));
    out.push_str(&text[line_end..]);
    Ok(out)
}

fn web_spec(
    node: &Path,
    dsh_root: &Path,
    overlay: &Path,
    home: &Path,
    work: &Path,
    requests: &Path,
) -> WorkerSpec {
    web_provider_worker_spec(WebProviderWorkerOptions {
        node,
        dsh_root,
        overlay,
        dsh_home: home,
        cwd: work,
        read_path: work,
        requests_file: requests,
        final_text: FINAL_TEXT,
    })
}

async fn run_agent(worker: &WorkerHandle, payload: Value) -> TestResult<Value> {
    Ok(worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "run",
            payload,
            CallOptions {
                timeout: Some(RUN_TIMEOUT),
                parent_request_id: None,
            },
        )
        .await?)
}

async fn dispose_agents(worker: &WorkerHandle) -> TestResult<Value> {
    Ok(worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "dispose",
            json!({}),
            CallOptions {
                timeout: Some(Duration::from_secs(30)),
                parent_request_id: None,
            },
        )
        .await?)
}

fn run_payload(session_id: &str, text: &str, work: &Path, real: bool) -> Value {
    let mut payload = json!({
        "sessionId": session_id,
        "text": text,
        "cwd": work.display().to_string(),
        "provider": if real { "deepseek-official" } else { "mock" },
        "model": if real { "deepseek-flash" } else { "scripted-fetch" },
        "preset": "standard",
        "maxTokens": if real { 512 } else { 128 },
    });
    if real {
        payload["reasoningEffort"] = "off".into();
    }
    payload
}

fn events_of_kind<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|event| event["type"] == kind)
        .collect()
}

fn assistant_text(events: &[Value]) -> String {
    let mut text = String::new();
    for event in events_of_kind(events, "assistant/message") {
        if let Some(blocks) = event["data"]["message"]["content"].as_array() {
            for block in blocks {
                if block["type"] == "text" {
                    text.push_str(block["text"].as_str().unwrap_or_default());
                }
            }
        }
    }
    text
}

fn assert_fetch_turn(result: &Value, marker: &str, final_text: &str) {
    assert_eq!(result["profile"], "web", "{result}");
    assert_eq!(result["preset"], "standard", "{result}");
    assert_eq!(result["webApp"], true, "{result}");
    assert_eq!(result["webServer"], true, "{result}");
    assert!(result["messageId"].is_string());
    let events = result["events"].as_array().expect("driver events array");
    let visible = result["visibleTools"].as_array().expect("visible tools");
    assert_eq!(
        visible
            .iter()
            .filter(|name| name.as_str() == Some("web_fetch"))
            .count(),
        1,
        "standard Web Agent must expose exactly one visible web_fetch: {visible:?}"
    );
    let calls: Vec<_> = events_of_kind(events, "tool/call")
        .into_iter()
        .filter(|call| call["data"]["name"] == "web_fetch")
        .collect();
    assert_eq!(
        calls.len(),
        1,
        "expected exactly one web_fetch call: {events:?}"
    );
    let results: Vec<_> = events_of_kind(events, "tool/result")
        .into_iter()
        .filter(|event| {
            event["data"]["message"].to_string().contains("Fetched")
                || event["data"]["message"].to_string().contains(marker)
        })
        .collect();
    assert_eq!(
        results.len(),
        1,
        "expected one web_fetch result: {events:?}"
    );
    let result_event = results[0];
    assert_eq!(result_event["data"]["error"], Value::Null);
    assert_ne!(result_event["data"]["message"]["isError"], true);
    let rendered = result_event["data"]["message"].to_string();
    assert!(
        rendered.contains(marker),
        "tool result lost marker: {rendered}"
    );
    assert!(
        rendered.contains("statusCode\":200") || rendered.contains("HTTP 200"),
        "tool result lost HTTP 200 status: {rendered}"
    );
    assert!(
        assistant_text(events).contains(final_text),
        "assistant text did not contain {final_text}: {events:?}"
    );
}

fn assert_latest_tool_result(path: &Path, marker: &str) -> TestResult<()> {
    let requests: Vec<Value> = std::fs::read_to_string(path)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let conversation: Vec<_> = requests
        .iter()
        .filter(|request| request["purpose"] != "session-title")
        .collect();
    assert!(conversation.len() >= 2, "missing follow-up model request");
    let last = conversation.last().expect("conversation non-empty");
    let has_tool = last["messages"]
        .as_array()
        .is_some_and(|messages| messages.iter().any(|message| message["role"] == "tool"));
    assert!(has_tool, "follow-up model request has no tool message");
    assert!(
        last.to_string().contains(marker),
        "follow-up model request did not receive fetch marker"
    );
    Ok(())
}

fn mounts(description: &Value) -> &[Value] {
    description["mounts"].as_array().map_or(&[], Vec::as_slice)
}

async fn wait_fiber_state(host: &DshHost, state: u64) -> TestResult<Value> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let description = host.describe_plugin().await?;
            if description["mounts"][0]["fiberState"].as_u64() == Some(state) {
                return Ok(description);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| format!("A did not enter native Cordis fiber state {state}"))?
}

async fn wait_native_registrations(host: &DshHost, expected: u64) -> TestResult<Value> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let description = host.describe_provider().await?;
            if description["nativeRegistrations"].as_u64() == Some(expected) {
                return Ok(description);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| format!("B nativeRegistrations did not reach {expected}"))?
}

fn assert_split_mount(description: &Value) {
    assert_eq!(description["nativeDependencies"], json!([]));
    assert_eq!(mounts(description).len(), 1);
    assert_eq!(mounts(description)[0]["instance"], "web-fetch-http");
    assert_eq!(
        mounts(description)[0]["module"],
        "@deepseek-ai/dsh-web-fetch-http"
    );
    assert_eq!(mounts(description)[0]["fiberState"], 2);
}

async fn start_native_web(root: &Path, spec: WorkerSpec) -> TestResult<(Interop, WorkerHandle)> {
    let interop = Interop::new(root)?;
    let worker = interop.spawn(spec).await?;
    interop.bind_remote(worker.id(), worker.id(), web_agent_test_contract())?;
    Ok((interop, worker))
}

fn assert_web_error(value: &Value, code: &str) {
    assert_eq!(
        value["name"],
        json!("WebError"),
        "unexpected error: {value}"
    );
    assert_eq!(value["code"], json!(code), "unexpected error: {value}");
    assert_eq!(
        value["isWebError"],
        json!(true),
        "unexpected error: {value}"
    );
    assert!(
        value["message"]
            .as_str()
            .is_some_and(|text| !text.is_empty()),
        "WebError projection lost message: {value}"
    );
}

async fn web_fetch(worker: &WorkerHandle, url: &str) -> TestResult<Value> {
    web_fetch_payload(worker, json!({ "url": url })).await
}

async fn web_fetch_payload(worker: &WorkerHandle, payload: Value) -> TestResult<Value> {
    Ok(worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "webFetch",
            payload,
            CallOptions {
                timeout: Some(Duration::from_secs(20)),
                parent_request_id: None,
            },
        )
        .await?)
}

async fn assert_default_provider_metadata(worker: &WorkerHandle) -> TestResult<()> {
    let description: Value = worker
        .call(
            WEB_AGENT_TEST_CONTRACT,
            "1",
            "describe",
            json!({}),
            CallOptions {
                timeout: Some(Duration::from_secs(20)),
                parent_request_id: None,
            },
        )
        .await?;
    let web = &description["web"];
    let providers = web["fetchProviders"]
        .as_array()
        .expect("web fetch provider listing");
    let http = providers
        .iter()
        .find(|entry| entry["id"] == "http")
        .unwrap_or_else(|| panic!("http fetch provider missing from {providers:?}"));
    assert_eq!(http["available"], json!(true), "{http}");
    assert!(
        http["description"]["en"]
            .as_str()
            .is_some_and(|text| !text.is_empty()),
        "provider picker metadata missing: {http}"
    );
    assert_eq!(web["fetchReady"], json!(true), "{web}");
    assert_eq!(web["fetchReadyForMockRoute"], json!(true), "{web}");
    Ok(())
}

async fn assert_web_fetch_driver_validation(
    worker: &WorkerHandle,
    server: &LocalHttpServer,
) -> TestResult<()> {
    let invalid = [
        json!(null),
        json!([]),
        json!({}),
        json!({ "url": 42 }),
        json!({ "url": "" }),
        json!({ "url": server.url("/ok"), "extra": true }),
        json!({ "url": server.url("/ok"), "abortAfterMs": 0 }),
        json!({ "url": server.url("/ok"), "abortAfterMs": 60_001 }),
        json!({ "url": server.url("/ok"), "abortAfterMs": "soon" }),
    ];
    for payload in invalid {
        let error = worker
            .call(
                WEB_AGENT_TEST_CONTRACT,
                "1",
                "webFetch",
                payload.clone(),
                CallOptions {
                    timeout: Some(Duration::from_secs(5)),
                    parent_request_id: None,
                },
            )
            .await
            .expect_err("invalid webFetch payload must be rejected");
        assert_eq!(
            error.code(),
            "invalid_request",
            "payload {payload} returned {error}"
        );
    }
    Ok(())
}

async fn assert_default_fetch_matrix(
    worker: &WorkerHandle,
    server: &LocalHttpServer,
) -> TestResult<()> {
    assert_default_provider_metadata(worker).await?;
    assert_web_fetch_driver_validation(worker, server).await?;

    let headers_result = web_fetch(worker, &server.url("/headers")).await?;
    assert_eq!(headers_result["statusCode"], 200, "{headers_result}");
    assert_eq!(headers_result["body"]["kind"], "text");
    assert_eq!(headers_result["truncated"], false);
    let headers = server
        .last_headers("/headers")
        .expect("/headers request logged");
    assert_eq!(
        headers.get("user-agent").map(String::as_str),
        Some(DEFAULT_USER_AGENT)
    );
    assert_eq!(
        headers.get("accept").map(String::as_str),
        Some(DEFAULT_ACCEPT)
    );
    for forbidden in ["authorization", "cookie", "proxy-authorization"] {
        assert!(
            !headers.contains_key(forbidden),
            "ambient {forbidden} header sent"
        );
    }

    for (url, code) in [
        ("not a valid URL at all".to_owned(), "WEB_INVALID_URL"),
        ("ftp://127.0.0.1/file".to_owned(), "WEB_INVALID_URL"),
        ("file:///etc/passwd".to_owned(), "WEB_INVALID_URL"),
        (
            format!("http://user:secret@{}/ok", server.addr),
            "WEB_BLOCKED_URL",
        ),
        (
            format!("{}?pad={}", server.url("/ok"), "a".repeat(2_100)),
            "WEB_INVALID_URL",
        ),
    ] {
        let result = web_fetch(worker, &url).await?;
        assert_web_error(&result, code);
    }

    for status in [404_u64, 500] {
        let result = web_fetch(worker, &server.url(&format!("/status/{status}"))).await?;
        assert_eq!(result["statusCode"], status, "{result}");
        assert_eq!(result["body"]["kind"], "text");
        assert_eq!(result["truncated"], false);
        assert!(
            result["body"]["content"]
                .as_str()
                .is_some_and(|text| text.contains(&status.to_string()))
        );
    }
    let unknown = web_fetch(worker, &server.url("/unknown-route-must-404")).await?;
    assert_eq!(unknown["statusCode"], 404, "{unknown}");

    for status in [301_u64, 302, 303, 307, 308] {
        let result = web_fetch(worker, &server.url(&format!("/redirect/{status}"))).await?;
        assert_eq!(result["statusCode"], 200, "{result}");
        assert_eq!(result["url"], server.url(&format!("/final/{status}")));
        assert!(
            result["body"]["content"]
                .as_str()
                .is_some_and(|text| text.contains(&format!("redirect-final-{status}")))
        );
    }
    let loop_before = server.path_count("/redirect-loop");
    let loop_error = web_fetch(worker, &server.url("/redirect-loop")).await?;
    assert_web_error(&loop_error, "WEB_REDIRECT_BLOCKED");
    assert_eq!(server.path_count("/redirect-loop") - loop_before, 6);
    assert_web_error(
        &web_fetch(worker, &server.url("/redirect-missing-location")).await?,
        "WEB_PROVIDER_ERROR",
    );
    assert_web_error(
        &web_fetch(worker, &server.url("/redirect-cross")).await?,
        "WEB_REDIRECT_BLOCKED",
    );
    assert_eq!(server.path_count("/cross-target"), 0);
    assert_web_error(
        &web_fetch(worker, &server.url("/redirect-non-http")).await?,
        "WEB_INVALID_URL",
    );
    assert_web_error(
        &web_fetch(worker, &server.url("/redirect-overlong")).await?,
        "WEB_INVALID_URL",
    );
    assert_web_error(
        &web_fetch(worker, &server.url("/redirect-userinfo")).await?,
        "WEB_BLOCKED_URL",
    );

    for (path, kind) in [
        ("/types/html", "html"),
        ("/types/xhtml", "html"),
        ("/types/text", "text"),
        ("/types/json", "text"),
        ("/types/vendor-json", "text"),
        ("/types/xml", "text"),
        ("/types/vendor-xml", "text"),
    ] {
        let result = web_fetch(worker, &server.url(path)).await?;
        assert_eq!(result["statusCode"], 200, "{path}: {result}");
        assert_eq!(result["body"]["kind"], kind, "{path}: {result}");
        assert_eq!(result["truncated"], false, "{path}: {result}");
        assert!(
            result["body"]["content"]
                .as_str()
                .is_some_and(|text| !text.is_empty()),
            "{path}: {result}"
        );
    }
    for path in [
        "/types/unsupported",
        "/types/missing-content-type",
        "/types/bad-charset",
        "/types/recovered-charset-invalid-utf8",
    ] {
        assert_web_error(
            &web_fetch(worker, &server.url(path)).await?,
            "WEB_UNSUPPORTED_CONTENT_TYPE",
        );
    }
    let recovered = web_fetch(worker, &server.url("/types/recovered-charset-ok")).await?;
    assert_eq!(recovered["statusCode"], 200, "{recovered}");
    assert_eq!(recovered["body"]["kind"], "text");
    assert_eq!(recovered["body"]["content"], "recovered utf-8 body");
    assert_eq!(recovered["truncated"], false);

    let chars = web_fetch(worker, &server.url("/caps/chars")).await?;
    assert_eq!(chars["statusCode"], 200, "{chars}");
    assert_eq!(chars["truncated"], true, "{chars}");
    assert_eq!(
        chars["body"]["content"]
            .as_str()
            .expect("char cap content")
            .len(),
        100_000
    );
    assert_web_error(
        &web_fetch(worker, &server.url("/caps/declared-too-large")).await?,
        "WEB_FETCH_TOO_LARGE",
    );

    let disconnects_before = server.hold_disconnects();
    let aborted = web_fetch_payload(
        worker,
        json!({ "url": server.url("/hold"), "abortAfterMs": 200 }),
    )
    .await?;
    assert_web_error(&aborted, "WEB_ABORTED");
    tokio::time::timeout(Duration::from_secs(5), async {
        while server.hold_disconnects() <= disconnects_before {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "external web fetch abort did not close the real HTTP socket")?;

    let closed_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let refused_addr = closed_listener.local_addr()?;
    drop(closed_listener);
    assert_web_error(
        &web_fetch(worker, &format!("http://{refused_addr}/refused")).await?,
        "WEB_FETCH_CONNECTION_REFUSED",
    );

    let reset = web_fetch(worker, &server.url("/reset")).await?;
    assert_eq!(reset["isWebError"], json!(true), "reset must fail: {reset}");
    assert_eq!(reset["name"], "WebError", "reset must fail: {reset}");
    assert_eq!(
        reset["code"], "WEB_FETCH_CONNECTION_INTERRUPTED",
        "reset must preserve its transport error class: {reset}"
    );

    // The mirrored/native provider remains usable after abort and transport errors.
    let after = web_fetch(worker, &server.url("/ok")).await?;
    assert_eq!(after["statusCode"], 200);
    Ok(())
}

fn raw_mount_payload(config: Value) -> Value {
    let mut payload = unified_adapter_dsh::web_fetch_http_mount_payload();
    payload["config"] = config;
    payload
}

async fn raw_mount(worker: &WorkerHandle, config: Value) -> Result<Value, InteropError> {
    worker
        .call(
            unified_adapter_dsh::contracts::WORKER_MOUNT_CONTRACT,
            "1",
            "mount",
            raw_mount_payload(config),
            CallOptions {
                timeout: Some(Duration::from_secs(15)),
                parent_request_id: None,
            },
        )
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_native_and_split_fetch_with_live_restart() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    assert!(node.exists(), "Node 24 is required: {}", node.display());
    assert!(
        dsh_root
            .join("node_modules/@deepseek-ai/dsh-web-app/presets/standard.patch.yml")
            .exists()
    );
    let marker = format!("AIOS_WEB_FETCH_MARKER_{}", std::process::id());
    let server = LocalHttpServer::start(&marker).await?;
    let ok_url = server.url("/ok");
    let hold_url = server.url("/hold");
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;

    // Native baseline: untouched standard preset keeps native web-fetch-http.
    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_requests = temp.path().join("native-requests.jsonl");
    let native_overlay = generate_web_overlay(
        temp.path(),
        false,
        false,
        &ok_url,
        "web-fetch-native.patch.yml",
    )?;
    let native_root = temp.path().join("native-interop");
    let native_spec = web_spec(
        &node,
        &dsh_root,
        &native_overlay,
        &native_home,
        &work,
        &native_requests,
    );
    let (native_interop, native_worker) = start_native_web(&native_root, native_spec).await?;
    let native_pid = native_worker.pid();
    let native = run_agent(
        &native_worker,
        run_payload(
            "web-native-fetch",
            &format!("Fetch {ok_url} once."),
            &work,
            false,
        ),
    )
    .await?;
    assert_fetch_turn(&native, &marker, FINAL_TEXT);
    assert_latest_tool_result(&native_requests, &marker)?;
    assert_default_fetch_matrix(&native_worker, &server).await?;
    let native_disposed = dispose_agents(&native_worker).await?;
    assert_eq!(native_disposed["disposed"], json!(["web-native-fetch"]));
    let native_id = native_worker.id().to_owned();
    native_interop.shutdown().await?;
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(native_id).exists());

    // Split: B disables only its native web-fetch-http row; A mounts the
    // original package and registers one mirrored fetch provider in B.
    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_requests = temp.path().join("split-requests.jsonl");
    let split_overlay = generate_web_overlay(
        temp.path(),
        true,
        false,
        &ok_url,
        "web-fetch-split.patch.yml",
    )?;
    let provider = web_spec(
        &node,
        &dsh_root,
        &split_overlay,
        &split_home,
        &work,
        &split_requests,
    );
    let split_root = temp.path().join("split-interop");
    let host = DshHost::start_component(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::WebFetchHttp,
    )
    .await?;
    let plugin = host.plugin_worker();
    assert_split_mount(&host.describe_plugin().await?);
    let initial_provider = host.describe_provider().await?;
    assert_eq!(initial_provider["nativeRegistrations"], 1);
    assert_eq!(
        initial_provider["calls"]["dsh.web.registerFetchProvider"],
        1
    );

    let split = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-fetch",
            &format!("Fetch {ok_url} once."),
            &work,
            false,
        ),
    )
    .await?;
    assert_fetch_turn(&split, &marker, FINAL_TEXT);
    assert_latest_tool_result(&split_requests, &marker)?;
    assert_default_fetch_matrix(&host.provider_handle().await, &server).await?;
    let after_fetch_provider = host.describe_provider().await?;
    assert_eq!(after_fetch_provider["nativeRegistrations"], 1);
    assert_eq!(
        after_fetch_provider["calls"]["dsh.web.registerFetchProvider"], 1,
        "split fetch must reuse the single registered provider"
    );

    // mock-llm's script.calls is fixed at B boot and advances by prior tool
    // results. Boot a fresh B epoch whose first scripted call targets /hold so
    // a brand-new session holds a genuine in-flight web_fetch at the server.
    rewrite_split_fetch_url(&split_overlay, &hold_url)?;
    host.stop_provider().await?;
    let hold_provider = host.restart_provider().await?;
    wait_fiber_state(&host, 2).await?;
    assert_eq!(
        wait_native_registrations(&host, 1).await?["nativeRegistrations"],
        1
    );

    let hold_requests_before = server.path_count("/hold");
    let hold_disconnects_before = server.hold_disconnects();
    let hold_handle = host.provider_handle().await;
    let hold_work = work.clone();
    let held = tokio::spawn(async move {
        run_agent(
            &hold_handle,
            run_payload(
                "web-split-fetch-hold",
                &format!("Fetch {hold_url} now."),
                &hold_work,
                false,
            ),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if server.path_count("/hold") > hold_requests_before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "B never reached the hanging /hold HTTP endpoint")?;
    host.stop_provider().await?;
    assert!(
        held.await?.is_err(),
        "the in-flight Web fetch turn unexpectedly succeeded after B stopped"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while server.hold_disconnects() <= hold_disconnects_before {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "A's in-flight HTTP connection was not aborted after B stopped")?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert!(!process_alive(hold_provider.pid));
    wait_fiber_state(&host, 0).await?;

    // Restart B back on /ok: A reactivates its fiber, re-registers one provider,
    // and a fresh fetch succeeds with no duplicate provider registration.
    rewrite_split_fetch_url(&split_overlay, &ok_url)?;
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.id, hold_provider.id);
    assert_eq!(restarted.epoch, hold_provider.epoch + 1);
    assert_ne!(restarted.pid, hold_provider.pid);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    wait_fiber_state(&host, 2).await?;
    assert_eq!(
        wait_native_registrations(&host, 1).await?["nativeRegistrations"],
        1
    );
    let after_restart = run_agent(
        &host.provider_handle().await,
        run_payload(
            "web-split-fetch-after-restart",
            &format!("Fetch {ok_url} once more."),
            &work,
            false,
        ),
    )
    .await?;
    assert_fetch_turn(&after_restart, &marker, FINAL_TEXT);
    let restarted_provider = host.describe_provider().await?;
    assert_eq!(restarted_provider["nativeRegistrations"], 1);
    assert_eq!(
        restarted_provider["calls"]["dsh.web.registerFetchProvider"],
        1
    );

    // Unmount while B is live so A's provider disposer crosses the bridge and
    // removes the native registration from B's WebRuntime.
    host.unmount_plugin().await?;
    assert!(mounts(&host.describe_plugin().await?).is_empty());
    assert_eq!(
        wait_native_registrations(&host, 0).await?["nativeRegistrations"],
        0
    );
    host.drain_mirror_releases().await?;
    let a_after_unmount = host.describe_plugin().await?;
    let b_after_unmount = host.describe_provider().await?;
    for (side, references) in [
        ("A", &a_after_unmount["mirror"]["references"]),
        ("B", &b_after_unmount["references"]),
    ] {
        for field in [
            "localReferences",
            "remoteReferences",
            "localSignals",
            "remoteSignals",
            "pendingContinuationReleases",
            "failedContinuationReleases",
        ] {
            assert_eq!(
                references[field], 0,
                "{side} {field} did not return to zero after fetch provider unmount: {references}"
            );
        }
    }
    let disposed = dispose_agents(&host.provider_handle().await).await?;
    assert_eq!(
        disposed["disposed"],
        json!(["web-split-fetch-after-restart"])
    );

    let plugin_pid = plugin.pid;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin_pid));
    assert!(!process_alive(hold_provider.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!split_root.join(&plugin.id).exists());
    assert!(!split_root.join(&restarted.id).exists());

    let recorded = server.recorded();
    assert!(
        recorded
            .iter()
            .any(|(path, ua)| path == "/ok" && !ua.is_empty()),
        "server must record /ok requests with a User-Agent: {recorded:?}"
    );
    assert!(recorded.iter().any(|(path, _)| path == "/hold"));
    server.shutdown().await?;
    Ok(())
}

fn generate_native_fetch_config_overlay(
    directory: &Path,
    config: &Value,
    name: &str,
) -> TestResult<PathBuf> {
    let path = generate_web_overlay(directory, false, false, "http://127.0.0.1/unused", name)?;
    let mut yaml = std::fs::read_to_string(&path)?;
    yaml.push_str("- id: web-fetch-http\n  config:\n");
    for (key, value) in config.as_object().expect("custom config object") {
        let rendered = match value.as_str() {
            Some(text) => serde_json::to_string(text)?,
            None => value.to_string(),
        };
        yaml.push_str(&format!("    {key}: {rendered}\n"));
    }
    std::fs::write(&path, yaml)?;
    Ok(path)
}

async fn assert_custom_a_behavior(
    worker: &WorkerHandle,
    server: &LocalHttpServer,
    custom: &Value,
) -> TestResult<()> {
    // Custom User-Agent is preserved across a followed same-origin redirect.
    let redirected = web_fetch(worker, &server.url("/redirect/302")).await?;
    assert_eq!(redirected["statusCode"], 200, "{redirected}");
    for path in ["/redirect/302", "/final/302"] {
        assert_eq!(
            server
                .last_headers(path)
                .and_then(|map| map.get("user-agent").cloned()),
            Some(custom["userAgent"].as_str().unwrap().to_owned()),
            "custom UA lost on {path}"
        );
    }

    // maxRedirects = 1 allows one hop (chain/1 -> chain/2) and follows only the
    // first hop of chain/0 before refusing hop two.
    let one_hop = web_fetch(worker, &server.url("/chain/1")).await?;
    assert_eq!(one_hop["statusCode"], 200, "{one_hop}");
    let chain1_before = server.path_count("/chain/1");
    let chain2_before = server.path_count("/chain/2");
    assert_web_error(
        &web_fetch(worker, &server.url("/chain/0")).await?,
        "WEB_REDIRECT_BLOCKED",
    );
    assert_eq!(server.path_count("/chain/1") - chain1_before, 1);
    assert_eq!(server.path_count("/chain/2"), chain2_before);

    // Streamed byte truncation, exact byte cap, and Content-Length precheck.
    let truncated_bytes = web_fetch(worker, &server.url("/caps/stream")).await?;
    assert_eq!(truncated_bytes["truncated"], true, "{truncated_bytes}");
    assert_eq!(
        truncated_bytes["body"]["content"],
        json!(&stream_body()[..48])
    );
    let exact_bytes = web_fetch(worker, &server.url("/caps/exact")).await?;
    assert_eq!(exact_bytes["truncated"], false, "{exact_bytes}");
    assert_eq!(exact_bytes["body"]["content"], json!(&stream_body()[..48]));
    assert_web_error(
        &web_fetch(worker, &server.url("/caps/declared-small")).await?,
        "WEB_FETCH_TOO_LARGE",
    );

    // Direct provider timeout stays WEB_FETCH_TIMEOUT (no 30s or 65s bridge race).
    let started = std::time::Instant::now();
    let disconnects_before = server.hold_disconnects();
    let timed_out = web_fetch(worker, &server.url("/hold")).await?;
    assert_web_error(&timed_out, "WEB_FETCH_TIMEOUT");
    assert!(started.elapsed() < Duration::from_secs(2));
    tokio::time::timeout(Duration::from_secs(5), async {
        while server.hold_disconnects() <= disconnects_before {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "provider timeout did not close the held HTTP socket")?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_fetch_custom_config_validation_and_replay() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let server = LocalHttpServer::start("AIOS_CUSTOM_CONFIG_MARKER").await?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let custom_a = json!({
        "maxResponseBytes": 48,
        "maxBodyChars": 1000,
        "timeoutMs": 1000,
        "maxRedirects": 1,
        "userAgent": "unified-adapter-WebFetch-Custom/9.9",
    });
    // Native B applies the same five fields on its stock provider row.
    let native_overlay = generate_native_fetch_config_overlay(
        temp.path(),
        &custom_a,
        "web-fetch-native-custom.patch.yml",
    )?;
    let native_home = temp.path().join("native-custom-home");
    std::fs::create_dir(&native_home)?;
    let (native_interop, native_worker) = start_native_web(
        &temp.path().join("native-custom-interop"),
        web_spec(
            &node,
            &dsh_root,
            &native_overlay,
            &native_home,
            &work,
            &temp.path().join("native-custom-requests.jsonl"),
        ),
    )
    .await?;
    assert_default_provider_metadata(&native_worker).await?;
    assert_custom_a_behavior(&native_worker, &server, &custom_a).await?;
    let native_pid = native_worker.pid();
    native_interop.shutdown().await?;
    assert!(!process_alive(native_pid));

    let home = temp.path().join("custom-home");
    std::fs::create_dir(&home)?;
    let requests = temp.path().join("custom-requests.jsonl");
    let overlay = generate_web_overlay(
        temp.path(),
        true,
        false,
        &server.url("/ok"),
        "web-fetch-custom.patch.yml",
    )?;
    let host = DshHost::start_component_configured(
        &temp.path().join("custom-interop"),
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        web_spec(&node, &dsh_root, &overlay, &home, &work, &requests),
        SplitComponent::WebFetchHttp,
        custom_a.clone(),
    )
    .await?;
    let plugin = host.plugin_worker();
    assert_split_mount(&host.describe_plugin().await?);
    assert_eq!(
        host.describe_plugin().await?["mounts"][0]["config"],
        custom_a
    );
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 1);

    assert_custom_a_behavior(&host.provider_handle().await, &server, &custom_a).await?;

    // Unmount + remount replays DshHost's stored custom config and fiber disposer.
    host.unmount_plugin().await?;
    assert!(mounts(&host.describe_plugin().await?).is_empty());
    assert_eq!(
        wait_native_registrations(&host, 0).await?["nativeRegistrations"],
        0
    );
    let remounted = host.mount_plugin().await?;
    assert_eq!(remounted["config"], custom_a);
    assert_eq!(remounted["fiberState"], 2);
    assert_eq!(
        web_fetch(&host.provider_handle().await, &server.url("/caps/stream")).await?["body"]["content"],
        json!(&stream_body()[..48])
    );

    // A B restart reloads A's original plugin fiber with its resolved config.
    host.stop_provider().await?;
    host.restart_provider().await?;
    assert_eq!(
        wait_native_registrations(&host, 1).await?["nativeRegistrations"],
        1
    );
    assert_eq!(
        host.describe_plugin().await?["mounts"][0]["config"],
        custom_a
    );
    let b = host.provider_handle().await;
    assert_custom_a_behavior(&b, &server, &custom_a).await?;

    // Invalid configs are rejected with explicit invalid_request and leak no
    // mount entry or B-side provider registration.
    host.unmount_plugin().await?;
    assert_eq!(
        wait_native_registrations(&host, 0).await?["nativeRegistrations"],
        0
    );
    let invalid_configs = [
        json!(null),
        json!([]),
        json!("fast"),
        json!({ "unknown": 1 }),
        json!({ "maxResponseBytes": "48" }),
        json!({ "maxResponseBytes": 0 }),
        json!({ "maxBodyChars": -1 }),
        json!({ "maxBodyChars": "many" }),
        json!({ "timeoutMs": 0 }),
        json!({ "timeoutMs": 60_001 }),
        json!({ "timeoutMs": 120_000 }),
        json!({ "maxRedirects": -1 }),
        json!({ "maxRedirects": 1.5 }),
        json!({ "userAgent": 7 }),
    ];
    for config in invalid_configs {
        let error = raw_mount(&host.plugin_handle(), config.clone())
            .await
            .expect_err("invalid web-fetch-http config must fail");
        assert_eq!(error.code(), "invalid_request", "config {config}: {error}");
        assert!(mounts(&host.describe_plugin().await?).is_empty());
        assert_eq!(host.describe_provider().await?["nativeRegistrations"], 0);
    }

    // Explicit empty config resolves the unchanged upstream defaults.
    let empty = raw_mount(&host.plugin_handle(), json!({})).await?;
    assert_eq!(
        empty["config"],
        unified_adapter_dsh::default_web_fetch_http_config()
    );
    assert_default_provider_metadata(&host.provider_handle().await).await?;
    host.unmount_plugin().await?;
    assert_eq!(
        wait_native_registrations(&host, 0).await?["nativeRegistrations"],
        0
    );

    // Boundary timeoutMs 60_000 is valid, mounts cleanly, and unmounts cleanly.
    let boundary = raw_mount(&host.plugin_handle(), json!({ "timeoutMs": 60_000 })).await?;
    assert_eq!(boundary["config"]["timeoutMs"], 60_000);
    assert_eq!(boundary["config"]["maxRedirects"], 5);
    assert_eq!(boundary["config"]["userAgent"], json!(DEFAULT_USER_AGENT));
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 1);
    host.unmount_plugin().await?;
    assert_eq!(
        wait_native_registrations(&host, 0).await?["nativeRegistrations"],
        0
    );

    // maxRedirects = 0 and custom char truncation on a second custom mount.
    let custom_b = json!({
        "maxResponseBytes": 256,
        "maxBodyChars": 20,
        "timeoutMs": 1000,
        "maxRedirects": 0,
        "userAgent": "unified-adapter-WebFetch-ZeroRedirect/1",
    });
    raw_mount(&host.plugin_handle(), custom_b.clone()).await?;
    assert_eq!(
        wait_native_registrations(&host, 1).await?["nativeRegistrations"],
        1
    );
    let final_before = server.path_count("/final/301");
    assert_web_error(
        &web_fetch(&b, &server.url("/redirect/301")).await?,
        "WEB_REDIRECT_BLOCKED",
    );
    assert_eq!(server.path_count("/final/301"), final_before);
    let chars_small = web_fetch(&b, &server.url("/caps/chars-small")).await?;
    assert_eq!(chars_small["body"]["content"], "abcdefghijklmnopqrst");
    assert_eq!(chars_small["truncated"], true);

    host.unmount_plugin().await?;
    assert!(mounts(&host.describe_plugin().await?).is_empty());
    assert_eq!(
        wait_native_registrations(&host, 0).await?["nativeRegistrations"],
        0
    );

    // Configured-host admission also propagates the worker's invalid_request.
    let bad_home = temp.path().join("bad-config-home");
    std::fs::create_dir(&bad_home)?;
    let bad_overlay = generate_web_overlay(
        temp.path(),
        true,
        false,
        &server.url("/ok"),
        "web-fetch-bad-config.patch.yml",
    )?;
    let bad_root = temp.path().join("bad-config-interop");
    let bad_error = DshHost::start_component_configured(
        &bad_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        web_spec(
            &node,
            &dsh_root,
            &bad_overlay,
            &bad_home,
            &work,
            &temp.path().join("bad-config-requests.jsonl"),
        ),
        SplitComponent::WebFetchHttp,
        json!({ "timeoutMs": 60_001 }),
    )
    .await
    .err()
    .expect("configured host must reject timeoutMs above bridge budget");
    assert!(
        bad_error.to_string().contains("timeoutMs")
            || bad_error.to_string().contains("invalid_request"),
        "unexpected configured mount error: {bad_error}"
    );
    assert!(
        !any_process_args_contain(
            bad_overlay
                .file_name()
                .expect("bad overlay filename")
                .to_string_lossy()
                .as_ref()
        ),
        "failed configured mount leaked a worker process"
    );
    assert_eq!(
        std::fs::read_dir(&bad_root).map_or(0, |entries| entries.count()),
        0,
        "failed configured mount left worker directories behind"
    );

    dispose_agents(&host.provider_handle().await).await?;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    server.shutdown().await?;
    Ok(())
}

fn rewrite_mock_rules(overlay: &Path, rules: &Value) -> TestResult<()> {
    let text = std::fs::read_to_string(overlay)?;
    let marker = "          calls: ";
    let start = text.find(marker).ok_or("overlay lost mock script calls")?;
    let end = text[start..]
        .find('\n')
        .map_or(text.len(), |offset| start + offset);
    let mut rewritten = text;
    rewritten.replace_range(
        start..end,
        &format!("          rules: {}", serde_json::to_string(rules)?),
    );
    std::fs::write(overlay, rewritten)?;
    Ok(())
}

fn tool_result_errors(result: &Value) -> Vec<Value> {
    events_of_kind(result["events"].as_array().expect("events"), "tool/result")
        .into_iter()
        .map(|event| event["data"]["error"].clone())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_tool_failure_projections_preserve_web_error_identity() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let server = LocalHttpServer::start("AIOS_TOOL_PROJECTION_MARKER").await?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let cases = [
        ("WEB_PROJ_URL", "not a URL".to_owned(), "WEB_INVALID_URL"),
        (
            "WEB_PROJ_USERINFO",
            format!("http://u:p@{}/ok", server.addr),
            "WEB_BLOCKED_URL",
        ),
        (
            "WEB_PROJ_CONTENT",
            server.url("/types/unsupported"),
            "WEB_UNSUPPORTED_CONTENT_TYPE",
        ),
        (
            "WEB_PROJ_REDIRECT",
            server.url("/redirect-cross"),
            "WEB_REDIRECT_BLOCKED",
        ),
        (
            "WEB_PROJ_SIZE",
            server.url("/caps/declared-too-large"),
            "WEB_FETCH_TOO_LARGE",
        ),
    ];
    let rules = Value::Array(
        cases
            .iter()
            .map(|(tag, url, _)| {
                json!({
                    "when": tag,
                    "calls": [{ "name": "web_fetch", "arguments": { "url": url } }],
                    "finalText": FINAL_TEXT,
                })
            })
            .collect(),
    );

    let native_overlay = generate_web_overlay(
        temp.path(),
        false,
        false,
        &server.url("/ok"),
        "web-proj-native.patch.yml",
    )?;
    rewrite_mock_rules(&native_overlay, &rules)?;
    let native_home = temp.path().join("proj-native-home");
    std::fs::create_dir(&native_home)?;
    let (native_interop, native_worker) = start_native_web(
        &temp.path().join("proj-native-interop"),
        web_spec(
            &node,
            &dsh_root,
            &native_overlay,
            &native_home,
            &work,
            &temp.path().join("proj-native-requests.jsonl"),
        ),
    )
    .await?;
    let mut native_errors = Vec::new();
    for (index, (tag, _url, code)) in cases.iter().enumerate() {
        let turn = run_agent(
            &native_worker,
            run_payload(
                &format!("web-proj-native-{index}"),
                &format!("{tag}: run"),
                &work,
                false,
            ),
        )
        .await?;
        let results: Vec<_> = events_of_kind(turn["events"].as_array().unwrap(), "tool/result")
            .into_iter()
            .collect();
        assert_eq!(results.len(), 1, "{turn}");
        assert_eq!(results[0]["data"]["message"]["isError"], true, "{turn}");
        assert_eq!(
            results[0]["data"]["error"],
            json!({ "name": "WebError", "code": code }),
            "native tool-web lost WebError identity: {turn}"
        );
        native_errors.push(tool_result_errors(&turn).pop().unwrap());
    }
    dispose_agents(&native_worker).await?;
    native_interop.shutdown().await?;

    let split_overlay = generate_web_overlay(
        temp.path(),
        true,
        false,
        &server.url("/ok"),
        "web-proj-split.patch.yml",
    )?;
    rewrite_mock_rules(&split_overlay, &rules)?;
    let split_home = temp.path().join("proj-split-home");
    std::fs::create_dir(&split_home)?;
    let host = DshHost::start_component(
        &temp.path().join("proj-split-interop"),
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        web_spec(
            &node,
            &dsh_root,
            &split_overlay,
            &split_home,
            &work,
            &temp.path().join("proj-split-requests.jsonl"),
        ),
        SplitComponent::WebFetchHttp,
    )
    .await?;
    for (index, (tag, _url, _code)) in cases.iter().enumerate() {
        let turn = run_agent(
            &host.provider_handle().await,
            run_payload(
                &format!("web-proj-split-{index}"),
                &format!("{tag}: run"),
                &work,
                false,
            ),
        )
        .await?;
        assert_eq!(
            tool_result_errors(&turn),
            vec![native_errors[index].clone()],
            "split tool-web error projection diverged: {turn}"
        );
    }

    dispose_agents(&host.provider_handle().await).await?;
    host.unmount_plugin().await?;
    assert_eq!(
        wait_native_registrations(&host, 0).await?["nativeRegistrations"],
        0
    );
    let plugin_pid = host.plugin_worker().pid;
    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin_pid));
    server.shutdown().await?;
    Ok(())
}

/// Opt-in live API evidence; ordinary offline runs never require a key and the
/// real overlay never mounts mock-llm.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the real DeepSeek API and requires DEEPSEEK_API_KEY"]
async fn real_deepseek_web_native_and_split_fetch() -> TestResult<()> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")?;
    assert!(!api_key.is_empty());
    let node = node_24();
    let dsh_root = default_dsh_root();
    let marker = format!("AIOS_WEB_REAL_FETCH_MARKER_{}", std::process::id());
    let server = LocalHttpServer::start(&marker).await?;
    let ok_url = server.url("/ok");
    let prompt = format!(
        "Use the web_fetch tool exactly once to fetch this exact URL: {ok_url}. Do not use any other tool. After receiving the fetch result, reply exactly {REAL_FINAL_TEXT}."
    );
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let unused_requests = temp.path().join("unused-real-requests.jsonl");

    let native_home = temp.path().join("native-home");
    std::fs::create_dir(&native_home)?;
    let native_overlay = generate_web_overlay(
        temp.path(),
        false,
        true,
        &ok_url,
        "web-real-fetch-native.patch.yml",
    )?;
    assert!(
        !std::fs::read_to_string(&native_overlay)?.contains("mock-llm"),
        "real native overlay must not mount mock-llm"
    );
    let mut native_spec = web_spec(
        &node,
        &dsh_root,
        &native_overlay,
        &native_home,
        &work,
        &unused_requests,
    );
    native_spec
        .env
        .insert("DEEPSEEK_API_KEY".into(), api_key.clone());
    let native_root = temp.path().join("native-interop");
    let (native_interop, native_worker) = start_native_web(&native_root, native_spec).await?;
    let native_pid = native_worker.pid();
    let native = run_agent(
        &native_worker,
        run_payload("web-real-native-fetch", &prompt, &work, true),
    )
    .await?;
    assert_fetch_turn(&native, &marker, REAL_FINAL_TEXT);
    let native_disposed = dispose_agents(&native_worker).await?;
    assert_eq!(
        native_disposed["disposed"],
        json!(["web-real-native-fetch"])
    );
    native_interop.shutdown().await?;
    assert!(!process_alive(native_pid));
    assert!(!native_root.join(native_worker.id()).exists());

    let split_home = temp.path().join("split-home");
    std::fs::create_dir(&split_home)?;
    let split_overlay = generate_web_overlay(
        temp.path(),
        true,
        true,
        &ok_url,
        "web-real-fetch-split.patch.yml",
    )?;
    assert!(
        !std::fs::read_to_string(&split_overlay)?.contains("mock-llm"),
        "real split overlay must not mount mock-llm"
    );
    let mut provider = web_spec(
        &node,
        &dsh_root,
        &split_overlay,
        &split_home,
        &work,
        &unused_requests,
    );
    provider.env.insert("DEEPSEEK_API_KEY".into(), api_key);
    let split_root = temp.path().join("split-interop");
    let host = DshHost::start_component(
        &split_root,
        plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
        provider,
        SplitComponent::WebFetchHttp,
    )
    .await?;
    let plugin = host.plugin_worker();
    let before = host.provider_worker().await;
    assert_split_mount(&host.describe_plugin().await?);
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 1);

    let first = run_agent(
        &host.provider_handle().await,
        run_payload("web-real-split-fetch", &prompt, &work, true),
    )
    .await?;
    assert_fetch_turn(&first, &marker, REAL_FINAL_TEXT);

    host.stop_provider().await?;
    assert!(host.plugin_worker().healthy);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    assert!(!process_alive(before.pid));
    wait_fiber_state(&host, 0).await?;
    let restarted = host.restart_provider().await?;
    assert_eq!(restarted.epoch, before.epoch + 1);
    assert_ne!(restarted.pid, before.pid);
    assert_eq!(host.plugin_worker().pid, plugin.pid);
    assert_eq!(host.plugin_worker().epoch, plugin.epoch);
    wait_fiber_state(&host, 2).await?;
    assert_eq!(
        wait_native_registrations(&host, 1).await?["nativeRegistrations"],
        1
    );
    let second = run_agent(
        &host.provider_handle().await,
        run_payload("web-real-split-fetch-restarted", &prompt, &work, true),
    )
    .await?;
    assert_fetch_turn(&second, &marker, REAL_FINAL_TEXT);
    assert_eq!(host.describe_provider().await?["nativeRegistrations"], 1);

    host.unmount_plugin().await?;
    assert_eq!(
        wait_native_registrations(&host, 0).await?["nativeRegistrations"],
        0
    );
    let disposed = dispose_agents(&host.provider_handle().await).await?;
    assert_eq!(
        disposed["disposed"],
        json!(["web-real-split-fetch-restarted"])
    );

    host.stop_provider().await?;
    host.shutdown().await?;
    assert!(!process_alive(plugin.pid));
    assert!(!process_alive(before.pid));
    assert!(!process_alive(restarted.pid));
    assert!(!split_root.join(&plugin.id).exists());
    assert!(!split_root.join(&restarted.id).exists());
    server.shutdown().await?;
    Ok(())
}

/// Tool-web cancel projection on pinned DSH stays a classified WebError
/// (`WEB_ABORTED`) because WebError is a HarnessError; dsh-tools' TOOL_ABORTED
/// (`ABORTED`) normalization applies only to unclassified cancellations. Keep
/// this separate from direct provider `WEB_FETCH_TIMEOUT` assertions.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_web_tool_cancel_projection_and_real_disconnect() -> TestResult<()> {
    let node = node_24();
    let dsh_root = default_dsh_root();
    let server = LocalHttpServer::start("AIOS_TOOL_CANCEL_MARKER").await?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("work");
    std::fs::create_dir(&work)?;
    let tag = "WEB_CANCEL_HOLD";
    let rules = json!([{
        "when": tag,
        "calls": [{ "name": "web_fetch", "arguments": { "url": server.url("/hold") } }],
        "finalText": FINAL_TEXT,
    }]);
    for split in [false, true] {
        let overlay = generate_web_overlay(
            temp.path(),
            split,
            false,
            &server.url("/ok"),
            &format!("tool-cancel-{split}.patch.yml"),
        )?;
        rewrite_mock_rules(&overlay, &rules)?;
        let home = temp.path().join(format!("cancel-home-{split}"));
        std::fs::create_dir(&home)?;
        let spec = web_spec(
            &node,
            &dsh_root,
            &overlay,
            &home,
            &work,
            &temp.path().join(format!("cancel-requests-{split}.jsonl")),
        );
        let (interop, worker, host) = if split {
            let host = DshHost::start_component(
                &temp.path().join("cancel-split-interop"),
                plugin_worker_spec(&node, &manifest_path("node/worker.mjs"), &work, &dsh_root),
                spec,
                SplitComponent::WebFetchHttp,
            )
            .await?;
            (None, host.provider_handle().await, Some(host))
        } else {
            let (interop, worker) =
                start_native_web(&temp.path().join("cancel-native-interop"), spec).await?;
            (Some(interop), worker, None)
        };
        let session = format!("web-tool-cancel-{split}");
        let hold_before = server.path_count("/hold");
        let disconnects_before = server.hold_disconnects();
        let run_worker = worker.clone();
        let run_work = work.clone();
        let sid = session.clone();
        let mut handle = tokio::spawn(async move {
            run_agent(
                &run_worker,
                run_payload(&sid, &format!("{tag}: run"), &run_work, false),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(15), async {
            while server.path_count("/hold") <= hold_before {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| "tool-web cancel probe never reached /hold")?;
        let cancel: Value = worker
            .call(
                WEB_AGENT_TEST_CONTRACT,
                "1",
                "cancel",
                json!({ "sessionId": session }),
                CallOptions {
                    timeout: Some(Duration::from_secs(10)),
                    parent_request_id: None,
                },
            )
            .await?;
        assert_eq!(cancel["cancelled"], true);
        let turn = tokio::time::timeout(Duration::from_secs(20), &mut handle)
            .await
            .map_err(|_| "cancelled tool-web turn did not settle")???;
        assert_eq!(
            tool_result_errors(&turn),
            vec![json!({ "name": "WebError", "code": "WEB_ABORTED" })],
            "split={split}: {turn}"
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while server.hold_disconnects() <= disconnects_before {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| "tool-web cancel did not disconnect /hold socket")?;

        if let Some(host) = host {
            dispose_agents(&host.provider_handle().await).await?;
            host.unmount_plugin().await?;
            assert_eq!(
                wait_native_registrations(&host, 0).await?["nativeRegistrations"],
                0
            );
            let plugin_pid = host.plugin_worker().pid;
            host.stop_provider().await?;
            host.shutdown().await?;
            assert!(!process_alive(plugin_pid));
        } else {
            dispose_agents(&worker).await?;
            let pid = worker.pid();
            interop.expect("native interop").shutdown().await?;
            assert!(!process_alive(pid));
        }
    }
    server.shutdown().await?;
    Ok(())
}
