# Interface notes

An audit of the web interface, read from the code and the stylesheet. Rows marked
"open" are not done yet.

| Area | Finding | Result |
| --- | --- | --- |
| Tokens | Colours, radii, gap, shadow and target size were custom properties; spacing and type were one-off values. | Spacing `--space-1..6` (4, 8, 12, 16, 24, 32), type `--text-small/base/large/title` and two radii (`--radius`, the library's 10px, for surfaces and `--radius-small`, 2px less, for controls) are tokens, used for headings, the common paddings, margins, gaps and the small and base text. Odd one-off values (for example 0.72rem chips, 2px and 6px paddings) are left, because each is tuned to its element. Asserted in `tests/ui_polish.rs`. |
| Contrast | Accent text on the page background was 4.25:1 in light; control borders were about 1.4:1. | Text colours of the library's light and dark sets and of every accent are tested against the backgrounds they sit on (4.5:1); control edges are the library's own thin `--input` edge and are not held to 3:1. `tests/contrast.rs` parses the values from the stylesheets. |
| Focus | One global `:focus-visible` outline of 3px in `--focus`. | A 2px outline in `--focus` (the primary colour) for elements the library does not draw itself; library controls keep the library's ring. |
| Skip link, landmarks, `lang`, viewport | Present on every page through one layout. | Kept; asserted in `tests/pages.rs`. |
| Navigation | The current section was not marked. | `aria-current="page"` on the sidebar entry, with a bar at its left edge (not colour alone). Asserted. |
| Runs | Reached from issues and agents, not from the nav. | A **Runs** entry in the main navigation opens the list of every run (`/runs`, see "The list of runs"); it is marked `aria-current` there and on a run's page. |
| Project links on narrow screens | Links past the edge were clipped. | They are entries of the sidebar, one below the other (see "Narrow screens" below). |
| Page titles | Each page sets its own title. | Uniqueness across the main pages asserted. |
| Forms (server-rendered: sign in, setup, rules, webhooks, contexts) | Errors were one message at the top; sign-in lost the typed name. | Required and optional are written in words on the label. A refusal that names a field gets an error summary (links to the field), the text under the field tied with `aria-describedby`, and `aria-invalid`; what was typed is kept (never the password). A refusal that names no field stays one message at the top. Every such form carries `data-busy`: with the script, a second submit does nothing and the button says "Saving…"; without it the form posts as before. Asserted for sign-in, contexts and the markup of every page. |
| Forms (script-driven: board, issue, documents, agents) | Messages come from the API into a `field-msg` slot under the form; buttons are already disabled while the request runs. | Kept. Moving them to the same summary and per-field pattern needs the API to say which field is wrong; it does not today (open). |
| Buttons | Wording and weight varied; delete, archive, revoke and remove looked like any other button. | Destructive buttons use `button.danger` (red outline and text, bold). Wording: *Save*, *Create ...*, *Cancel*, *Delete*, *Archive*; a destructive page that asks first ends in `...` and says it cannot be undone. |
| Empty states | Search had one; others not audited. | Audited every list, table and board column. Each says what is missing in a sentence; where a place to start exists on the same page it links to it (new project, new agent, new rule, new webhook). Board columns say "No issues in <column>." Asserted for every list page with no data in `tests/ui_polish.rs`. |
| Narrow screens | Not audited by a person page by page. | Every table is inside `.table-wrap` (scrolls sideways) and every header cell has `scope`; buttons and fields are 36px tall, and 44px where any pointer is a finger (`any-pointer: coarse`); `main` wraps long words and URLs (`overflow-wrap: anywhere`). Checkboxes inside a label are 22px but their label is the touch target (open: confirm on a phone). Rules and wrappers are asserted; no sideways page scroll was measured in a browser (see "Narrow screens"); how it looks needs a person. |
| Flash messages | Three styles (`field-msg saved`, `form-error`, `notice`). | One `flash` helper: `.flash.saved` (status) or `.flash.error` (alert), at the top of the page under the heading, on automations, webhooks and contexts. Script pages keep toasts for failures of a click and `field-msg` under a form. |
| Times | Absolute UTC text, localised by the script. | Relative text ("3 hours ago", "just now") with the exact UTC time in `title`; the script replaces the title with the viewer's local time. Pages that already had relative text (automations, webhooks, contexts) keep it. Fixed absolute stamps (a dashboard's "generated at", a version's date) stay `YYYY-MM-DD HH:MM UTC`. |
| Headings | Not checked. | One `h1` per page and no skipped level on every main page; asserted. |
| Labels | Not checked. | Every input, select and textarea on the main pages has a label (`for`, wrapping, or `aria-label`); asserted by reading the HTML. Every button has text or `aria-label`; there is no icon-only button today. Sidebar links show an icon and hold their name as text. |
| Tables | Header cells | `th scope` everywhere; asserted. |
| Reduced motion | The only transition was already inside `prefers-reduced-motion: no-preference`. | A `reduce` block also stops smooth scrolling and any animation or transition. Asserted. |
| Library precedence | `app.css` was outside any cascade layer, so every rule in it beat the library's layered components, whatever its specificity: labels, checkboxes and buttons drifted from the library's look. | `app.css` loads before `basecoat.css` and declares `@layer theme, base, app, components, utilities, app-overrides`. Its rules are in `app`, below the library's components. Only the theme variables stay unlayered (the library's own are). `app-overrides` holds the site's elements that share a library name (board `card`, `avatar`, `empty`), the danger button, the field message colours and checkbox-group spacing. A new rule goes in `app`; put it in `app-overrides` only when it must beat a library component, and say why. Asserted in `tests/ui_polish.rs` and `tests/pages.rs`. |

