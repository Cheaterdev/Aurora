//! The "send webhook" block: one delivery per firing, what it carries, who may
//! save a workflow that has it, and what a template says of the webhook.

use serde_json::{Value, json};

use super::*;
use crate::webhooks::{self, NewWebhook, UrlPolicy};
use crate::workflow_templates::{self, ExportOptions, Import};
use crate::workflows::Edit;

const URL: &str = "https://hooks.example.com/aurora?token=sekrit";

fn definition() -> Value {
    json!({"name": "notify", "links": [
        {"key": "tell", "on": "issue.updated", "settle_seconds": 0,
         "action": {"kind": "send_webhook", "webhook": "CI"}}
    ]})
}

/// [`world`] with its own workflow off, a webhook "ci" with no event kinds and
/// the workflow "notify" on; returns the webhook's secret.
async fn notifying(store: &Store) -> String {
    run_engine(store, 10).await;
    store
        .write(|tx| {
            workflows::set_enabled(tx, 20, &owner(), "TRK", "build", false)?;
            let new = NewWebhook {
                name: "ci".into(),
                url: URL.into(),
                kinds: Vec::new(),
                enabled: None,
            };
            let hook = webhooks::create(tx, 20, &owner(), "TRK", new, &UrlPolicy::default())?;
            let draft = Draft {
                definition: definition(),
            };
            workflows::create_workflow(tx, 21, &owner(), "TRK", draft)?;
            workflows::set_enabled(tx, 22, &owner(), "TRK", "notify", true)?;
            Ok(hook.secret)
        })
        .await
        .unwrap()
}

const DELIVERIES: &str = "SELECT COUNT(*) FROM webhook_delivery";

#[tokio::test]
async fn a_firing_makes_one_delivery_that_survives_a_restart() {
    let (dir, store) = world(0).await;
    let secret = notifying(&store).await;
    retitle(&store, "two").await;
    store.close().await;
    // Restarted between the event and the firing, then before the send.
    let store = Store::open(dir.path().join("test.db")).unwrap();
    run_engine(&store, 100).await;
    store
        .write(|tx| {
            tx.execute(
                "UPDATE consumer_cursor SET last_event_id = 0 WHERE name = ?1",
                [engine::CONSUMER],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    run_engine(&store, 200).await;
    // The webhook's own cursor adds nothing: it subscribes to no kind.
    while store.write(|tx| webhooks::step(tx, 250)).await.unwrap() {}
    assert_eq!(state(&store).await.0, "fired");
    assert_eq!(number(&store, DELIVERIES).await, 1);
    store.close().await;

    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (due, body) = store
        .write(|tx| {
            let due = webhooks::claim_due(tx, 300, 10, 1_000, i64::MAX / 2)?;
            let body = webhooks::body_for(tx, due[0].event_id)?;
            Ok((due, body.unwrap()))
        })
        .await
        .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].kind, webhooks::WORKFLOW_KIND);
    assert_eq!(due[0].secret, secret);
    assert!(
        !body.contains("sekrit") && !body.contains(&secret),
        "{body}"
    );
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["kind"], "workflow.webhook_sent");
    assert_eq!(body["project"], "TRK");
    let payload = &body["payload"];
    assert_eq!(payload["workflow"], "notify");
    assert_eq!(payload["link"], "tell");
    assert_eq!(payload["webhook"], "ci");
    assert_eq!(payload["issue"]["key"], "TRK-1");
    assert_eq!(payload["issue"]["title"], "two");
    assert_eq!(payload["trigger"]["kind"], "issue.updated");
}

#[tokio::test]
async fn a_webhook_that_is_switched_off_or_gone_refuses_the_block() {
    for gone in [false, true] {
        let (_dir, store) = world(0).await;
        notifying(&store).await;
        store
            .write(move |tx| {
                let id: i64 = tx.query_row("SELECT id FROM webhook", [], |r| r.get(0))?;
                if gone {
                    webhooks::delete_used(tx, 30, &owner(), "TRK", id)?;
                } else {
                    webhooks::set_enabled(tx, 30, &owner(), "TRK", id, false)?;
                }
                Ok(())
            })
            .await
            .unwrap();
        retitle(&store, "two").await;
        run_engine(&store, 100).await;
        let (state, reason) = state(&store).await;
        assert_eq!(state, "refused", "{reason}");
        let why = if gone { "no webhook" } else { "switched off" };
        assert!(reason.contains(why), "{reason}");
        assert_eq!(number(&store, DELIVERIES).await, 0);
    }
}

