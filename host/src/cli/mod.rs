//! One executable for source builds, offline admission and the running host.
//! The library API stays independent of the name of this program.
mod cargo;
mod compiler;
mod dev;
pub(crate) mod files;
mod manifest;
mod package;
mod scaffold;

use crate::{control, process};
use plugin_host::{PluginSource, Result};
use std::{
    env, fs,
    path::{Path, PathBuf},
};

const BIN: &str = env!("CARGO_BIN_NAME");

fn usage() {
    println!(
        r#"{BIN} <command> [options]

Build in a trusted source workspace
  new NAME                               create a Cargo plugin in plugins/NAME
  dev NAME [--src FILE] [--config JSON] ...  watch and reload trusted plugins in one private host
                                            e.g. {BIN} dev reader memory
  prepare [--examples]                   create the runtime and SDK in target/{BIN}
  rebuild-host                           replace the executable only if the ABI matches
  sdk-id                                 print the local SDK compatibility ID
  build NAME [--src FILE] [--dist DIR]   compile a Rust file or Cargo.toml into dist/NAME
  build NAME --standard [--dist DIR]     build the plugin shipped in the prepared kit

Configure and install
  profile NAME [--file FILE]             show or import a profile for future loads
  check NAME --sha256 HASH [--dist DIR]  verify a reviewed package without loading it
  install NAME --sha256 HASH [--shared]  verify and install, optionally from --dist DIR

Run
  serve                                  run in the foreground with local control
  console                                run with commands on stdin
  status | services | manifest NAME      inspect the running process
  load NAME | remove ID                  activate, replace or withdraw a plugin
  retire POOL INSTANCE                   seal one handoff-enabled export and report bindings
  call SERVICE METHOD JSON               invoke a service
  stop                                   shut down the running process

Use --profile NAME to select a profile (default: default).
Use --plugins DIR to select a trusted plugin directory.
For status, services, manifest, load, remove, call or stop, use --dev alone
to target the only dev session started here with this SDK ({BIN} status --dev).
Set PLUGIN_SDK_HOME to override the runtime directory.
Install only audited local code. --shared requires additional review.
With no arguments, start empty and wait for SIGINT or SIGTERM."#
    );
}

struct Args(Vec<String>);
impl Args {
    fn take(&mut self, key: &str) -> bool {
        if let Some(i) = self.0.iter().position(|s| s == key) {
            self.0.remove(i);
            true
        } else {
            false
        }
    }
    fn option(&mut self, key: &str) -> Result<Option<String>> {
        let Some(i) = self.0.iter().position(|s| s == key) else {
            return Ok(None);
        };
        if !self
            .0
            .get(i + 1)
            .is_some_and(|v| !v.is_empty() && !v.starts_with("--"))
        {
            return Err(format!("missing value for {key}").into());
        }
        self.0.remove(i);
        Ok(Some(self.0.remove(i)))
    }
    fn count(&self, n: usize) -> Result<()> {
        if self.0.len() != n || self.0.iter().any(|s| s.is_empty() || s.starts_with("--")) {
            return Err(format!("invalid arguments, see {BIN} --help").into());
        }
        Ok(())
    }
    fn name(&self) -> Result<&str> {
        self.count(1)?;
        package::artifact(&self.0[0])?;
        Ok(&self.0[0])
    }
}

fn home(preparing: bool) -> Result<PathBuf> {
    if let Some(path) = env::var_os("PLUGIN_SDK_HOME").filter(|s| !s.is_empty()) {
        return Ok(std::path::absolute(path)?);
    }
    let exe = env::current_exe()?;
    let dir = exe.parent().ok_or("missing executable directory")?;
    if !preparing && dir.join("compiler.json").is_file() {
        return Ok(dir.to_owned());
    }
    Ok(env::current_dir()?.join("target").join(BIN))
}

fn profile(directory: &Path, name: &str, file: Option<String>) -> Result<()> {
    let path = directory.join("profiles").join(name);
    if let Some(src) = file {
        let data = manifest::read(Path::new(&src))?;
        let stage = files::Stage::new(directory)?;
        let draft = stage.0.join("profiles").join(name);
        fs::create_dir_all(&draft)?;
        let source = draft.join("profile.json");
        files::write_json(&source, &data)?;
        PluginSource::check_profile(&stage.0, name)?;
        let _guard = files::lock(directory)?;
        fs::create_dir_all(&path)?;
        fs::rename(source, path.join("profile.json"))?;
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&manifest::read(&path.join("profile.json"))?)?
    );
    Ok(())
}

fn ready_kit(home: &Path) -> Result<fs::File> {
    // Keep prepare from exchanging the SDK between reading compiler.json
    // and building, checking or publishing a package.
    let kit = files::lock_shared(home)?;
    files::check_directory(&kit, home)?;
    // Never exec a binary discovered by walking an arbitrary current directory.
    // The operator explicitly chooses a prepared runtime on PATH or by path.
    let program = home.join(BIN);
    if !program.is_file() || env::current_exe()?.canonicalize()? != program.canonicalize()? {
        return Err(format!(
            "run the prepared executable {} for this SDK",
            program.display()
        )
        .into());
    }
    Ok(kit)
}

