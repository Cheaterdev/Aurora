//! `aurora service install | uninstall`: run the server as a Windows service or
//! a systemd unit that comes back by itself after a crash or a reboot.
//!
//! What is installed is the command line given to `install` (server flags such
//! as `--db`, `--port`), with relative paths made absolute: a service does not
//! start in the folder it was installed from and does not see the installing
//! user's environment variables, so only flags are saved.
//!
//! The pure parts (parsing, quoting, the unit text) live here; the calls into
//! the operating system are in `windows.rs` / `other.rs`, chosen at build time.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};

use crate::config::{Command, Config, USAGE};

#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(not(windows), path = "other.rs")]
mod platform;

pub const DEFAULT_NAME: &str = "aurora";

/// Failures allowed in [`RESTART_WINDOW_SECS`] before the manager gives up
/// restarting, so a server that cannot start does not loop forever.
pub const RESTART_LIMIT: u32 = 5;
/// The window the limit counts in, and after which the count starts again.
pub const RESTART_WINDOW_SECS: u32 = 600;
/// Pause before each restart.
pub const RESTART_DELAY_SECS: u32 = 5;
/// What the manager waits for a stop before killing: the HTTP drain (10 s),
/// the shutdown hooks and the runner stopping its children.
pub const STOP_TIMEOUT_SECS: u32 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceCommand {
    Install(InstallConfig),
    Uninstall(UninstallConfig),
    /// Windows only, started by the service manager (never typed by hand).
    Run(RunConfig),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallConfig {
    pub name: String,
    /// Start it right away instead of at the next boot.
    pub now: bool,
    /// systemd only: the account the server runs as (`User=`).
    pub user: Option<String>,
    /// The flags the server is started with, as given (not yet absolute).
    pub server_args: Vec<String>,
    /// Those flags parsed, which also validates them at install time.
    pub config: Box<Config>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallConfig {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunConfig {
    pub name: String,
    pub config: Box<Config>,
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// `args` follow `aurora service`.
pub fn parse(
    args: impl IntoIterator<Item = String>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Command> {
    let mut args = args.into_iter();
    let action = match args.next().as_deref() {
        Some("--help" | "-h") => return Ok(Command::Help),
        Some(action @ ("install" | "uninstall" | "run")) => action.to_owned(),
        _ => bail!("`aurora service` needs install, uninstall or run\n\n{USAGE}"),
    };
    let mut name = DEFAULT_NAME.to_owned();
    let mut now = false;
    let mut user = None;
    let mut rest = Vec::new();
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag.to_owned(), Some(value.to_owned())),
            None => (arg.clone(), None),
        };
        match flag.as_str() {
            "--help" | "-h" => return Ok(Command::Help),
            "--name" => {
                name = inline
                    .or_else(|| args.next())
                    .context("--name needs a value")?;
            }
            "--now" if inline.is_none() && action == "install" => now = true,
            "--user" if action == "install" => {
                user = Some(
                    inline
                        .or_else(|| args.next())
                        .context("--user needs a value")?,
                );
            }
            _ if action == "uninstall" => {
                bail!("unknown argument {arg:?} for `aurora service uninstall`\n\n{USAGE}")
            }
            _ => {
                rest.push(arg);
                // A value given as a separate word travels with its flag.
                if inline.is_none()
                    && flag.starts_with("--")
                    && !matches!(flag.as_str(), "--allow-unsafe-location" | "--trust-proxy")
                    && let Some(value) = args.next()
                {
                    rest.push(value);
                }
            }
        }
    }
    if !valid_name(&name) {
        bail!("--name must be 1 to 64 letters, digits, '-', '_' or '.'");
    }
    if action == "uninstall" {
        return Ok(Command::Service(ServiceCommand::Uninstall(
            UninstallConfig { name },
        )));
    }
    let config = match Config::parse(rest.clone(), env)? {
        Command::Run(config) => Box::new(config),
        Command::Help => return Ok(Command::Help),
        _ => bail!("`aurora service {action}` takes the server's flags, not another command"),
    };
    Ok(Command::Service(if action == "run" {
        ServiceCommand::Run(RunConfig { name, config })
    } else {
        ServiceCommand::Install(InstallConfig {
            name,
            now,
            user,
            server_args: rest,
            config,
        })
    }))
}

const PATH_FLAGS: [&str; 5] = [
    "--db",
    "--backup-dir",
    "--tls-cert",
    "--tls-key",
    "--worker-program",
];

fn absolute(path: &str, cwd: &Path) -> String {
    cwd.join(path).to_string_lossy().into_owned()
}

/// The flags to store: path values made absolute against `cwd`, and `--db`
/// always present (the default `aurora.db` is relative too, and `AURORA_DB`
/// would be lost).
pub fn stored_server_args(args: &[String], config: &Config, cwd: &Path) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len() + 2);
    let mut args = args.iter();
    let mut has_db = false;
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (arg.as_str(), None),
        };
        if !PATH_FLAGS.contains(&flag) {
            out.push(arg.clone());
            continue;
        }
        has_db |= flag == "--db";
        out.push(flag.to_owned());
        match inline.map(str::to_owned).or_else(|| args.next().cloned()) {
            Some(value) => out.push(absolute(&value, cwd)),
            None => break,
        }
    }
    if !has_db {
        out.push("--db".into());
        out.push(absolute(&config.db_path.to_string_lossy(), cwd));
    }
    out
}