## The frame around a page

A sidebar of icons stands at the left: the logo (to `/`), the pages that belong
to no project (Dashboard, Runs, Dashboards, Agents, Notifications with the unread
count, Appearance) and, inside a project, Board, Initiatives, Documents,
Graph, Areas, Automations, Workflows, Webhooks and All projects. The icons are
Aurora's own, drawn by the server as inline SVG and hidden from screen readers.
Each link holds its name as text; the stylesheet shows it beside the icon while
the link is hovered or focused from the keyboard, without any script. The tooltip
cannot be dismissed with Escape. Where the window is tall enough for the whole
sidebar (700px, or 860px where a pointer is a finger) it stays in view;
otherwise it scrolls with the page, because a scrolling box would cut off the
names.

The slim bar at the top shows where the page is (project, then section; the
section is a link on a page below it), links about the whole page, search and the
menu under the person's name (Appearance, Sign out). A long project name, page
title or person's name is cut short, never the section's name; the full text is
still read out and shows on hover. Pages with more levels than
that (an issue, a document, a run, an agent, an initiative, a context, a named
dashboard, a workflow) keep their own breadcrumbs above the content. Signed-out
pages have no sidebar.

The keyboard goes through the skip link, the sidebar, the top bar and the page.
`tests/pages.rs` lists every address the frame links to.

### Narrow screens

Above 700px the sidebar is a rail. Up to 700px the rail is hidden and the top
bar starts with a **Menu** button (a `details`, so it opens without script) that
lists the same pages, one below the other, as ghost buttons; the current page is
marked with `aria-current` and bold text. The rail and the menu are two lists of
the same links, only one of them shown at any width. Up to 480px the top bar is
tighter and the name on the user menu is cut shorter. Up to 700px the top bar may
wrap. Wide content scrolls inside its own box (board, tables, graphs,
preformatted text); fieldsets and fields are never wider than their place.

Measured in headless Edge as a touch screen, at 360px and 320px wide, with long
unbroken names and titles and wide Markdown: 33 signed-in pages and the open
command search, none wider than the screen. `tests/pages.rs` checks the markup
and rules this rests on, not the layout itself, so a new page needs a look at
phone width. Not tried: a real phone, Firefox or Safari.

### Search and the command search

The top bar has one search control, **Search**. It, Ctrl+K or Cmd+K, and `/`
(outside a text field) open the command search over any signed-in page. It is
a modal `dialog` that lists the pages in the sidebar, copied from it by the
script, so a project's pages are offered only inside that project. Typing narrows
the pages by name and asks `GET /api/v1/search` for up to 8 cards (issues, not
archived ones) by words or identifier; a last link searches everything for the
same words. Down and Up move between the box and the results, Enter opens the
result in focus, or from the box the first one (a matching page comes before the
cards; with no matching page it waits for the cards). Escape, Close, a click on
the dimmed page or the shortcut again closes it and returns the focus. The
shortcuts do nothing while the card window is open, so typed text is not
left behind. The control is a link to the search page, which is where it goes
without the script or without `dialog` support.

### The sidebar

The page has no glow and the sidebar is not translucent. The sidebar is drawn
with the component library's sidebar colours (`--sidebar`, `--sidebar-foreground`,
`--sidebar-accent`, `--sidebar-border`): a solid column with a thin border, an
icon's hover and current-page fill in the sidebar accent, and the bar at the left
edge of the current page kept so the page is not marked by colour alone. The old
glass setting is gone from the Appearance page; the stored value is kept and
ignored. `tests/themes.rs` asserts that no glow, `backdrop-filter` or glass rule
is in the stylesheet.

## Board columns and cards

A column's head shows an icon drawn from its state type (the type is also there
as text for screen readers), the name and the card count.

A card shows its key, a priority marker (rising bars; urgent has its own shape),
the title, its chips (blocked and other waiting states, type, labels with a colour
dot, initiative) and the assignee: initials for a person, the agent mark for an
agent or extension. The type is shown only when the project has more than one.
Aurora has no due dates, so cards show none. Label colours are put on by the
script from `data-color`; without it the dots are grey.