pub(crate) fn run() -> Result<()> {
    compiler::rustc_wrapper()?;
    let mut argv = env::args_os().skip(1);
    let Some(first) = argv.next() else {
        return process::run();
    };
    if first == "--serve"
        || first == "--console"
        || Path::new(&first).is_absolute()
        || first.to_string_lossy().contains('/')
    {
        return process::run();
    }
    if first == "__describe-local-build" {
        let file = argv.next().ok_or("missing local build")?;
        if argv.next().is_some() || !Path::new(&file).is_absolute() {
            return Err("expected an absolute local build path".into());
        }
        // SAFETY: this private worker runs only for a trusted local source build.
        // No check, install, profile or live control operation invokes it.
        unsafe {
            dylib_loader::describe_local_build(Path::new(&file))?;
        }
        return Ok(());
    }
    let command = first.into_string().map_err(|_| "invalid command")?;
    let mut args = Args(
        argv.map(|s| s.into_string().map_err(|_| "expected UTF-8 arguments"))
            .collect::<std::result::Result<_, _>>()?,
    );
    if matches!(command.as_str(), "help" | "-h" | "--help")
        || matches!(args.0.as_slice(),[s] if s=="--help"||s=="-h")
    {
        usage();
        if matches!(command.as_str(), "manifest" | "services") {
            println!(
                "\nIn apply, ctx.get(\"name\") sees only bindings selected for startup.\n\
                 Use ctx.get(Service)? for a known contract. Look up dynamic names\n\
                 inside a service method or event listener, subject to discovery grants."
            );
        }
        return Ok(());
    }
    if matches!(command.as_str(), "-V" | "--version" | "version") {
        args.count(0)?;
        println!("{BIN} {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let home = home(command == "prepare")?;
    match command.as_str() {
        "new" => return scaffold::create(args.name()?),
        "prepare" => {
            let examples = args.take("--examples");
            if !examples {
                args.take("--minimal");
            }
            args.count(0)?;
            return compiler::prepare(&home, examples);
        }
        "rebuild-host" => {
            args.count(0)?;
            return compiler::rebuild(&home);
        }
        "sdk-id" => {
            args.count(0)?;
            println!("{}", compiler::id(&home)?);
            return Ok(());
        }
        "dev" => return dev::run(&home, args.0),
        "build" => {
            let src = args.option("--src")?.map(PathBuf::from);
            let standard = args.take("--standard");
            let dist = args.option("--dist")?.unwrap_or_else(|| "dist".into());
            let name = args.name()?;
            let _kit = ready_kit(&home)?;
            let source = match (standard, src) {
                (true, Some(_)) => return Err("--standard cannot be combined with --src".into()),
                (true, None) => package::standard(&home, name)?,
                (false, Some(src)) => src,
                (false, None) => package::source(name)?,
            };
            return package::build(&home, name, &source, Path::new(&dist));
        }
        _ => (),
    }
    let directory = args.option("--plugins")?.map(PathBuf::from);
    let explicit_directory = directory.is_some();
    let directory = directory.unwrap_or_else(|| home.join("plugins"));
    if command == "profile" {
        let file = args.option("--file")?;
        args.count(1)?;
        if !PluginSource::valid_profile(&args.0[0]) {
            return Err("invalid profile name".into());
        }
        return profile(&directory, &args.0[0], file);
    }
    let selected = args.option("--profile")?;
    let explicit_profile = selected.is_some();
    let selected = selected.unwrap_or_else(|| "default".into());
    if !PluginSource::valid_profile(&selected) {
        return Err("invalid profile name".into());
    }
    match command.as_str() {
        "check" | "install" => {
            let dist = args.option("--dist")?.unwrap_or_else(|| "dist".into());
            let sha = args
                .option("--sha256")?
                .ok_or("provide a reviewed digest with --sha256 HASH")?;
            let shared = command == "install" && args.take("--shared");
            let name = args.name()?;
            let _kit = ready_kit(&home)?;
            let install = command == "install";
            let id = package::Admission {
                home: &home,
                dest: &directory,
                profile: &selected,
                dist: Path::new(&dist),
                sha: &sha,
                shared,
            }
            .verify(name, install)?;
            let action = if install { "installed" } else { "verified" };
            println!("{action} {name} (id: {id}, profile: {selected})");
            Ok(())
        }
        "serve" | "console" => {
            args.count(0)?;
            let _kit = ready_kit(&home)?;
            process::Mode::from_profile(&directory, &selected, command == "console")?.run()
        }
        "status" | "services" | "stop" | "manifest" | "load" | "remove" | "call" | "retire" => {
            let dev = args.take("--dev");
            if dev && (explicit_directory || explicit_profile) {
                return Err("--dev cannot be combined with --plugins or --profile".into());
            }
            let n = match command.as_str() {
                "load" | "manifest" | "remove" => 1,
                "retire" => 2,
                "call" => 3,
                _ => 0,
            };
            args.count(n)?;
            if matches!(command.as_str(), "load" | "manifest") {
                package::artifact(&args.0[0])?;
            }
            let mut line = command;
            if n == 3 {
                let payload: serde_json::Value = serde_json::from_str(&args.0[2])?;
                args.0[2] = serde_json::to_string(&payload)?;
            }
            for (i, field) in args.0.iter().enumerate() {
                if i < 2 && field.contains(char::is_whitespace) {
                    return Err("invalid identifier".into());
                }
                line.push(' ');
                line.push_str(field);
            }
            let directory = if dev {
                dev::directory(&home)?
            } else {
                directory
            };
            control::request(&directory, &selected, &line)
        }
        _ if Path::new(&command).is_dir() && args.0.is_empty() => process::run(),
        _ => Err(format!("unknown command {command}, see {BIN} --help").into()),
    }
}
