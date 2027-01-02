//! `attach_artifact`: an agent hands a file of its run to the run's own card.
//!
//! The run is the one the calling key was made for, found by the server
//! ([`with_run`]); the tool has no argument that names a run, a card or a
//! source revision, so none of them can be forged. A path is read only from
//! inside the run's working copy on this server; `content_base64` is the way
//! for a run on another machine.

use std::future::Future;
use std::io::Read;
use std::path::Path;

use aurora_exec::git::Git;
use aurora_store::Store;
use aurora_store::artifact_retention;
use aurora_store::artifacts::{self, Attach, AttachRun};
use aurora_store::auth::Principal;
use aurora_store::now_millis;
use serde_json::json;

use super::{Args, Outcome, RequestKey, describe, made, write_tool};

tokio::task_local! {
    static CURRENT_RUN: AttachRun;
}

/// Runs `call` knowing which run the caller's key belongs to, if any.
pub(crate) async fn with_run<F: Future>(run: Option<AttachRun>, call: F) -> F::Output {
    match run {
        Some(run) => CURRENT_RUN.scope(run, call).await,
        None => call.await,
    }
}

/// The run the caller's key belongs to, inside [`with_run`].
pub(super) fn current_run_id() -> Option<i64> {
    CURRENT_RUN.try_with(|run| run.run_id).ok()
}

/// The card of that run, as `KEY-n`.
pub(super) fn current_run_card() -> Option<String> {
    CURRENT_RUN
        .try_with(|run| format!("{}-{}", run.project, run.issue_number))
        .ok()
}

pub(super) const DESCRIPTION: &str = "Attach a file to the task of your current run as an artifact (a screenshot, a report, a build), or as the next revision when the task already has an artifact of that name. Give the file as `path` (inside your working copy, relative to it or absolute) or as `content_base64`. The run, your name and the commit of your working copy are recorded by the server; they cannot be set. Pass request_id so a retry attaches once.";

pub(super) async fn attach_artifact(
    store: &Store,
    p: Principal,
    mut args: Args,
    request: Option<RequestKey>,
) -> Outcome {
    let name = args.req_str("name")?;
    let kind = args.opt_str("kind")?;
    let media_type = args.req_str("media_type")?;
    let path = args.opt_str("path")?;
    let encoded = args.opt_str("content_base64")?;
    let note = args.opt_str("note")?;
    args.finish()?;
    let Ok(run) = CURRENT_RUN.try_with(Clone::clone) else {
        return Err("attach_artifact works only with the key of a running agent run".into());
    };
    let at = store.path().to_path_buf();
    let project = run.project.clone();
    let (limits, folder, enabled) = store
        .read(move |c| {
            Ok((
                artifacts::limits(c)?,
                artifacts::folder(c, &at)?,
                artifacts::enabled(c)?,
            ))
        })
        .await
        .map_err(describe)?;
    if !enabled {
        return Err("artifacts are turned off on this server".into());
    }
    let media_type = artifacts::clean_media_type(&media_type).map_err(describe)?;
    let max = u64::try_from(limits.max_file_bytes).unwrap_or(0);

    let bytes = match (path, encoded) {
        (Some(path), None) => {
            let Some(root) = run.working_copy.clone() else {
                return Err(
                    "this run has no working copy on the server; send content_base64 instead"
                        .into(),
                );
            };
            let read = tokio::task::spawn_blocking(move || read_inside(&root, &path, max))
                .await
                .map_err(|_| "reading the file failed".to_string())?;
            read?
        }
        (None, Some(text)) => decode_within(&text, max)?,
        _ => return Err("give exactly one of `path` and `content_base64`".into()),
    };
    if bytes.is_empty() {
        return Err("invalid: the file is empty".into());
    }
    let size = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
    let key = project.clone();
    let (number, wanted) = (run.issue_number, name.trim().to_string());
    let refusal = store
        .read(move |c| {
            let replaces = artifacts::list_artifacts(c, &key, number)?
                .into_iter()
                .find(|a| a.name == wanted)
                .map(|a| a.id);
            artifact_retention::check_room(c, &key, size, replaces)
        })
        .await
        .map_err(describe)?;
    if let Some(reason) = refusal {
        return Err(format!("too large: {reason}"));
    }
    let target = folder.clone();
    let sha256 = tokio::task::spawn_blocking(move || artifacts::put_file(&target, &bytes))
        .await
        .map_err(|_| "storing the file failed".to_string())?
        .map_err(|err| {
            tracing::error!(error = %err, "could not store an attached artifact");
            "could not store the file".to_string()
        })?;
    // Provenance is read here, from the server's view of the working copy.
    let source_revision = match &run.working_copy {
        Some(root) => Git::system().head_of(Path::new(root)).await,
        None => None,
    };
    let attach = Attach {
        name,
        kind,
        media_type,
        sha256,
        size,
        note,
        source_revision,
    };
    let outcome = write_tool(store, request, move |tx| {
        artifact_retention::require_file(&folder, &attach.sha256)?;
        let artifact = artifacts::attach_from_run(tx, now_millis(), &p, &run, attach)?;
        let number = artifact.latest.as_ref().map_or(0, |r| r.number);
        Ok(made(
            format!(
                "Attached {} to {} as revision {number}",
                artifact.name, artifact.issue.identifier
            ),
            json!({ "artifact": artifact, "run_id": run.run_id, "agent": run.agent }),
        ))
    })
    .await;
    crate::artifacts::sweep(store).await;
    outcome
}

