//! Unix: turns terminal echo off with `stty` and restores the saved settings.

use std::io;
use std::process::{Command, Stdio};

/// Echo is off while this lives. `new` fails when standard input is not a terminal.
pub struct EchoOff {
    saved: String,
}

fn stty(args: &[&str]) -> io::Result<String> {
    // Inherits standard input, which is the terminal `stty` should change.
    let output = Command::new("stty")
        .args(args)
        .stdin(Stdio::inherit())
        .stderr(Stdio::null())
        .output()?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        Err(io::Error::other("stty failed"))
    }
}

impl EchoOff {
    pub fn new() -> io::Result<EchoOff> {
        let saved = stty(&["-g"])?;
        stty(&["-echo"])?;
        Ok(EchoOff { saved })
    }
}

impl Drop for EchoOff {
    fn drop(&mut self) {
        let _ = stty(&[&self.saved]);
    }
}
