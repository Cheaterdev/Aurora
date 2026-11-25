# Interface notes

An audit of the web interface, read from the code and the stylesheet. Rows marked
"open" are not done yet.

| Area | Finding | Result |
| --- | --- | --- |
| Tokens | Colours, radii, gap, shadow and target size are custom properties on `:root`, with a dark override. | Already in place. Spacing and type scales are not yet tokens (open). |
| Contrast | Accent text on the page background was 4.25:1 in light; control borders were about 1.4:1. | Accent darkened; new `--control-border` token for buttons and fields. `tests/contrast.rs` checks every text, accent, danger, success, focus and control-border pair in light and dark. |
| Focus | One global `:focus-visible` outline of 3px in `--focus`. | Kept; contrast of `--focus` against surface and background is tested. |
| Skip link, landmarks, `lang`, viewport | Present on every page through one layout. | Kept; asserted in `tests/pages.rs`. |
| Navigation | The current section was not marked. | `aria-current="page"` on the main and project nav, with bold underline (not colour alone). Asserted. |
| Project nav on narrow screens | Links past the edge were clipped. | The bar now scrolls horizontally. |
| Page titles | Each page sets its own title. | Uniqueness across the main pages asserted. |
| Runs | Reached from issues and agents, not from the nav. | Left as is (open: decide whether runs need a nav entry). |
| Forms | Fields have labels; errors are shown at the top of the form. | Inline per-field errors, error summary, required/optional markers and submit-disable are open. |
| Empty states | Search has one; other lists not audited page by page. | Open. |
| Narrow screens | Table scroll wrappers and 44 px targets not audited page by page. | Open. |
| Flash messages, relative times | Not audited. | Open. |