A card moves by dragging it or with its "Move to column" list. Without the script
the list is part of every card. With it (the script puts the class `js` on the
root) the list is see-through, over the end of the key's line, until the card is
hovered, something in it has the keyboard focus, or the list itself has the
focus; it stays in the Tab order and is read out all along. Where a pointer is a
finger every card also has a **Move** button that puts the list on its own line.
A browser without `:has` shows the list only on hover or while it has the focus.

The board has no title of its own, as the top bar names the project; the heading
is there for screen readers. While a document is pinned as coordinator notes, a
closed block above the columns names it; opened it has the links and, for an
owner, **Unpin**. An owner pins a document under **Project tools**.

A card with a running run is outlined and says which agent is working, links to
the run and shows its elapsed time. The time counts from the server's clock; the
script keeps it ticking, and without it the page shows the time as it was loaded.
Queued and starting runs do not mark a card. Run data has no step list, so no
recent steps are shown.

## The card page and the card window

The card page has two columns from 800px: the content on the left and the
properties on the right, with what a person picks (column, type, priority,
assignee, initiative, parent, labels) above the workflow and "Touches" notes.
Below 800px the properties follow the content. The head starts with the column's
state icon. A comment shows the author's initials or the agent mark; comments and
activity lines by anyone who is not a person carry an `agent` badge. Comments and
activity are two lists, each refreshed on its own, not one timeline.

The content column starts with a reading view: the title and the description,
rendered as Markdown. **Edit** puts the title and description fields in its
place; they save as before, and **Done** or Escape brings the text back. After a
save the script redraws the text alone. Editing needs the script. A section with
nothing in it (parent and children, links, areas, runs, documents) is not framed
and takes little room. **Add a link** is always folded away, and so is the areas
form while no area is declared and no run is reported. The properties in the
right column are edited in place.

