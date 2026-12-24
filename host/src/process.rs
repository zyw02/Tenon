//! CLI options, the process-local executor, signals and standard output.
use crate::console;
use plugin_host::{Host, HostStatus, PluginSource, Result};
use serde_json::{Value, json};
use std::{ffi::OsString, io::Write};
use tokio::signal::unix::{SignalKind, signal};

const USAGE: &str = "plugin-host [--serve [PLUGIN_DIR [--profile NAME]]]\n\
                     plugin-host --console PLUGIN_DIR [--profile NAME]";

enum Mode {
    Serve(Option<PluginSource>),
    Console(PluginSource),
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Option<Mode>> {
    let first = args.next();
    let (interactive, directory) = match first.as_ref().and_then(|arg| arg.to_str()) {
        Some("--help" | "-h") if args.next().is_none() => return Ok(None),
        Some("--serve") => (false, args.next()),
        Some("--console") => (true, args.next()),
        Some(flag) if flag.starts_with('-') => return Err(USAGE.into()),
        // Existing console clients pass the approval directory positionally.
        _ => (first.is_some(), first),
    };
    let Some(directory) = directory else {
        if interactive {
            return Err(USAGE.into());
        }
        return Ok(Some(Mode::Serve(None)));
    };
    if directory.is_empty() || directory.to_string_lossy().starts_with('-') {
        return Err(USAGE.into());
    }
    let profile = match args.next() {
        None => if interactive { "lab" } else { "default" }.to_owned(),
        Some(flag) if flag == "--profile" => args
            .next()
            .and_then(|s| s.into_string().ok())
            .ok_or("invalid profile name")?,
        _ => return Err(USAGE.into()),
    };
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    // SAFETY: the local operator supplies a directory and approvals under
    // the trusted-code contract documented for the CLI. Never accept a path
    // supplied by a remote caller or an untrusted guest.
    let source = unsafe { PluginSource::trusted(directory, &profile)? };
    Ok(Some(if interactive {
        Mode::Console(source)
    } else {
        Mode::Serve(Some(source))
    }))
}

pub(crate) fn run() -> Result<()> {
    let Some(mode) = parse(std::env::args_os().skip(1))? else {
        println!("{USAGE}");
        return Ok(());
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(serve(mode))
}

pub(crate) fn send(data: Value) -> Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{data}")?;
    out.flush()?;
    Ok(())
}

fn summary(state: &str, status: HostStatus) -> Value {
    json!({"state": state, "pid": std::process::id(), "selected": status.selected,
           "loaded": status.loaded, "unmapped": status.unmapped})
}

async fn serve(mode: Mode) -> Result<()> {
    // Install listeners before activation so a stop during startup cannot
    // interrupt a partially published assembly.
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let stop = async {
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
    };
    let (source, interactive) = match mode {
        Mode::Serve(source) => (source, false),
        Mode::Console(source) => (Some(source), true),
    };
    let mut host = Host::start(source).await?;
    let outcome = if interactive {
        console::serve(&mut host, stop).await
    } else {
        // No stdin reader in supervised operation, even with redirected stdin.
        let ready = send(summary("started", host.status()));
        if ready.is_ok() {
            stop.await;
        }
        ready
    };
    // Errors on the control channel must still withdraw all managed plugins.
    host.shutdown().await?;
    outcome?;
    if interactive {
        send(host.diagnostics()?)
    } else {
        send(summary("stopped", host.status()))
    }
}
