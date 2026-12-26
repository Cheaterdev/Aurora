//! `aurora-worker`: runs agents on this machine for an Aurora server.
//!
//! So far it pairs ([`pair`]): it sends a one-time code from the server's
//! Workers page and keeps the server address and the worker key it gets back
//! in a file only the current user can read ([`config`]). The key reaches
//! only the server's worker routes, and it is never handed to an agent: the
//! agent's environment drops every `AURORA_*` variable
//! (`aurora_exec::spawn::passes_to_agent`). Then it runs ([`run`]): it polls
//! the server, runs the runs it claims with their working copies
//! ([`copies`]), streams their output back ([`output`]) and reports how they
//! ended, logging to `worker.log` ([`log`]). It checks which tools the
//! machine has with version checks only and reports them ([`tools`]). On
//! Windows it installs itself as a Scheduled Task that starts it at the
//! owner's sign-in ([`service`]), and `setup` does all of the set-up in one
//! command ([`service::setup`]).

pub mod address;
mod base;
mod client;
pub mod config;
pub mod copies;
mod folders;
mod job;
pub mod log;
pub mod output;
pub mod pair;
#[cfg_attr(windows, path = "platform/windows.rs")]
#[cfg_attr(not(windows), path = "platform/other.rs")]
pub mod platform;
pub mod run;
pub mod service;
pub mod tools;
