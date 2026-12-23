-- A link with no `from`, no `to` and a board action used to be refused when it
-- was due; as an action block it now acts. A workflow that is on and has one
-- is switched off, so that the upgrade does not make it start acting.
--
-- `workflow.off_reason` says why a workflow was switched off without a person
-- doing it; turning the workflow on or off clears it.

ALTER TABLE workflow ADD COLUMN off_reason TEXT NOT NULL DEFAULT '';

CREATE TEMP TABLE nodeless_link AS
SELECT workflow_id, link_key, position
FROM workflow_link
WHERE json_extract(body_json, '$.from') IS NULL
  AND json_extract(body_json, '$.to') IS NULL
  AND json_extract(body_json, '$.after') IS NULL
  AND json_extract(body_json, '$.action.kind') IN ('create_card', 'comment', 'move');

UPDATE workflow
SET enabled = 0,
    off_reason = 'Switched off by an upgrade. These links name no node, so they did nothing before and would act now: '
        || (SELECT group_concat(link_key, ', ')
            FROM (SELECT link_key FROM temp.nodeless_link n
                  WHERE n.workflow_id = workflow.id ORDER BY n.position))
        || '. Check them, then turn the workflow on again.'
WHERE enabled = 1 AND id IN (SELECT workflow_id FROM temp.nodeless_link);

INSERT INTO event (time, actor_id, project_id, entity_kind, entity_id, kind, payload_json)
SELECT CAST(strftime('%s', 'now') AS INTEGER) * 1000, NULL, w.project_id, 'workflow', w.id,
       'workflow.disabled',
       json_object(
           'name', w.name,
           'enabled', json('false'),
           'version', w.version,
           'nodes', (SELECT json_group_array(json_object(
                        'key', node_key,
                        'agent', agent_name,
                        'rights', json(COALESCE(json_extract(body_json, '$.rights'), '["read"]')),
                        'message_chars', length(COALESCE(json_extract(body_json, '$.message'), ''))))
                     FROM (SELECT * FROM workflow_node n
                           WHERE n.workflow_id = w.id ORDER BY n.position)),
           'links', (SELECT count(*) FROM workflow_link l WHERE l.workflow_id = w.id),
           'reason', w.off_reason)
FROM workflow w
WHERE w.off_reason <> ''
ORDER BY w.id;

-- What such a link matched before the upgrade must not act after it either,
-- also if the workflow is turned on again before the firing is due.
CREATE TEMP TABLE nodeless_firing AS
SELECT f.id
FROM workflow_firing f
JOIN temp.nodeless_link n ON n.workflow_id = f.workflow_id AND n.link_key = f.link_key
WHERE f.state = 'pending';

UPDATE workflow_firing
SET state = 'skipped_stale',
    reason = 'matched before an upgrade, when a link that names no node did nothing',
    decided = CAST(strftime('%s', 'now') AS INTEGER) * 1000
WHERE id IN (SELECT id FROM temp.nodeless_firing);

INSERT INTO event (time, actor_id, project_id, entity_kind, entity_id, kind, payload_json)
SELECT f.decided, NULL, f.project_id, 'workflow', f.workflow_id, 'workflow.skipped',
       json_object('firing_id', f.id, 'link', f.link_key, 'event_id', f.latest_event_id,
                   'state', f.state, 'reason', f.reason, 'run_id', NULL)
FROM workflow_firing f
WHERE f.id IN (SELECT id FROM temp.nodeless_firing)
ORDER BY f.id;

DROP TABLE temp.nodeless_firing;
DROP TABLE temp.nodeless_link;
