//! What a GitHub delivery does on the board: find the cards it mentions, keep
//! one comment per commit or pull request on each, and move cards when a pull
//! request opens or merges and the configuration says so.
//!
//! Everything sent to Aurora carries a request id derived from the delivery id,
//! so handling a delivery again (a redelivery, or a crash before it was marked
//! as handled) changes nothing a second time.

use std::collections::HashMap;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;

use crate::aurora::{Aurora, Fail, fatal};
use crate::config::Config;
use crate::matching::find_keys;
use crate::signature::hex;

/// Commits looked at in one push.
pub const MAX_COMMITS: usize = 100;

pub struct Ctx {
    pub config: Config,
    pub aurora: Aurora,
    me: OnceCell<i64>,
}

impl Ctx {
    pub fn new(config: Config, aurora: Aurora) -> Ctx {
        Ctx {
            config,
            aurora,
            me: OnceCell::new(),
        }
    }

    /// The id of the user this extension acts as.
    async fn me(&self) -> Result<i64, Fail> {
        self.me
            .get_or_try_init(|| async {
                let me = self.aurora.ok("GET", "/auth/me", None, None).await?;
                me["user"]["id"]
                    .as_i64()
                    .ok_or_else(|| Fail::Fatal("/auth/me did not name a user".into()))
            })
            .await
            .copied()
    }
}

/// A card named in a delivery.
#[derive(Debug, Clone)]
struct Card {
    project: String,
    number: i64,
    column_id: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Trigger {
    Opened,
    Merged,
}

/// Handles one verified delivery and says what was done.
pub async fn handle(
    ctx: &Ctx,
    event: &str,
    delivery: &str,
    payload: &Value,
) -> Result<String, Fail> {
    match event {
        "push" => push(ctx, delivery, payload).await,
        "pull_request" => pull_request(ctx, delivery, payload).await,
        other => Ok(format!("ignored {other}")),
    }
}

/// Text from GitHub made safe to put in a comment: one line, bounded, and no
/// `@` that Aurora would read as a mention.
fn clean(text: &str, max: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut out: String = flat.trim().chars().take(max).collect();
    if flat.trim().chars().count() > max {
        out.push('…');
    }
    out.replace('@', "@\u{200b}")
}

/// A repository name fit for a marker: nothing that could close the comment
/// or break out of it.
fn safe_repo(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn request_id(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.as_bytes());
        hash.update([0]);
    }
    format!("aurgit-{}", &hex(&hash.finalize())[..32])
}

/// The cards among `texts`: keys of allowed projects whose issue exists.
async fn cards(
    ctx: &Ctx,
    texts: &[&str],
    known: &mut HashMap<(String, i64), Option<Card>>,
) -> Result<Vec<Card>, Fail> {
    let mut out = Vec::new();
    for (project, number) in find_keys(texts) {
        if !ctx.config.allows(&project) {
            continue;
        }
        let slot = (project.clone(), number);
        if !known.contains_key(&slot) {
            let path = format!("/projects/{project}/issues/{number}");
            let reply = ctx.aurora.call("GET", &path, None, None).await?;
            let card = match reply.status {
                200 => reply.body["column_id"].as_i64().map(|column_id| Card {
                    project: project.clone(),
                    number,
                    column_id,
                }),
                404 => None,
                403 => {
                    return Err(Fail::Fatal(format!(
                        "{path}: {}; check the extension's permissions",
                        reply.error_text()
                    )));
                }
                _ => return Err(fatal("GET", &path, &reply)),
            };
            known.insert(slot.clone(), card);
        }
        if let Some(Some(card)) = known.get(&slot) {
            out.push(card.clone());
        }
    }
    Ok(out)
}

