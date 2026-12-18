//! A stand-in for a tool, for the tool-check tests. It is copied under the
//! tool's name; `<name>.mode` next to it says what to do:
//!
//! * `ok <text>`  print `<text>` and exit 0
//! * `quiet`      print nothing and exit 0
//! * `fail`       print `bad` on standard error and exit 3
//! * `hang`       wait two minutes; after three seconds write `<name>.alive`
//!
//! Every start appends its arguments, joined by spaces, as one line to
//! `<name>.calls`, so a test sees exactly what was started and how.

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

fn main() {
    let exe = std::env::current_exe().unwrap_or_default();
    let dir = exe.parent().map(PathBuf::from).unwrap_or_default();
    let name = exe
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Ok(mut calls) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("{name}.calls")))
    {
        let _ = writeln!(calls, "{}", args.join(" "));
    }
    let mode = std::fs::read_to_string(dir.join(format!("{name}.mode"))).unwrap_or_default();
    let mode = mode.trim();
    let (word, rest) = mode.split_once(' ').unwrap_or((mode, ""));
    match word {
        "ok" => println!("{rest}"),
        "quiet" => {}
        "fail" => {
            eprintln!("bad");
            std::process::exit(3);
        }
        "hang" => {
            std::thread::sleep(Duration::from_secs(3));
            let _ = std::fs::write(dir.join(format!("{name}.alive")), "yes");
            std::thread::sleep(Duration::from_secs(117));
        }
        _ => std::process::exit(9),
    }
}
