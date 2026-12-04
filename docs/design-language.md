# Kanade design language

What the shell looks like, how it moves and how a target answers the pointer and the keyboard. Tokens
live in `src/theme.rs`; the geometry and the springs of the Island in `src/island/`; the decisions are
in `docs/adr/`. This page is the current state, not a plan: an item marked **staged** is not built.

Domain terms (Island, Surface, Sub-surface, Satellite, Banner, OSD, Desk) are defined in `CONTEXT.md`.

## Identity

Quiet computing. The shell is one object that is always where you look: the Island, one per monitor,
hanging from an output edge. It is small when nothing happens, grows only for what it shows, and goes
still the moment nothing moves. Everything else (Surfaces, Satellites, Banners, the OSD, the Dock, the
Desk) is a form of the same object or a face hung from it, drawn with the same pane, the same corners
and the same springs.

The look is a tinted solid, not a picture of the desktop. Nothing samples what lies behind a pane
(ADR 0121), so a Surface reads the same over a terminal, a video or a wallpaper.

## Space

| layer | what it is | where |
|---|---|---|
| Island | the single surface on one monitor; Rest, Compact, Split, Peek, Tray or Expanded(Surface) | `src/island/` |
| Surface | the full interactive content of an Expanded Island: 21 kinds, Media to Auth | `src/surfaces/` |
| Sub-surface | a level inside a Surface, left by a back control or Escape | `src/surfaces/pad.rs`, `ring.rs` |
| Satellite | a small secondary mark beside the body, at most `SATELLITES` (2), the rest a count | `src/island/satellites.rs` |
| Banner | a notification card in its own Top-layer window, hanging from the Island | `src/banners/` |
| OSD | a level or mode shown as a Transient Activity, morphing the Island itself | `src/view/status.rs` |
| Dock | the apps' plate, which can merge into the Island's own pane | `src/dock.rs`, `src/merge.rs` |
| Desk | plain-text faces on the desktop, one window per monitor | `src/desk.rs` |

The Island's canvas is fixed around the largest body and the output: a morph moves the body inside
it, never the window (ADR 0030). The body hangs `TOP` (8 px) off its edge. Height is the content's,
width makes room first.

Foreground is the body's content; the pane is its ground; the shadow is the only depth below it.
A Banner is in front of the desktop but behind nothing of the Island's; the OSD is the Island. The
Dock merged with the Island is one pane, one outline, one shadow (`merge.rs`).

## Material

**Finishes** (`appearance.finish`, `look::Finish`): `tinted-solid` (default), `paper`, `blur`.

- The ramp is built in OKLCH from the wallpaper's Matugen source (`src/theme/tint.rs`): surface
  L 0.16 / C 0.05, container one step up, container-high two, near-white text, one accent. Chroma
  scales with the source's own.
- `paper` is the light ramp with dark ink; `blur` is the compositor's blur under a translucent fill
  (ADR 0057), falling back to the solid of its tone where the compositor cannot blur.
- Signal colors (privacy, capture, warning, critical) keep fixed hues; the tint never reaches them.

**A pane** is drawn by `src/pane.wgsl`: one continuous rounded rect, or two united with a circular
fillet (ADR 0156),

- a fill a hair lighter at the top, reached 70% of the way down;
- a 1 px top light edge and a 1 px rim, both weighted by one fixed top-left light against the
  distance field's normal;
- for a translucent pane, an inner bevel.

**Shadow** is a clock-free signed-distance Gaussian (`src/shadow.rs`): ambient blur 12 / drop 4 at
alpha 72, contact blur 3 / drop 2 at alpha 44.

**Corners** are continuous (`crates/runtime/src/graphics/continuous.rs`), smoothing 0.72 clamped to
the room on each edge. Pills are half their height; cards 16; rows 12; a Surface's body 32.

## Motion

One closed-form damped spring, `Spring<N>` (`src/island/motion.rs`). A *response* is the time in
which 95% of a move is covered (`w = 4.744 / response`); a *damping ratio* below 1 overshoots.
Time is always passed in; the Arbiter never reads a clock.

- Damping presets (`appearance.motion`): bouncy 0.72, smooth 1.0, snappy 0.86, playful 0.56.
- The body's width, height and radius are separate springs paced `0.85, 1.0, 1.15`: width makes
  room, height reveals content, corners finish the silhouette. Content follows one monotonic phase.
- Closing derives quieter damping (`1 - (1 - d) * (0.06 / 0.28)`, 0.94 at the default) and runs a
  shallow waist then a settle prepared at its exact deadline.
- Every leg starts at the sampled position and velocity: an interruption or reversal never jumps.
- Reduced motion snaps geometry and keeps one 80 ms fade (`REDUCED_FADE`).
- Responses: expand 144 ms, surface change 176 ms, collapse 144 ms, hover delay 120 ms, grace
  250 ms, press swell 90 ms, Satellite 180 ms (`src/island/service.rs`, `satellites.rs`).

Motion communicates: a Surface replaces another in the longest response; anything smaller collapses;
Satellites come out from under the body and tuck back; a Split's segments slide through a swap; a
press swells the body 4% without moving the window or the input region (ADR 0159).

## Interaction states

The grammar, and where each state lives today:

| state | meaning | implementation |
|---|---|---|
| rest | nothing asked | the roles themselves |
| hover | the pointer is over a target | `ThemeRoles::hover()`; used by Settings and the Dock, **staged** for Island Surfaces |
| pressed | a target is held | the Island's body swell (motion); no held ink yet |
| focused | the keyboard ring is on it | 2 px `theme::stroke::RING`, `on_surface` on the Island, `roles.ring()` in Settings |
| selected | a row, chip or page is chosen | `ThemeRoles::selected()`; Launcher result rows, Media chips |
| disabled | it has nothing to do | `theme::DISABLED` opacity (0.35) |
| loading | work is under way | `src/surfaces/state.rs::block` |
| empty | there is nothing to show | `src/surfaces/state.rs::block` |
| error | it failed | the signal `critical` ink (`theme::signals()`) |
| interrupted | a form is leaving as another arrives | the content crossfade; pointer input only at half opacity |

Rules:

- Every target in a Surface and its sub-surfaces is a key away; the ring is one mark, not one per
  Surface (`src/surfaces/ring.rs`).
- A state wash is a role over the ground, never a literal: `hover` lifts, `selected` takes the
  accent. Each keeps text contrast (tested in `src/theme.rs`).
- Disabled is opacity, not a color: "can't" must read as the same control, quieter.
- Content takes pointer input only once its displayed opacity is at least half.

## Type, corners, spacing

Text: 12 label-small, 13 label, 14 body, 15 body-large, 16 title, 17 title-large, 44 display;
weights 500 and 600 (`src/theme.rs::text`). Space: a Surface insets 20 from the body's edge, and no
target is smaller than 24. Radius: hairline 1.5, art 6/9/10, row 12, card 16.

## Staged

Recorded here so the next change starts from the truth, not from a redesign of what already works:

1. Hover in Island Surfaces: no Surface registers `on_hover` today; Settings and the Dock do.
2. Calendar's agenda state keeps its own column: it lays out two pills under the line, where the
   shared block centers an icon, a title and a detail.
3. Notifications already keeps a `Ring<At>`; only its grid mapping (`At::place`) is its own,
   because its rows are cards, stacks, heads and actions rather than one kind of row.
4. One motion token set: the Banner, Dock, autohide and Satellite responses drift from the
   Island's.
5. Reduced motion on a reload: a motion already under way keeps its own timings by design
   (`IslandService::retime`); only the next one takes the new mode.