/// Creates the comment carrying `marker`, or edits it when it exists and
/// differs. The marker is how a later delivery finds the comment again.
async fn upsert(
    ctx: &Ctx,
    delivery: &str,
    card: &Card,
    marker: &str,
    text: &str,
) -> Result<(), Fail> {
    let me = ctx.me().await?;
    let list = format!("/projects/{}/issues/{}/comments", card.project, card.number);
    let comments = ctx.aurora.ok("GET", &list, None, None).await?;
    let wanted = format!("{marker}\n{text}");
    let mut existing: Option<(i64, String)> = None;
    let mut stack: Vec<&Value> = comments.as_array().into_iter().flatten().collect();
    while let Some(comment) = stack.pop() {
        stack.extend(comment["replies"].as_array().into_iter().flatten());
        if comment["author"]["id"].as_i64() == Some(me)
            && comment["deleted"] != true
            && let (Some(id), Some(body)) = (comment["id"].as_i64(), comment["body"].as_str())
            && body.contains(marker)
        {
            existing = Some((id, body.to_string()));
        }
    }
    let rid = request_id(&[delivery, &card.project, &card.number.to_string(), marker]);
    match existing {
        Some((_, body)) if body == wanted => Ok(()),
        Some((id, _)) => {
            let path = format!("/projects/{}/comments/{id}", card.project);
            ctx.aurora
                .ok("PATCH", &path, Some(&json!({ "body": wanted })), Some(&rid))
                .await
                .map(|_| ())
        }
        None => ctx
            .aurora
            .ok("POST", &list, Some(&json!({ "body": wanted })), Some(&rid))
            .await
            .map(|_| ()),
    }
}

async fn push(ctx: &Ctx, delivery: &str, payload: &Value) -> Result<String, Fail> {
    let Some(repo) = payload["repository"]["full_name"].as_str() else {
        return Ok("ignored: no repository".into());
    };
    let Some(branch) = payload["ref"]
        .as_str()
        .and_then(|r| r.strip_prefix("refs/heads/"))
    else {
        return Ok("ignored: not a branch".into());
    };
    if payload["deleted"] == true {
        return Ok("ignored: branch deleted".into());
    }
    let repo = safe_repo(repo);
    let head = payload["after"].as_str().unwrap_or_default();
    let mut known = HashMap::new();
    let mut attached = 0;
    for commit in payload["commits"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_COMMITS)
    {
        let (Some(sha), Some(message)) = (commit["id"].as_str(), commit["message"].as_str()) else {
            continue;
        };
        // The branch name speaks for the newest commit only: attaching it to
        // every commit of a long branch would bury the card.
        let branch_text = if sha == head { branch } else { "" };
        let found = cards(ctx, &[message, branch_text], &mut known).await?;
        let sha = safe_repo(sha);
        let short = &sha[..sha.len().min(7)];
        let first = clean(message.lines().next().unwrap_or_default(), 200);
        let author = clean(
            commit["author"]["username"]
                .as_str()
                .or_else(|| commit["author"]["name"].as_str())
                .unwrap_or("unknown"),
            80,
        );
        let url = clean(commit["url"].as_str().unwrap_or_default(), 300);
        let marker = format!("<!-- aurora-git:{repo}@{sha} -->");
        let text = format!("Commit {short} in {repo}: {first}\nAuthor: {author}\n{url}");
        for card in &found {
            upsert(ctx, delivery, card, &marker, &text).await?;
            attached += 1;
        }
    }
    Ok(format!("attached {attached} commit comment(s)"))
}

async fn pull_request(ctx: &Ctx, delivery: &str, payload: &Value) -> Result<String, Fail> {
    let pr = &payload["pull_request"];
    let (Some(repo), Some(number)) = (
        payload["repository"]["full_name"].as_str(),
        pr["number"].as_i64(),
    ) else {
        return Ok("ignored: no pull request".into());
    };
    let action = payload["action"].as_str().unwrap_or_default();
    let merged = pr["merged"] == true;
    let state = if merged {
        "merged"
    } else if pr["state"] == "closed" {
        "closed"
    } else if pr["draft"] == true {
        "draft"
    } else {
        "open"
    };
    let repo = safe_repo(repo);
    let title = pr["title"].as_str().unwrap_or_default();
    let body = pr["body"].as_str().unwrap_or_default();
    let head_ref = pr["head"]["ref"].as_str().unwrap_or_default();
    let mut known = HashMap::new();
    let found = cards(ctx, &[title, body, head_ref], &mut known).await?;

    let default_branch = ctx
        .config
        .default_branch
        .as_deref()
        .or_else(|| payload["repository"]["default_branch"].as_str());
    let trigger = match action {
        "opened" | "reopened" => Some(Trigger::Opened),
        "closed"
            if merged
                && default_branch.is_some()
                && pr["base"]["ref"].as_str() == default_branch =>
        {
            Some(Trigger::Merged)
        }
        _ => None,
    };

    let author = clean(pr["user"]["login"].as_str().unwrap_or("unknown"), 80);
    let url = clean(pr["html_url"].as_str().unwrap_or_default(), 300);
    let marker = format!("<!-- aurora-git:{repo}#{number} -->");
    let note = format!("Pull request {repo}#{number} was {state}.");
    for card in &found {
        let refusal = match trigger {
            Some(trigger) => try_move(ctx, delivery, card, trigger, &note).await?,
            None => None,
        };
        let mut text = format!(
            "Pull request {repo}#{number} ({state}): {}\nAuthor: {author}\n{url}",
            clean(title, 200)
        );
        if let Some(why) = refusal {
            text.push_str(&format!(
                "\nAurora did not move this card: {}",
                clean(&why, 600)
            ));
        }
        upsert(ctx, delivery, card, &marker, &text).await?;
    }
    Ok(format!("attached {} pull request comment(s)", found.len()))
}