With the script, a plain click (or Enter) on a card of the board opens it in the
largest size of [the window](#windows), a modal `dialog` that stands outside the
board because live updates replace the board as a whole. Its sections are Task,
Comments, Activity, Changes, Artifacts, Runs and Links. The script asks for the
card's page with the `X-Requested-With` header and gets the inside of the window,
drawn by `view/card_window.rs` from the parts the page is made of. A click with a
modifier key or another button, and every click without the script or without
`dialog` support, follows the link to the page; the window also links to it.

The changes, one artifact and one run open inside the window. The changes and
artifacts pages answer as always, and the script takes the element with
`data-part` out of them; a run's page answers the header with that element
alone. A link to another card of the project opens that card in the window; any
other link leaves the board. The forms of these parts are sent from the window,
which then shows the answer, a refusal included. The address holds the card and
the section (`#card-14/changes`), so a reload or a link opens them again.

Escape, the Close button and a click on the dimmed page close the window and put
the focus on the card's link, found again by its number. Escape in a reply or
edit form closes that form first. Closing asks before it throws away a typed
comment, reply or areas list; the title and description save as they do on the
page. In the window, fields, comments, links, runs and workflow answers act as on
the page, and comments, activity, runs and a live run's output follow the event
stream. As on the page, fields changed by someone else show after reopening.

`tests/pages.rs` checks the markup and that the script holds these pieces. No
test here runs the script.

## The other pages

The pages beside the board and the card page share one frame: the surface colour,
a thin border and rounded corners around the dashboard's sections, widgets, rules,
lists of runs, documents and agents, tables, groups of fields, the larger parts of
an agent's page and a planned initiative's, a document's text, and the sign-in, setup and
message pages; also around the search filters and results, the project list,
initiatives, the forms that add something to a page, and a run's facts, changed
files and output. Only a page's own heading is restyled, never a heading written
in Markdown.

The dashboard starts with four tiles: runs going on now, queued runs, runs that
ended today (UTC) and today's cost. A cost no run reported says "not reported"
and is never shown as 0. The tiles are part of the live fragment, so they update
with the sections. Charts draw successful runs and measured values in the accent
colour.

The page of an initiative starts with its stage: Sketch, Planned, In progress,
Done, and below them the one next step with its button. A paused, canceled or
dropped initiative says so at the stage it had reached. Below are cards on the
left (what waits for a person first, then the text, the requirements and the
issues) and the facts, links and documents on the right. The text, a requirement
and an evaluation are edited in dialogs. The page follows changes made elsewhere
without a reload; while a dialog or menu is open or a field is in use only the
health and the issues follow.

The page of a cycle is built the same way from the same parts: Planned, Open,
Closed with the next step, then the goal and the cards, and the facts on the
right. While another cycle is open its button is off and the text names that
one. The list of cycles shows the open one large, then the others as rows.

A "Not found" page shown to a signed-in person keeps the sidebar and the top bar.
That includes an address that no page route matches, and one a route cannot read
(a word where a number belongs). Under `/api` and `/mcp` an unknown address keeps
the bare answer.

## The project settings window

`/p/{key}/settings` is one large window over the blurred page, the pattern for
anything with many sections: the list of sections stands at its left in named
groups, with counts, and never as tabs on top. The script asks for an address
with the `X-Requested-With` header and gets the window alone, which it lays over
whatever page is open; without the header the window comes on the project's
board. Each section and each item has an address, so back, forward, reload and a
link work.

* An item (a context, a webhook) opens inside the window with a link back to its
  list. Only a short question opens a dialog on top.
* A form is saved from the bar at the bottom, which shows once something is
  changed; leaving asks first. Switches and lists save at once.
* A member does not see the owner's sections, and their addresses answer `404`.
* Up to 760px the window fills the screen and shows either the list of sections
  or one section.
* When something was changed, the page behind is loaded again after closing.

The markup is in `project_settings_view.rs`, the rules under "a window" in
`app.css` (`.window…`).

## Windows

Nothing slides in from the side. What has sections is a window as above; what is
one short look is a small dialog in the middle (`listing::glance`: an issue on
the graph, what changed since the plan, what the planner found).

`pages/window.rs` draws a window that is part of its page: a worker, a document's
history (one line for each revision, with its text and what it changed) and a
workflow's settings. The button that opens it names it in `data-dialog`, and may
name a section in `data-at`. The section shown is in the address after a `#`, and
a section with an address of its own is fetched when it is first shown. The size
is `small`, `large` or, without `data-size`, that of the project settings.

A worker's settings are saved from the bar at the bottom. A workflow's settings
have no bar: they are part of the workflow being edited, and the editor's own
**Save** keeps them.

## The list of runs

`/runs` lists the runs of every project, queued and running ones included, newest
first (by when the run was created), 50 to a page. A row has the status in words,
the issue key and title, project, agent, start (or queued) time, duration and the
tokens the agent reported. The whole row is one link to the run's page.

The status, agent and project filters are a plain `GET` form, so a filtered view
is its own address. No total is counted; **Newer** and **Older** move between
pages. The script re-reads `/runs/live` with the page's own query when a run
changes, and keeps the keyboard focus on the same run. The command search offers
the page because it copies the sidebar. The dashboard keeps its recent runs and
links here.

## Themes

Each person chooses on **Settings › Appearance** (`/settings/appearance`, also
in the menu under their name):

The look is the component library's own (Basecoat, the neutral black, white and
grey of shadcn): its variables `--background`, `--foreground`, `--card`,
`--popover`, `--muted`, `--muted-foreground`, `--border`, `--input`, `--ring`,
`--primary`, `--secondary`, `--accent`, `--destructive`, `--radius` and
`--sidebar*` decide colour, edges and corner size, in a light and a dark set,
from `assets/basecoat/basecoat.css`. `app.css` does not set them again, with two
exceptions: the library's dark set is copied under the system's dark setting (see
below), and the light `--muted-foreground` is `oklch(.5 0 0)` instead of the
library's `.556`, which is 4.4:1 on the library's own muted fill (text needs
4.5:1). The site's older short names (`--bg`, `--surface`, `--text`, `--border`,
`--danger`, `--radius-small` and so on) are only handles for those variables, so
the parts the library has no component for (board, workflow canvas, run chat,
dashboards, plain pages) follow the library's theme. What has no counterpart stays
the site's own: the status colours (`--success`, the search `--mark`, the graph's
boxes and the state colours of cards and chips), readable in both sets. Shadows
are the library's quiet one (`--shadow`).

Each person chooses on **Settings › Appearance** (`/settings/appearance`):

- a theme: `auto` (the default, follows the system between `light` and `dark`),
  `light`, `dark` or `aurora` (dark with an animated accent line). `graphite` is
  no longer different from `dark`: it is not offered, and a stored choice of it is
  drawn and shown as Dark;
- an accent colour for links, primary buttons and focus outlines: `pearl`, shown
  as **Neutral** (the default), is the library's own black and white and sets
  nothing; `iris`, `ember`, `lime`, `sky` and `rose` replace only the library's
  `--primary` and `--ring` (and what is written on a primary surface), a colour
  for dark pages and a darker shade of it for light ones, through `light-dark()`.
  A stored `iris` from before stays what the person chose; choose Neutral to get
  the library's own look.

