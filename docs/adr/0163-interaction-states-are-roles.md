# 163. Interaction states are roles

Status: accepted. Amends [ADR 0050](0050-the-shell-is-a-tinted-solid.md) ("states past container-high are not roles yet") and [ADR 0156](0156-directional-pane-light-and-circular-fillets.md) only in where the ring's width is named.

## Context

The pane's material was one system, but what a target looks like when the pointer is over it or when it is chosen was not: Settings built its hover washes inline in a view file, the Launcher and the Media Surface each painted "selected" with a different container step, and the keyboard ring's 2 px width was declared twice (`src/surfaces/mod.rs`, `src/settings/view/controls.rs`). A failure had four inks across Surfaces. Nothing could be reviewed or tested as one grammar.

## Decision

- `ThemeRoles` gains two derived states, each a wash over whatever ground the target already sits on: `hover()` is `on_surface` at 7%, `selected()` is `primary` at 16% (`src/theme.rs`). They are roles, not new settings, and they add no field to the struct.
- `theme::stroke::RING` (2 px) is the one width of the keyboard ring; the Island's Surfaces and Settings both use it. The ring's color stays the Island's `on_surface` and the window's `roles.ring()`.
- Settings' hover wash, the Launcher's chosen row and the Media Surface's chosen chip use the roles. A failed copy, wallpaper set or emoji copy is drawn in the signal `critical`, as the Launcher already drew a failed press.
- The grammar and what is still missing from it are written in `docs/design-language.md`.

## Consequences

- One place defines what "hovered", "chosen" and "failed" look like; a Surface adopts them by calling the role. Contrast of every wash against every ground, and of the text over it, is tested in `src/theme.rs`.
- No visual value is deleted that a Surface relied on: the washes are close to the mixes they replace, and the selected ground now follows the accent rather than a neutral container step.
- Held ("pressed") ink still has no role: the Island's press feedback is its 4% swell (ADR 0159).
- Hover is still only wired in Settings and the Dock; giving Island Surfaces hover needs per-Surface pointer state and is not part of this decision.