/// Moves `card` as configured. `Ok(Some(reason))` when Aurora refused the move
/// (a completion policy or confirmation): that is reported, not retried.
async fn try_move(
    ctx: &Ctx,
    delivery: &str,
    card: &Card,
    trigger: Trigger,
    note: &str,
) -> Result<Option<String>, Fail> {
    let Some(moves) = ctx.config.moves_for(&card.project) else {
        return Ok(None);
    };
    let wanted = match trigger {
        Trigger::Opened => moves.pr_opened.as_deref(),
        Trigger::Merged => moves.pr_merged.as_deref(),
    };
    let Some(wanted) = wanted else {
        return Ok(None);
    };
    let path = format!("/projects/{}/columns", card.project);
    let columns = ctx.aurora.ok("GET", &path, None, None).await?;
    let columns = columns.as_array().cloned().unwrap_or_default();
    let by_name = columns.iter().find(|c| {
        c["name"]
            .as_str()
            .is_some_and(|n| n.eq_ignore_ascii_case(wanted))
    });
    let by_type = columns
        .iter()
        .find(|c| c["state_type"] == wanted.to_ascii_lowercase());
    let Some(target) = by_name.or(by_type).and_then(|c| c["id"].as_i64()) else {
        return Ok(Some(format!(
            "the configured column \"{}\" does not exist in {}",
            clean(wanted, 60),
            card.project
        )));
    };
    if target == card.column_id {
        return Ok(None);
    }
    if trigger == Trigger::Opened {
        // A reopened pull request must not pull finished work back.
        let current = columns.iter().find(|c| c["id"] == card.column_id);
        if current.is_some_and(|c| c["state_type"] == "completed" || c["state_type"] == "canceled")
        {
            return Ok(None);
        }
    }
    let move_path = format!("/projects/{}/issues/{}/move", card.project, card.number);
    let rid = request_id(&[delivery, &card.project, &card.number.to_string(), "move"]);
    let reply = ctx
        .aurora
        .call(
            "POST",
            &move_path,
            Some(&json!({ "column_id": target, "note": note })),
            Some(&rid),
        )
        .await?;
    match reply.status {
        200 => Ok(None),
        404 => Ok(None),
        409 | 422 => Ok(Some(reply.error_text())),
        403 => Err(Fail::Fatal(format!(
            "POST {move_path}: {}; the extension needs issues.write to move cards",
            reply.error_text()
        ))),
        _ => Err(fatal("POST", &move_path, &reply)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_from_github_is_flattened_and_cannot_mention() {
        let text = clean("fix @owner\nthing\r\n<!-- x -->", 100);
        assert!(!text.contains('\n') && !text.contains("@owner"));
        assert!(text.contains("@\u{200b}owner"));
        assert_eq!(clean(&"a".repeat(30), 10).chars().count(), 11);
        assert_eq!(safe_repo("a/b-->c"), "a/b--_c");
    }

    #[test]
    fn request_ids_are_stable_and_valid() {
        let a = request_id(&["d1", "TRK", "1", "m"]);
        assert_eq!(a, request_id(&["d1", "TRK", "1", "m"]));
        assert_ne!(a, request_id(&["d2", "TRK", "1", "m"]));
        assert!(a.len() >= 8 && a.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    }
}
