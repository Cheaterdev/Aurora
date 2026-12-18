//! The `aurora-worker` command line.

use std::path::PathBuf;
use std::process::ExitCode;

use aurora_worker::config::{self, Overrides};
use aurora_worker::log::{self, Log};
use aurora_worker::pair::{self, PairOptions};
use aurora_worker::run::{Ending, Options, Worker};
use aurora_worker::service;

const USAGE: &str = "\
aurora-worker: runs agents on this machine for an Aurora server.

Usage:
  aurora-worker pair <server address> <code> [--allow-http] [--name <name>] [--config <file>]
  aurora-worker run [--server <address> --key <key>] [--allow-http] [--config <file>]
  aurora-worker install [--config <file>]
  aurora-worker uninstall [--force] [--config <file>]
  aurora-worker status [--config <file>]
  aurora-worker --version

run      Polls the server and runs the agents' runs it hands to this worker,
         until stopped (Ctrl+C). Runs still going then end with it; the server
         marks them interrupted. The log is worker.log next to the worker file;
         the runs' folders, clones and working copies are there too unless the
         server's settings name another working folder.

pair     Pairs this machine with the server. Make the code on the server's
         Workers page (Add worker); it is valid for 10 minutes and works once.
         The address and the worker key are saved in the worker file, readable
         only by this account.

install  Windows: registers the Scheduled Task \"Aurora worker\", which runs
         `run` hidden whenever you sign in (as you, only while you are signed
         in, restarted after a failure), and starts it now. No administrator
         rights or password needed. Pair first.
uninstall
         Windows: asks the worker to cancel its runs and report them, waits
         for it (up to 2 minutes), then stops and removes the task. --force
         does not wait; runs still going become interrupted on the server.
status   Windows: whether the task is installed and running, whether the
         server answers, the worker's name, its runs and its tools.

Options:
  --allow-http     Permit a plain http:// address that is not this machine.
                   The worker key then crosses the network unencrypted.
  --server, --key  Use this address and worker key instead of the worker file
                   (also AURORA_WORKER_SERVER and AURORA_WORKER_KEY).
  --name <name>    The worker's name on the server (default: the machine name).
  --config <file>  The worker file (default: %LOCALAPPDATA%\\Aurora\\worker\\worker.toml
                   on Windows).
";

struct PairArgs {
    address: String,
    code: String,
    options: PairOptions,
    config: Option<PathBuf>,
}

fn parse_pair(args: &[String]) -> Result<PairArgs, String> {
    let mut positional = Vec::new();
    let mut options = PairOptions::default();
    let mut config = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--allow-http" => options.allow_http = true,
            "--name" => {
                options.name = Some(rest.next().ok_or("--name needs a value")?.clone());
            }
            "--config" => {
                config = Some(PathBuf::from(rest.next().ok_or("--config needs a value")?));
            }
            flag if flag.starts_with("--") => return Err(format!("unknown option {flag}")),
            _ => positional.push(arg.clone()),
        }
    }
    let [address, code] = <[String; 2]>::try_from(positional)
        .map_err(|_| "pair needs the server address and the code".to_string())?;
    Ok(PairArgs {
        address,
        code,
        options,
        config,
    })
}

fn run_pair(args: &[String]) -> Result<(), String> {
    let args = parse_pair(args)?;
    let file = match args.config {
        Some(file) => file,
        None => config::default_path()?,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("could not start: {err}"))?;
    let paired = runtime.block_on(pair::pair(&args.address, &args.code, &args.options, &file))?;
    println!(
        "Paired with {} as worker {:?} (id {}). The address and key are saved in {}.",
        paired.server,
        paired.worker_name,
        paired.worker_id,
        paired.file.display()
    );
    Ok(())
}

fn parse_run(args: &[String]) -> Result<(Overrides, Option<PathBuf>), String> {
    let mut overrides = Overrides::default();
    let mut config = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let mut value = |name: &str| {
            rest.next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match arg.as_str() {
            "--allow-http" => overrides.allow_http = true,
            "--server" => overrides.server = Some(value("--server")?),
            "--key" => overrides.key = Some(value("--key")?),
            "--config" => config = Some(PathBuf::from(value("--config")?)),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok((overrides, config))
}

fn run_worker(args: &[String]) -> Result<(), String> {
    let (overrides, file) = parse_run(args)?;
    let file = match file {
        Some(file) => file,
        None => config::default_path()?,
    };
    let folder = match file.parent().filter(|d| !d.as_os_str().is_empty()) {
        Some(dir) => dir.to_path_buf(),
        None => PathBuf::from("."),
    };
    let config = config::resolve(&overrides, &|name| std::env::var(name).ok(), &file)?;
    let log = Log::to_file(&folder.join(log::FILE_NAME), log::MAX_BYTES, true)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("could not start: {err}"))?;
    let mut options = Options::new(folder.clone());
    options.status_file = Some(folder.join(service::STATUS_FILE));
    let worker = Worker::new(config, options, log);
    runtime.block_on(worker.run_until(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => Ending::Leave,
            () = service::stop_requested(folder) => Ending::CancelRuns,
        }
    }))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("pair") => run_pair(&args[1..]),
        Some("run") => run_worker(&args[1..]),
        Some(command @ ("install" | "uninstall" | "status")) => {
            service::run_command(command, &args[1..])
        }
        Some("--version" | "-V") => {
            println!("aurora-worker {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some("--help" | "-h" | "help") => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        _ => {
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("aurora-worker: {err}");
            ExitCode::FAILURE
        }
    }
}