The server writes the choices as `data-theme` and `data-accent` on the `html`
element, plus the library's `dark` class for `dark`, `aurora` and `graphite`
(which brings the library's own dark values), so nothing flashes on load. For
`auto`, `app.css` holds a copy of the library's dark set under
`prefers-color-scheme: dark`; `tests/contrast.rs` keeps the copy equal to the
library's. Signed-out pages use the `aurora_theme` and `aurora_accent` cookies,
which saving the form sets in that browser, else the defaults. The form works
without the script, and a choice then shows after **Save**.

Themes are picture cards: a small SVG board drawn by the server in each theme's
own colours (`fill` attributes, no inline style), with the name and a short
description. Accents are round swatches; each name is there for screen readers
and as a tooltip. Under both are real radio buttons, kept in the page but not
drawn, so the arrow keys work; the chosen one has a ring and a tick.

With the script, choosing a theme or an accent colour shows it at once on the
Appearance page. The script sets `data-theme`, `data-accent`, toggles the `dark`
class, and for a theme also the `color-scheme` meta tag (each theme's radio
button carries its value in `data-scheme`) and the aurora line. Nothing is kept
until **Save**: a page loaded without it shows the stored choice.

A previewed theme arrives as a 0.6 second wave of square tiles that starts where
the pointer was pressed, or at the chosen card when it was chosen with the
keyboard. The browser's View Transitions hold the old page while the script
grows the clip path of the new one, tile by tile (`theme-wave` on the root drops
the browser's own cross-fade). With `prefers-reduced-motion: reduce`, or in a
browser without View Transitions or `clip-path: path()`, the theme changes at
once. Accent colours never use the wave. A click made during the wave does not
reach the page (checked in Edge). No inline style or script is involved, so the
content security policy is unchanged.

On dark backgrounds an accent is the colour itself; on light ones, text and
controls use a darker shade of it (4.5:1 against the library's page, card,
popover, muted and secondary colours, and for white or near-black text on it;
checked in `tests/contrast.rs`). The font is the system's UI font stack
(`ui-sans-serif, system-ui, ...`); no font file is served and none is loaded from
elsewhere. Basecoat's look is set in Geist; showing it would need the Geist font
file (about 100 KB as one variable font) served from the site, which this change
does not add.

**Cancel** beside **Save** is the form's reset: it returns to the stored choice,
with the same wave when the theme changes back. After a save the Save button
reads "Saved" for 1.4 seconds. The ring of the chosen colour closes in, the
ticks pop up.

Cards that change place on the board (while dragged, after the "Move to column"
list, or by a live update) slide there. This and the theme wave are the two
things the script animates, and both do nothing with
`prefers-reduced-motion: reduce`. On a running card a ring pulses out of the dot
and a small spinner turns beside the run number; runs have no step list, so that
line stands for the step going on. Pages cross-fade into each other
(`@view-transition`; a browser without it changes page as before). The
dashboard's tiles and charts ease in when a page opens, not on a live update.

The CSS motion on overlays, presses, marks, tiles and pages is all inside one
`prefers-reduced-motion: no-preference` block (`tests/themes.rs` holds it there).
Command search and its backdrop, the user
menu and messages come and go briefly; board cards lift on hover; buttons, cards,
theme cards and swatches shrink a little while pressed. Dialog exits need
`transition-behavior: allow-discrete` and `overlay`; a browser without them closes
at once. The script only keeps a closed window's card, and a leaving message, long
enough to be seen going (`LEAVE_MS`).

`aurora` is the dark theme with a green, cyan and violet accent line. Text uses
the library's dark colours and never sits on that gradient. The gradient is on the
line under the top bar, progress bars and the chip of a running agent run; the
focus outline is the cyan of the gradient, whatever the accent, and a hovered
primary button gets a violet ring (an outline cannot take a gradient).
`tests/contrast.rs` checks the gradient along its whole length.

Cost when idle, checked by reading the code and by `tests/themes.rs`; processor
use in a browser has not been measured:

- No script moves it: no timer, no frame callback, no canvas. The preview on the
  Appearance page only adds or removes the line.
- One element moves, the 3px line, and only its `transform` changes. That needs
  no layout and no repaint.
- `steps(600)` over 60 seconds makes it change ten times a second, not on every
  frame.
- No `will-change` is set.
- Browsers stop CSS animations in hidden tabs. The line is part of the sticky
  top bar, so it is on screen whenever the page is.
- With `prefers-reduced-motion: reduce` the animation is removed and the
  gradient stands still.

## The run chat

The output of a run (the run's page, and the card page while a run is active)
is drawn as a chat. The items come from the server as plain fields
(`GET /api/v1/runs/{id}/transcript?view=session`, see docs/api.md); no JSON text
is shown anywhere except behind the **Raw output** switch, which shows the
frames as the process printed them.

- **The thread** fills the window under the top bar (the panel is as tall as
  the window; the thread is its one scroller, so the page itself has no second
  box inside the thread). It is a list (`ol`) in a labelled region; a polite
  status line says "The agent replied." or "n new steps." at most every five
  seconds, only while the reader is at the live edge, and when the run ends,
  instead of announcing every line.
- **Scrolling** follows shadcn's message scroller: the person's message is the
  scroll anchor (a new one settles near the top with the previous turn peeking
  above it, and the reply streams in below), the view follows the live edge
  only while the reader is there, any wheel, touch or scroll key lets go, and a
  round button ("Scroll to latest") appears while there is more below. The
  **Follow** box mirrors that state and can set it. A run that is over opens at
  its start.
- **Messages:** the person's prompt is a muted bubble on the right (clipped to
  eight lines with "Show all"), the agent's words are plain text on the left
  with the server's markdown. Code blocks of the agent get a header with the
  language and a copy button.
- **Steps** are one quiet line each in a Trace: an icon and a sentence
  (`Ran cargo test`, `Read issue AUR-1`, `Searched for “foo”` with `9 matches`).
  A line with detail is a button with a chevron; the detail opens below it, with
  a left border. Closed unless the call failed (`Failed to run …`, in the error
  colour, open); a line the reader opened or closed is never changed again, and
  nothing already drawn is rebuilt when more arrives. A call that is still
  running shimmers (not with reduced motion). Details are: the terminal (command
  and output) for Bash, a small diff for an edit, the written text, keys and
  values for other inputs and structured results, a table for a list of records.
  Thinking is a closed "Thought" line; hooks that follow each other and system
  lines are one quiet line each, grouped.
- **Other pieces:** the agent's task list is a Plan that is rewritten as it
  changes; a sub-agent is its own block with its task and what came back; a
  refused action and a usage limit are Confirmation blocks; the end of the run
  is a Context block (outcome, duration, turns, tokens, cost); the start of the
  session is a Checkpoint line.
- **Keyboard and screen readers:** the viewport is a focusable region; every
  fold is a real `button` with `aria-expanded` and `aria-controls`; the scroll
  button is out of the tab order and inert while it is hidden; icons are hidden
  from screen readers; each message says who spoke (`You:`, `Agent:`).

Text is only put in with `textContent`; the one thing parsed as markup is the
agent's markdown, which the server has already rendered with its safe renderer
(parsed inert). Nothing uses a font file, an image, a CDN or an inline style
(the scroller sets one height, its spacer's, through the style object, which a
`style-src 'self'` policy allows).

### Where each piece came from

The pieces are ported from shadcn/ui (https://github.com/shadcn-ui/ui, MIT
licence, "Copyright (c) 2023 shadcn"; the licence text is kept in
`crates/aurora/assets/chat/LICENSE.md`, and each derived file names it in its
first lines). The @shadcn/react package (0.3.1) declares the same licence and
has no separate licence file. React and Tailwind are not used: the markup is
built by `chat.js`, the rules are plain CSS on Basecoat's theme variables.

| File | Derived from |
|---|---|
| `assets/chat/message-scroller.js` | `packages/react/src/message-scroller`: `geometry.ts`, `use-message-scroller-controller.ts`, `use-message-scroller-commands.ts`, `use-message-scroller-refs.ts`, `stores.ts`, `components.tsx`, `types.ts` (modes, options, commands, constants and `data-*` attributes keep their names) |
| `assets/chat/chat.js`: Message, Bubble | `apps/v4/registry/bases/base/ui/message.tsx`, `bubble.tsx`; the person as `Message align="end"` with a `muted` Bubble, the agent as a `ghost` Bubble, as in `apps/v4/examples/base/chat-demo.tsx` |
| `assets/chat/chat.js`: Trace, TraceLine, TraceCollapsible | `ui/trace.tsx`, `ui/collapsible.tsx`; the pattern of `examples/base/trace-tool-calls.tsx` (consecutive steps are one Trace, text in between ends it) |
| `assets/chat/chat.js`: CodeBlock and its copy button | `ui/code-block.tsx` (`size="sm"`, wrapped, scrolling, a destructive variant, added and removed lines) |
| `assets/chat/chat.js`: Plan, Subagent, Confirmation, Context, Checkpoint | named after the examples of the same names in `apps/v4/examples/base` (`plan-*`, `subagent-*`, `confirmation-demo`, `context-demo`, `checkpoint-demo`), which compose the pieces above; they are drawn here from this server's own data with the same slot and variant conventions, and their source was not copied |
| `assets/chat/chat.css` | the class lists of the files above and `apps/v4/registry/styles/style-nova.css` (`cn-message`, `cn-bubble*`, `cn-trace*`, `cn-code-block*`, `cn-message-scroller-content`), translated to plain CSS |

Changes from the originals: no React (closures hold the state the refs held);
the scroller publishes state to plain callbacks instead of external stores; rows
marked `data-message-scroller-transient` (the "Working" line) count for the
height but not as turns; the content list keeps its list role (`ol`) and a
separate polite status line replaces `role="log"`; the shimmer and the bottom
fade are written in CSS; the names of the slots (`data-slot="trace-line"` and
so on) are kept so the two can be compared.

## Component library

The ready-made components come from Basecoat (https://github.com/hunvreus/basecoat),
a plain HTML, CSS and JavaScript port of shadcn/ui. Version 1.3.0, MIT licence;
the licence text is kept in `crates/aurora/assets/basecoat/LICENSE.md`. The
stylesheet also carries Tailwind CSS's MIT notice in its first line.

What is vendored, all taken from the `basecoat-css` 1.3.0 package, served from
this server and embedded in the binary like the other assets:

- `basecoat/basecoat.css` is the package's prebuilt `dist/basecoat.cdn.min.css`
  with the two `@layer base` blocks removed (Tailwind's reset and the
  library's `*`, `html` and `body` rules). Without them the library cannot
  change how existing pages look; only elements that carry its classes are
  affected. Everything else is unchanged.
- `basecoat/basecoat.js` is the package's minified `basecoat.js`,
  `dropdown-menu.js`, `tabs.js`, `popover.js` and `toast.js`, joined in that
  order. None needs Alpine.js, another framework or a runtime library; they
  are plain scripts that start on page load and watch the page for added
  elements, so content redrawn by `app.js` is picked up. The other components
  of the package (select, combobox, command, chart, carousel, sidebar, drawer,
  input-otp, range, code-block) are left out; dialogs, tooltips, accordions
  and alerts are styles only.

To update, take the same files from a newer package, repeat the two steps
above and change the version here.

The library reads its own variables (see "Themes"); `app.css` no longer maps
the site's tokens onto it, the site's tokens are handles for the library's. The
site's rules are not in a cascade layer and the library's component rules are,
so where both style an element the site wins. Plain `button`,
`input`, `select` and `textarea` rules in `app.css` therefore still apply to
elements that also carry a library class. Moving a page to the library means
removing those site rules for the elements that change, not adding classes: the
plain `button`, `input`, `select`, `textarea`, checkbox and `summary` rules now
apply only to elements without `btn`, `input`, `select` or `textarea` (written
with `:where`, so their specificity is unchanged), and the old `.badge` rule is
gone.

No font file is served; the library's font stack names Geist, and the site
replaces `--font-sans` with the system stack, so the system's UI font is used.

### Where the library is used

In this version the library's classes are on: the card page and the run page
(buttons, fields, selects, checkboxes, the `agent` badge, the message after a
save as an `alert`, the "Add a link" and "Declare areas" folds as outline
`summary` buttons), the board (add-issue form, project tools, pinned notes, card
panel), the agents page and an agent's page (every form field, buttons,
the override and preview forms) and the API keys page. The run's output view
(the chat, see "The run chat") uses the library's `btn` for "Show all", the
copy button and the scroll button; everything else in it is ported from
shadcn's chat and styled on the library's variables.

Buttons are `btn` with `data-variant` `primary` (the one main action of a
form), `outline` (the rest) or, for a destructive action, `outline` together
with the site's `danger` class (red text and edge, as before); fields are
`input`, `select` and `textarea`. Library controls are at least `--target`
tall (36px, 44px where a pointer is a finger); a checkbox is 22px and its label
is the touch target. The library gives an element `display` inside a layer, so
`hidden` on a `btn` is restored by one rule that comes after it.

Class names the library and the site both use are put back to the site's
meaning in `app.css`: `empty` (plain text, not the library's dashed box),
`card` (a board card; the library's overflow, font size and line height are
reset), `field` (no gap between label and control) and `chart` (an SVG that
keeps its own proportions). A new class name should be checked against the
library's before it is used.

Kept as the site's own, not moved: the windows and the command search
(`dialog`, with their own focus handling), the user menu, the
board's "Move to column" list and "Move" button (see-through list over the
card), the variable chips of the prompt editor, status chips (the library has
no equivalent of their meaning), toasts (built by `app.js` and tied to its
redraws; not switched to the library's), tabs and tooltips (the site has none on these pages; the sidebar names are a
CSS tooltip). The shell uses the library too: Search, the user menu's button
and entries and the phone menu are `btn`s. Sign-in, setup, the message pages
(including "Not found") and the project list use `input`, `label`, `btn` and
the library's `empty` (a header and a section; the site's plain-text `empty`
applies only to an element without a `header` child). The frames
(`card-form`, `project-list`) stay the site's own, drawn with the library's
colour variables, because the library's `card` is the site's board card. Pages
not moved: search,
initiatives, documents, ideas and graph, areas, automations, workflows,
webhooks, contexts, dashboards, notifications, appearance, the list of runs
and the pages beside them. They still work, since the plain rules apply to
them as before; they carry no library class.

Measured in headless Edge at 360, 390, 768 and 1280px wide, light and dark
(touch emulation under 1000px), on the card page, a run page, the board, the
agents page, an agent's page and the API keys page: no page wider than the
window, no control under 44px high where touch is on (checkboxes are measured
by their label), no script error. How the pages look still needs a person.

## Search and the card page, in library elements

The search page's fields, selects, checkbox and buttons are the library's
(`label`, `input`, `select`, `btn`); the kind and state words (Issue, Comment,
Document, Archived, Identifier match, a linked card's column) are `badge`s, red
(`destructive`) for archived, blocked and removal; the empty and refused states
are the library's `empty` and `alert`. The card page's crumbs are the library's
`breadcrumb`. Links that are badges, crumbs, linked and child cards and the
"Touches" link get a 44px target where a pointer is a finger. A
result is a framed list item (`search-hit`) in the library's colours, not a
library `card`, whose name the board's card already uses. Label chips and the
state chips of board cards stay `chip`, as the board and other pages share them.

## Documents, initiatives, workflows, runs and the dashboard, in library elements

On these pages the fields, selects, textareas and buttons are the library's
(`label`, `input`, `select`, `textarea`, `btn`: primary for the one action of a
form, outline for the rest, `btn danger` for archive, delete and unlink). The
crumbs of the document, revision, history and workflow pages are the
library's `breadcrumb`. The status words (a run's status and outcome, an
initiative's status, "current", "archived", a workflow's version, a linked
initiative, an issue's column on an initiative) are `badge`s: a run that is going
on is `primary`, a failure is `destructive`, a run that waits or was stopped is
`outline`, the rest `secondary`; the word always says which. The sentences for
"nothing here" on the document tree, a document's body, sub-documents and links,
the initiative list and its issues, the runs list, the dashboard's sections and
the workflow list are the library's dashed `empty` box (`empty_box` in
`pages/forms.rs`), with less padding than the library's 48px, and less again up
to 480px. The lists and the section frames stay the site's own (`doc-tree`,
`links-list`, `run-index`, `dash-section`, `tile`), in the library's colours. They are not library
`card`s or `table`s: a document tree and a run row are lists of links, and the
board's card already uses the name `card`.

Own glue on purpose: the workflow canvas and its toolbar rows (`wf-canvas`,
`wf-view`), the on/off `switch` of a workflow (a submit button, so it works
without script), the charts of the dashboard and the "No nodes yet." line inside
the canvas. `.chip-archived` is gone from the stylesheet. The run chips are
`badge`s now (see below).

Measured in headless Edge at 360, 390, 768 and 1280, light and dark, with touch
on below 800: `/dashboard`, `/runs`, the documents list, a document (with and
without text, and with a long title), its history and a revision, the
initiatives list and an initiative, and the workflow list, editor and import
page. Not measured: a real phone, and the pages with data these views did not
show (a workflow with nodes, a long run list).

## Agents, keys, named dashboards, appearance and the run chips, in library elements

The agent list and page (fields, the prompt section, run-now, the queue panel,
the housekeeping lists), the keys page, the named dashboards (`/dashboards` and
a dashboard), the Appearance page and the project tools under the board use the
library's `label`, `input`, `select`, `textarea`, `btn` (primary for the one
action of a form, outline for the rest, `btn danger` for the destructive ones),
`breadcrumb`, `alert` (a widget or a dashboard that cannot be shown is the
destructive `alert`) and the dashed `empty` box (`empty_box`). Checkbox rows are
a `label` with the site's `check` class (the row keeps its 44px height).

