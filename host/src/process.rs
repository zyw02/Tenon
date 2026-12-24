//! Process setup and shutdown. Plugin selection belongs to the profile.
use crate::runtime::{
    Runtime, console,
    profile::{DEFAULT_PROFILE, Source, safe_name},
};
use plugin_sdk::Result;
use serde_json::Value;
use std::{ffi::OsString, fs, io::Write};
use tokio::signal::unix::{SignalKind, signal};

const USAGE: &str = "plugin-host [--serve [PLUGIN_DIR [--profile NAME]]]\n\
                     plugin-host --console PLUGIN_DIR [--profile NAME]";

enum Mode {
    Serve(Option<Source>),
    Console(Source),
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
        None => if interactive {
            DEFAULT_PROFILE
        } else {
            "default"
        }
        .to_owned(),
        Some(flag) if flag == "--profile" => args
            .next()
            .and_then(|s| s.into_string().ok())
            .filter(|s| safe_name(s))
            .ok_or("invalid profile name")?,
        _ => return Err(USAGE.into()),
    };
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    let directory = fs::canonicalize(directory)?;
    if !directory.is_dir() {
        return Err("expected a trusted plugin directory".into());
    }
    let source = Source { directory, profile };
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
    let source = match &mode {
        Mode::Serve(source) => source.as_ref(),
        Mode::Console(source) => Some(source),
    };
    let mut runtime = Runtime::start(source).await?;
    let outcome = match &mode {
        Mode::Serve(_) => {
            // No stdin reader in supervised operation, even with redirected stdin.
            let ready = send(runtime.summary("started"));
            if ready.is_ok() {
                stop.await;
            }
            ready
        }
        Mode::Console(source) => console::serve(&mut runtime, source, stop).await,
    };
    // Errors on the control channel must still withdraw all managed plugins.
    runtime.shutdown().await?;
    outcome?;
    match mode {
        Mode::Serve(_) => send(runtime.summary("stopped")),
        Mode::Console(_) => send(runtime.status()?),
    }
}