/// Reads the file `given` if it is inside `root` once links are followed.
fn read_inside(root: &str, given: &str, max: u64) -> Result<Vec<u8>, String> {
    let root = std::fs::canonicalize(root)
        .map_err(|_| "the run's working copy is not available on the server".to_string())?;
    let wanted = Path::new(given);
    let joined = if wanted.is_absolute() {
        wanted.to_path_buf()
    } else {
        root.join(wanted)
    };
    let real = std::fs::canonicalize(&joined)
        .map_err(|_| "no such file in your working copy".to_string())?;
    if !real.starts_with(&root) {
        return Err("not allowed: the path is outside your working copy".into());
    }
    let file = std::fs::File::open(&real).map_err(|_| "the file cannot be read".to_string())?;
    let meta = file
        .metadata()
        .map_err(|_| "the file cannot be read".to_string())?;
    if !meta.is_file() {
        return Err("invalid: the path is not a file".into());
    }
    if meta.len() > max {
        return Err(format!(
            "too large: the file is {} bytes; at most {max} bytes are accepted",
            meta.len()
        ));
    }
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| "the file cannot be read".to_string())?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max {
        return Err(format!("too large: at most {max} bytes are accepted"));
    }
    Ok(bytes)
}

/// Standard base64 (padding optional, white space ignored), refused before
/// decoding when the text cannot fit in `max` bytes.
fn decode_within(text: &str, max: u64) -> Result<Vec<u8>, String> {
    let digits = text.bytes().filter(|b| !b.is_ascii_whitespace()).count();
    if u64::try_from(digits / 4 * 3).unwrap_or(u64::MAX) > max.saturating_add(3) {
        return Err(format!(
            "too large: the content is longer than the {max} bytes that are accepted"
        ));
    }
    let mut out = Vec::with_capacity(digits / 4 * 3 + 3);
    let (mut acc, mut bits) = (0_u32, 0_u32);
    for b in text.bytes().filter(|b| !b.is_ascii_whitespace()) {
        let value = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return Err("invalid: content_base64 is not base64".into()),
        };
        acc = (acc << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((acc >> bits) & 0xff).unwrap_or(0));
        }
    }
    if u64::try_from(out.len()).unwrap_or(u64::MAX) > max {
        return Err(format!(
            "too large: the content is more than the {max} bytes that are accepted"
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_decodes_with_and_without_padding() {
        assert_eq!(decode_within("aGk=", 10).unwrap(), b"hi");
        assert_eq!(decode_within("aGk", 10).unwrap(), b"hi");
        assert_eq!(decode_within("aG\nVsbG8=", 10).unwrap(), b"hello");
        assert!(decode_within("a$k=", 10).is_err());
        assert!(decode_within("aGVsbG8=", 3).is_err());
    }

    #[test]
    fn a_path_must_stay_inside_the_working_copy() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("copy");
        std::fs::create_dir_all(root.join("out")).unwrap();
        std::fs::write(root.join("out/a.txt"), b"data").unwrap();
        std::fs::write(dir.path().join("secret.txt"), b"no").unwrap();
        let root = root.to_str().unwrap();
        assert_eq!(read_inside(root, "out/a.txt", 100).unwrap(), b"data");
        assert!(read_inside(root, "../secret.txt", 100).is_err());
        let outside = dir.path().join("secret.txt");
        assert!(read_inside(root, outside.to_str().unwrap(), 100).is_err());
        assert!(read_inside(root, "out", 100).is_err());
        assert!(
            read_inside(root, "out/a.txt", 2)
                .unwrap_err()
                .starts_with("too large")
        );
    }
}