The status words are `badge`s: "disabled", the scope of a key and "from
extension" are `secondary` or `outline`, "revoked" and "folder missing" are
`destructive`. The run chips on the run page, the issue's run list, the agent's
queue, the notifications list and the run list use one mapping (`run_variant`):
running is `primary`, a failure is `destructive`, a run that waits or was
stopped is `outline`, the rest `secondary`. The word always says which. The
workspace chip is `destructive` when a kept copy has no changes, `secondary`
otherwise. A running run keeps the aurora theme's gradient underline
(`.badge[data-status="running"]`).

Gone from the stylesheet: `chip-run`, `chip-outcome` and `chip-worktree`. The
general `chip` and its variants stay: the board's cards (type, label, blocked,
initiative), the contexts, ideas, automations and webhooks pages and the
progress bars still use them.

What `app.css` holds now is glue and special views: the layout of the shell, the
board and its card panel, the workflow canvas, the run chat's host, the
dashboard's charts and tiles, the theme cards and the aurora theme, plus the
rules of lists and sections that the library has no element for (`doc-tree`,
`run-index`, `agent-list`, `rule-card`, ...), all on the library's variables.

Not moved (not part of this change): the contexts, ideas, automations and
webhooks pages, and the issue page's edit form and link/comment forms, which
still use the plain `label`, `chip` and `button.primary` rules.
