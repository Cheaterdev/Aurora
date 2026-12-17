//! `aurora-worker`: runs agents on this machine for an Aurora server.
//!
//! So far it only pairs ([`pair`]): it sends a one-time code from the server's
//! Workers page and keeps the server address and the worker key it gets back
//! in a file only the current user can read ([`config`]). The key reaches
//! only the server's worker routes, and it is never handed to an agent: the
//! agent's environment drops every `AURORA_*` variable
//! (`aurora_exec::spawn::passes_to_agent`).

pub mod address;
mod client;
pub mod config;
pub mod pair;
#[cfg_attr(windows, path = "platform/windows.rs")]
#[cfg_attr(not(windows), path = "platform/other.rs")]
pub mod platform;