#[tokio::test]
async fn a_webhook_a_workflow_sends_to_is_not_deleted_unasked() {
    let (_dir, store) = world(0).await;
    notifying(&store).await;
    store
        .write(|tx| {
            let id: i64 = tx.query_row("SELECT id FROM webhook", [], |r| r.get(0))?;
            let used = webhooks::usage(tx, &owner(), "TRK")?;
            assert_eq!(used["ci"].len(), 1);
            let workflow = used["ci"][0].name.clone();
            let refused = webhooks::delete(tx, 30, &owner(), "TRK", id).unwrap_err();
            assert!(refused.to_string().contains(&workflow), "{refused}");
            assert!(webhooks::get(tx, &owner(), "TRK", id).is_ok());
            webhooks::delete_used(tx, 30, &owner(), "TRK", id)?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn only_the_owner_saves_a_workflow_that_sends() {
    let (_dir, store) = world(0).await;
    notifying(&store).await;
    store
        .write(|tx| {
            tx.execute("UPDATE agent SET manage_workflows = 1", [])?;
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (7, 'member', 'human', 'member')",
                [],
            )?;
            workflows::set_enabled(tx, 30, &owner(), "TRK", "notify", false)?;
            for (user_id, role) in [(3, Role::Agent), (7, Role::Member)] {
                let actor = Principal {
                    user_id,
                    role,
                    scope: Scope::Write,
                };
                let mut new = definition();
                new["name"] = json!("other");
                let draft = Draft { definition: new };
                let refused = workflows::create_workflow(tx, 31, &actor, "TRK", draft);
                assert!(
                    refused.unwrap_err().to_string().contains("only the owner"),
                    "{role:?}"
                );
                let mut changed = definition();
                changed["description"] = json!("mine");
                let edit = Edit {
                    version: 1,
                    definition: changed,
                };
                let refused = workflows::update_workflow(tx, 32, &actor, "TRK", "notify", edit);
                assert!(
                    refused.unwrap_err().to_string().contains("only the owner"),
                    "{role:?}"
                );
            }
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_template_names_the_webhook_and_an_import_picks_one() {
    let (_dir, store) = world(0).await;
    let secret = notifying(&store).await;
    store
        .write(move |tx| {
            let options = ExportOptions::default();
            let template = workflow_templates::export(tx, &owner(), "TRK", "notify", options)?;
            assert_eq!(template.webhooks, ["CI"]);
            let file = serde_json::to_value(&template)?;
            let text = file.to_string();
            for hidden in ["sekrit", "hooks.example.com", secret.as_str()] {
                assert!(!text.contains(hidden), "{text}");
            }
            let request = |webhooks: Value| -> Import {
                let body = json!({"template": file, "name": "copy", "webhooks": webhooks});
                serde_json::from_value(body).unwrap()
            };
            let unmapped = workflow_templates::import(tx, 40, &owner(), "TRK", request(json!({})));
            assert!(unmapped.unwrap_err().to_string().contains("not mapped: CI"));
            let unknown = request(json!({"CI": "nowhere"}));
            assert!(workflow_templates::import(tx, 40, &owner(), "TRK", unknown).is_err());
            let other = NewWebhook {
                name: "other".into(),
                url: URL.into(),
                kinds: Vec::new(),
                enabled: None,
            };
            webhooks::create(tx, 41, &owner(), "TRK", other, &UrlPolicy::default())?;
            let picked = request(json!({"ci": "Other"}));
            let made = workflow_templates::import(tx, 42, &owner(), "TRK", picked)?;
            let action = serde_json::to_value(&made.workflow.definition.links[0].action)?;
            assert_eq!(action["webhook"], "other");
            Ok(())
        })
        .await
        .unwrap();
}
