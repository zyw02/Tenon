//! CLI options, the process-local executor, signals and standard output.
use crate::{console, control};
use plugin_host::{HostStartup, HostStatus, PluginSource, Result};
use serde_json::{Value, json};
use std::{ffi::OsString, io::Write};
use tokio::signal::unix::{SignalKind, signal};

const USAGE: &str = concat!("see ", env!("CARGO_BIN_NAME"), " --help");

pub(crate) enum Mode {
    Serve(Option<PluginSource>),
    Console(PluginSource),
    Managed(PluginSource, control::Endpoint),
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Mode> {
    let first = args.next();
    let (interactive, directory) = match first.as_ref().and_then(|arg| arg.to_str()) {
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
        return Ok(Mode::Serve(None));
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
    Ok(if interactive {
        Mode::Console(source)
    } else {
        Mode::Serve(Some(source))
    })
}

pub(crate) fn run() -> Result<()> {
    parse(std::env::args_os().skip(1))?.run()
}

impl Mode {
    pub(crate) fn from_profile(
        directory: &std::path::Path,
        profile: &str,
        interactive: bool,
    ) -> Result<Self> {
        // SAFETY: both commands use the trusted installation and reviewed approvals
        // selected locally by the operator. The control client cannot set a path.
        let source = unsafe { PluginSource::trusted(directory, profile)? };
        Ok(if interactive {
            Mode::Console(source)
        } else {
            Mode::Managed(source, control::Endpoint::bind(directory, profile)?)
        })
    }

    pub(crate) fn run(self) -> Result<()> {
        self.run_with(|| Ok(()))
    }

    pub(crate) fn run_with(self, start: impl FnOnce() -> Result<()>) -> Result<()> {
        let (source, interactive, endpoint) = match self {
            Mode::Serve(source) => (source, false, None),
            Mode::Console(source) => (Some(source), true, None),
            Mode::Managed(source, endpoint) => (Some(source), false, Some(endpoint)),
        };
        let startup = HostStartup::read(source)?;
        // Synchronous event results can nest calls back into this process.
        // Only a networked Profile needs workers that can keep polling I/O.
        #[cfg(feature = "bridge")]
        let mut runtime = if startup.uses_bridge() {
            let mut builder = tokio::runtime::Builder::new_multi_thread();
            builder.worker_threads(2);
            builder
        } else {
            tokio::runtime::Builder::new_current_thread()
        };
        #[cfg(not(feature = "bridge"))]
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        runtime
            .enable_all()
            .build()?
            .block_on(serve(startup, interactive, endpoint, start))
    }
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

async fn serve(
    startup: HostStartup,
    interactive: bool,
    mut endpoint: Option<control::Endpoint>,
    start: impl FnOnce() -> Result<()>,
) -> Result<()> {
    // Install listeners before activation so a stop during startup cannot
    // interrupt a partially published assembly.
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    // The dev session can receive SIGINT as soon as it announces its directory.
    start()?;
    let stop = async {
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
    };
    let mut host = startup.start().await?;
    let outcome = if interactive {
        console::serve(&mut host, stop).await
    } else {
        // No stdin reader in supervised operation, even with redirected stdin.
        let ready = send(summary("started", host.status()));
        match (ready, endpoint.as_mut()) {
            (Err(e), _) => Err(e),
            (Ok(()), Some(endpoint)) => endpoint.serve(&mut host, stop).await,
            (Ok(()), None) => {
                stop.await;
                Ok(())
            }
        }
    };
    // Errors on the control channel must still withdraw all managed plugins.
    let shutdown = host.shutdown().await;
    if let Some(endpoint) = endpoint {
        endpoint.finish(&shutdown, summary("stopped", host.status()))?;
    }
    shutdown?;
    outcome?;
    if interactive {
        send(host.diagnostics()?)
    } else {
        send(summary("stopped", host.status()))
    }
}