/// One argument as `CommandLineToArgvW` (and Rust's `std::env::args`) read it back.
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']) {
        return arg.to_owned();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            c => {
                out.push_str(&"\\".repeat(backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

/// The command the Windows service manager runs.
pub fn windows_command_line(exe: &Path, name: &str, server_args: &[String]) -> String {
    let mut parts = vec![
        quote_windows_arg(&exe.to_string_lossy()),
        "service".to_owned(),
        "run".to_owned(),
        "--name".to_owned(),
        quote_windows_arg(name),
    ];
    parts.extend(server_args.iter().map(|a| quote_windows_arg(a)));
    parts.join(" ")
}

/// One argument as a systemd `ExecStart=` word (double quotes, `\` and `"`
/// escaped, `%` doubled because unit files expand specifiers).
fn quote_systemd_arg(arg: &str) -> String {
    let mut out = String::from("\"");
    for c in arg.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The text of the systemd unit. It restarts after a crash or a failed exit
/// (`on-failure`, so `systemctl stop` stays stopped) and gives up after
/// [`RESTART_LIMIT`] starts in [`RESTART_WINDOW_SECS`]. Why it stopped is in
/// the journal (`journalctl -u <name>`): the server's own log goes there and
/// systemd adds the exit status or signal.
pub fn render_unit(
    name: &str,
    exe: &Path,
    server_args: &[String],
    working_dir: &Path,
    user: Option<&str>,
) -> String {
    let mut exec = vec![quote_systemd_arg(&exe.to_string_lossy())];
    exec.extend(server_args.iter().map(|a| quote_systemd_arg(a)));
    let mut unit = format!(
        "[Unit]\n\
         Description=Aurora issue tracker and agent runner ({name})\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         StartLimitIntervalSec={RESTART_WINDOW_SECS}\n\
         StartLimitBurst={RESTART_LIMIT}\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={}\n\
         WorkingDirectory={}\n\
         Restart=on-failure\n\
         RestartSec={RESTART_DELAY_SECS}\n\
         TimeoutStopSec={STOP_TIMEOUT_SECS}\n\
         KillMode=mixed\n",
        exec.join(" "),
        working_dir.display(),
    );
    if let Some(user) = user {
        unit.push_str(&format!("User={user}\n"));
    }
    unit.push_str("\n[Install]\nWantedBy=multi-user.target\n");
    unit
}

/// Entry point for `Command::Service`; prints the outcome of install and
/// uninstall, and runs the service dispatcher for `run`.
pub fn run_command(command: ServiceCommand) -> ExitCode {
    let result = match command {
        ServiceCommand::Install(install) => install_command(&install),
        ServiceCommand::Uninstall(uninstall) => platform::uninstall(&uninstall.name),
        ServiceCommand::Run(run) => return platform::run(run),
    };
    match result {
        Ok(message) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("aurora: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn install_command(install: &InstallConfig) -> Result<String> {
    let exe = std::env::current_exe().context("finding this program")?;
    let cwd = std::env::current_dir().context("finding the current folder")?;
    let args = stored_server_args(&install.server_args, &install.config, &cwd);
    platform::install(&Plan {
        install,
        exe,
        args,
        cwd,
    })
}

/// Everything an installer needs, resolved.
pub struct Plan<'a> {
    pub install: &'a InstallConfig,
    pub exe: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Command> {
        parse(args.iter().map(|s| s.to_string()), |_| None)
    }

    fn install(args: &[&str]) -> InstallConfig {
        match parse_args(args) {
            Ok(Command::Service(ServiceCommand::Install(i))) => i,
            _ => panic!("not an install"),
        }
    }

    #[test]
    fn install_splits_its_own_flags_from_the_servers() {
        let i = install(&[
            "install",
            "--name",
            "aurora2",
            "--now",
            "--user=svc",
            "--port",
            "9000",
            "--trust-proxy",
        ]);
        assert_eq!(i.name, "aurora2");
        assert!(i.now);
        assert_eq!(i.user.as_deref(), Some("svc"));
        assert_eq!(i.server_args, ["--port", "9000", "--trust-proxy"]);
        assert_eq!(i.config.port, 9000);
    }

    #[test]
    fn install_rejects_bad_server_flags_and_names() {
        assert!(parse_args(&["install", "--port", "nope"]).is_err());
        assert!(parse_args(&["install", "--bogus"]).is_err());
        assert!(parse_args(&["install", "check"]).is_err());
        assert!(parse_args(&["install", "--name", "a b"]).is_err());
        assert!(parse_args(&["uninstall", "--port", "1"]).is_err());
        assert!(parse_args(&["frobnicate"]).is_err());
    }

    #[test]
    fn uninstall_takes_a_name() {
        let Ok(Command::Service(ServiceCommand::Uninstall(u))) =
            parse_args(&["uninstall", "--name=x"])
        else {
            panic!("not an uninstall");
        };
        assert_eq!(u.name, "x");
    }

    #[test]
    fn stored_args_are_absolute_and_always_name_the_database() {
        let cwd = Path::new("/srv/aurora");
        let args: Vec<String> = ["--backup-dir=bk", "--port", "9000", "--tls-cert", "c.pem"]
            .map(String::from)
            .to_vec();
        let out = stored_server_args(&args, &Config::default(), cwd);
        let abs = |p: &str| cwd.join(p).to_string_lossy().into_owned();
        assert_eq!(
            out,
            [
                "--backup-dir".to_owned(),
                abs("bk"),
                "--port".into(),
                "9000".into(),
                "--tls-cert".into(),
                abs("c.pem"),
                "--db".into(),
                abs("aurora.db"),
            ]
        );
        let with_db = stored_server_args(&["--db".into(), "x.db".into()], &Config::default(), cwd);
        assert_eq!(with_db, ["--db".to_owned(), abs("x.db")]);
    }

    #[test]
    fn windows_arguments_round_trip_the_quoting_rules() {
        assert_eq!(quote_windows_arg("plain"), "plain");
        assert_eq!(quote_windows_arg(""), "\"\"");
        assert_eq!(quote_windows_arg("a b"), "\"a b\"");
        assert_eq!(quote_windows_arg("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_windows_arg("C:\\my dir\\"), "\"C:\\my dir\\\\\"");
        assert_eq!(
            windows_command_line(
                Path::new("C:\\Program Files\\aurora.exe"),
                "aurora",
                &["--db".into(), "D:\\data\\a.db".into()]
            ),
            "\"C:\\Program Files\\aurora.exe\" service run --name aurora --db D:\\data\\a.db"
        );
    }

    #[test]
    fn the_unit_restarts_on_failure_with_a_limit() {
        let unit = render_unit(
            "aurora",
            Path::new("/usr/local/bin/aurora"),
            &["--db".into(), "/var/lib/a b/aurora.db".into()],
            Path::new("/var/lib/a b"),
            Some("aurora"),
        );
        for line in [
            "ExecStart=\"/usr/local/bin/aurora\" \"--db\" \"/var/lib/a b/aurora.db\"",
            "Restart=on-failure",
            "RestartSec=5",
            "StartLimitIntervalSec=600",
            "StartLimitBurst=5",
            "TimeoutStopSec=60",
            "User=aurora",
            "WantedBy=multi-user.target",
        ] {
            assert!(unit.contains(line), "missing {line:?} in\n{unit}");
        }
        assert_eq!(quote_systemd_arg("50%$\"\\"), "\"50%%$$\\\"\\\\\"");
    }
}
