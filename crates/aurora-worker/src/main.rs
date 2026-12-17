//! The `aurora-worker` command line.

use std::path::PathBuf;
use std::process::ExitCode;

use aurora_worker::config;
use aurora_worker::pair::{self, PairOptions};

const USAGE: &str = "\
aurora-worker: runs agents on this machine for an Aurora server.

Usage:
  aurora-worker pair <server address> <code> [--allow-http] [--name <name>] [--config <file>]
  aurora-worker --version

pair     Pairs this machine with the server. Make the code on the server's
         Workers page (Add worker); it is valid for 10 minutes and works once.
         The address and the worker key are saved in the worker file, readable
         only by this account.

Options:
  --allow-http     Permit a plain http:// address that is not this machine.
                   The worker key then crosses the network unencrypted.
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

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("pair") => run_pair(&args[1..]),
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
