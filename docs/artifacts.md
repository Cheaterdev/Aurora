# Artifacts

A result of a task that is not source code: a screenshot, an icon, a report, a
build. It lives on the card, under the **Artifacts** tab
(`/p/<KEY>/<number>/artifacts`).

## Concepts

* An **artifact** is a name on a card, unique per card, with a kind (`image`,
  `text`, `report`, `build`, `file`, `link`).
* Each upload under that name is a numbered **revision**. Revisions are never
  replaced, and their rows are never deleted by retention.
* A revision is a **file** (stored under the SHA-256 of its bytes, so equal
  files are stored once) or an **external** URL or id that Aurora keeps and
  never fetches.
* **Provenance**: who made it and when, and where known the run and the source
  revision (commit) it was made from.

## Adding artifacts

* **REST**: upload the file as the request body; see "Artifacts" in
  [api.md](api.md) for the routes, media types, errors and repeat behaviour.
* **MCP**: a running agent uses `attach_artifact`; `list_artifacts`,
  `get_artifact` and `get_artifact_review` read. See [mcp.md](mcp.md).

Uploaded files cannot run script in Aurora's pages: only plain raster images
and plain text are sent inline, everything else (SVG and HTML too) is a
download, always with `nosniff` and a sandboxing policy.

## Viewers

* Pictures, fitted or at actual size. **Compare revisions** puts two raster
  revisions side by side, with a slider and a difference view when script runs.
  **Icon sizes** shows a square picture from 16 to 128 px on light and dark.
* Text and Markdown are shown on the page (the start of a long file); Markdown
  goes through the safe renderer.
* Everything else is offered as a download.

## Approval and the completion gate

A new revision is **Waiting for review**. A person approves or rejects the
newest revision, with an optional reason, and can comment on any revision. An
agent's decision is recorded and counts only while the project counts agent
approvals. A waiting revision shows in the inbox. With
`require_artifacts_approved` in the completion policy (off by default), an
agent cannot complete a card until the newest revision of each of its artifacts
is approved. See [gates.md](gates.md).

## Limits

| Limit | Default | Where to change it |
|---|---|---|
| Largest file | 25 MiB | Settings, Artifacts; `PUT /settings/artifacts` |
| Total per project | 1 GiB | Settings, Artifacts (server default and per project) |
| Revisions kept per artifact | no limit | Settings, Artifacts (per project) |

The total counts every revision that still has its file, a repeated file each
time. External references count as 0.

## Retention

Retention removes **files**, never history. A revision whose file was removed
keeps its row, hash, size and provenance and shows "File removed by retention";
its content address answers `410`.

* **Never removed:** approved revisions, and the newest revision of every
  artifact.
* **Revision limit:** an artifact with more files than the limit loses its
  oldest ones, on any card.
* **Total limit:** while the project is over it, files go oldest first, those of
  completed cards before those of other cards.
* **When it runs:** when a file is uploaded to the project, and on **Free space
  now** (Settings, Artifacts, or `POST
  /projects/{key}/artifacts/retention/run`). Changing a limit removes nothing by
  itself. The settings tab and `GET /projects/{key}/artifacts/retention` list
  what would be removed.
* An upload is refused only when the file does not fit even after everything
  that may go is gone; a refused upload removes nothing.

Only the owner changes limits or frees space. Each removal writes an
`artifact.file_removed` event. The row is marked first and the file deleted
afterwards, once no revision of any project still uses it; if the server stops
in between, the file goes at the next start or upload.

## Where the files are, and backup

Files are in `artifacts/` beside the database (or the folder set as `dir` with
`PUT /settings/artifacts`), as `<first two hex digits>/<SHA-256>`. Changing the
folder moves nothing: move the files yourself. Do not share one folder between
two databases, because retention in one would delete files the other still
uses.

**`aurora backup` does not copy this folder.** Copy it yourself together with
each backup: take the backup first, then copy the folder, so that every file
the database names is already there. Retention between the two steps can remove
such a file; stop the server for an exact pair. To restore, restore the
database ([operations.md](operations.md)) and put the folder back. A revision
whose file is missing answers `410`.
