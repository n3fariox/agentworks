# UI Style Guide

Conventions and visual standards for Agentworks browser surfaces (`web/shell.css`, `web/style.css`, `web/workspace.css`).

## Core principle: visible interactive affordances

Interactive actions inside cards, notices, banners, queues, and toolbars must look like **buttons**, never plain or invisible linked text.

- **Use `.settings-action`** for secondary actions in cards, notices, queues, dialogs, and settings panels.
- **Avoid `.text-button`** for actionable controls inside cards, notices, or queues—`.text-button` is borderless muted text (`background: transparent; border: 0; color: var(--muted)`) and reads like passive text rather than a clickable control. Reserve `.text-button` only for low-emphasis header/breadcrumb/disclosure chrome where surrounding context already signals clickability.

## Color tokens

Defined on `:root` in `web/shell.css` (dark theme only):

| Token / Surface | Hex | Usage |
| --- | --- | --- |
| `--bg` | `#101214` | Primary page & composer wrapper background |
| `--panel` | `#17191c` | Sidebars, dialogs, elevated panels |
| `--border` | `#292c30` | Default hairline borders and dividers |
| `--text` | `#e7e9ed` | Primary body copy and button labels |
| `--muted` | `#8a909b` | Secondary metadata and hints |
| `--accent` | `#b9adff` | Primary CTA fill, active borders, focus rings |
| `--green` | `#8dc5a5` | Connected/allowed positive states |
| Card surface | `#171a1e` / `#32343c` border | `.notice-card`, `.tool-card` |
| Secondary button | `#252830` / `#3a3d45` border | `.settings-action` (hover `#2d3039` / `#555966`) |
| Danger button | `#2a2023` / `#5e3b42` border / `#ef9fa6` text | `.settings-action.danger` (hover `#372529` / `#80505a`) |
| Warning surface | `#242119` / `#6a563a` border / `#e1c18d` text | `.notice-card.notice-warning` |
| Error surface | `#261c20` / `#633b40` border / `#e8a1a5` text | `.error-card`, `.notice-card.notice-error` |

## Typography & radii

- **UI sans:** `Inter, ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif`, `14px` base.
- **Monospace:** `ui-monospace, SFMono-Regular, Menlo, monospace` (`11px–12px` for code, paths, badges).
- **Corner radii:** `7px` for buttons and inputs, `8px` for cards (`.notice-card`, `.tool-card`, `.input-queue`), `12px` for the composer (`#composer`) and popovers.

## Button hierarchy

1. **Primary CTA (`.primary`)**
   - Accent fill (`var(--accent)`), dark label (`#211b36`), `font-weight: 600`, `border-radius: 7px`.
   - Use for the single main forward action in a form, dialog footer, or composer send button (`#send`).
2. **Visible secondary button (`.settings-action`)**
   - Filled dark surface (`#252830`), visible `1px solid #3a3d45` border, `var(--text)` label, `7px` radius.
   - Default padding `10px 14px` (`13px` text) in settings/dialogs; compact padding `7px 12px` (`12px` text) inside `.notice-actions` and `.input-queue`.
   - Use `.settings-action.danger` for destructive actions (e.g. removing queued items, deleting resources).
3. **Icon buttons (`.icon-button`, `.composer-more`, `.composer-attach`)**
   - Square or compact buttons with clear hover background and `aria-label`.

## Cards and inline notice actions

Inside `.notice-card` and `.input-queue`:

- Keep copy crisp (`margin: 0; line-height: 1.5`) with readable contrast (`#d5d9e2` for actionable notices).
- Place buttons in a wrapped action row (`.notice-actions`: `display: flex; flex-wrap: wrap; gap: 8px; margin-top: 10px`) using `.settings-action` so actions never run together as plain text links.

## Responsive & accessibility rules

- **Touch targets:** Interactive controls on coarse pointers (`@media (pointer: coarse)`) and mobile action rows use `min-height: 44px`.
- **Breakpoints:** Tablet/compact navigation at `max-width: 800px`; mobile single-column layout and `16px` form inputs (preventing iOS auto-zoom) at `max-width: 650px`.
- **Focus visibility:** All buttons and links keep `outline: 2px solid var(--accent)` on `:focus-visible`.
