use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use kanade_runtime::queue::Nudge;
use kanade_runtime::service::Service;
use kanade_runtime::{Keyboard, Monitors};

use super::activity::{
    Activity, Detail, Frame, Id, Interrupt, Kind, Lifetime, Priority, Scope, Track,
};
use super::arbiter::{self, Arbiter};
use super::command::Command;
use super::fade::{Crossfade, Dissolve};
use super::geometry::{self, Canvas, Hang, Holds, Shape, Sizes, TimePeek};
use super::motion::{Body, CRITICAL, Mode, Spring};
use super::presentation::{
    Content, Input, LauncherStyle, Presentation, Presentations, Prior, Segment, Surface,
};
use super::satellites::{Mark, Satellites};

// how long a morph takes, by what it changes, see `response`: 0.8 of 180, 220 and 180 ms
const EXPAND: Duration = Duration::from_millis(144);
const SURFACE_CHANGE: Duration = Duration::from_millis(176);
const COLLAPSE: Duration = Duration::from_millis(144);

// a pointer resting on a Compact island for 100-140 ms peeks
const HOVER_DELAY: Duration = Duration::from_millis(120);

// pointer out collapses after 200-300 ms, back in before that keeps the island open
const GRACE: Duration = Duration::from_millis(250);

// a little past the target and back, like macOS's island
const DAMPING: f32 = 0.72;

// a left press swells the body this much over its resting size, on a short critical spring
const PRESS_SCALE: f32 = 1.04;
const PRESS: Duration = Duration::from_millis(90);

// the island's motion and pointer timings; the defaults are the constants above
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timings {
    pub motion: Mode,

    // the body axes' damping ratio, `motion::CRITICAL` never passing the target
    pub damping: f32,

    pub expand: Duration,
    pub surface_change: Duration,
    pub collapse: Duration,
    pub reduced_fade: Duration,
    pub hover: Duration,
    pub grace: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            motion: Mode::Spring,
            damping: DAMPING,
            expand: EXPAND,
            surface_change: SURFACE_CHANGE,
            collapse: COLLAPSE,
            reduced_fade: super::motion::REDUCED_FADE,
            hover: HOVER_DELAY,
            grace: GRACE,
        }
    }
}

impl Timings {
    // a new track dissolves in about as long as a Surface takes to replace another
    pub fn track_change(&self) -> Duration {
        self.surface_change
    }

    // reduced motion uses one short fade instead of the shape's normal transition response
    pub fn for_motion(&self, response: Duration) -> Duration {
        if self.motion == Mode::Reduced {
            self.reduced_fade
        } else {
            response
        }
    }

    fn closing_damping(self) -> f32 {
        1.0 - (1.0 - self.damping) * (0.06 / 0.28)
    }
}

/*
 * an island opened without a press holds the keyboard until it collapses, so it collapses on
 * its own after this unless the pointer comes onto it. Only keys the open Surface consumes
 * restart it (`attend`): someone typing into a window who missed the island would hold it forever
 */
const HOLD: Duration = Duration::from_secs(5);

/*
 * niri drops toplevel focus when the layer takes the keyboard, and does not put it back when the
 * layer lets go. The restore waits past the next frame, so the keyboard commit has landed, and
 * tries once more in case the first request raced that commit
 */
const RESTORE_AFTER: Duration = Duration::from_millis(80);
const RESTORE_TRIES: u8 = 2;

/*
 * a deadline change nudges listen(), which otherwise sleeps until the next deadline;
 * one pending nudge is enough, since listen() reads every deadline again when it wakes
 */
static NUDGE: LazyLock<Nudge> = LazyLock::new(Nudge::new);

// the one runtime-facing piece of island/: owns the Arbiter and per-monitor Presentation
pub struct IslandService {
    // by monitor name, from the first input or focus on it
    islands: HashMap<String, Island>,

    /*
     * every island not in `islands`: unfocused while niri names the focused output, which it
     * touches, and never raised, so they all show one Frame and morph as one
     */
    untouched: Island,

    arbiter: Arbiter,

    presentations: Presentations,

    // from niri; none while unknown or without niri, which counts every monitor as focused
    focused_output: Option<String>,

    // Confirmed compositor focus, without the remembered output used for navigation.
    confirmed_output: Option<String>,

    // from `retime`, else the defaults
    timings: Timings,

    /*
     * a left press's swell, from rest at 1.0; one press at a time, scoped to the monitor holding
     * or settling the swell
     */
    press: Spring<1>,
    pressed_on: Option<String>,

    // from `resize` and `fit`, else the defaults: how large each body grows (ADR 0030)
    sizes: Sizes,

    // an AutoExpand's Surface open, until it gives the islands back or the user takes them
    auto: Option<Auto>,

    // Offline inspection uses the same policy and motion without starting runtime Services.
    isolated: bool,
    progress: HashMap<Id, Vec<Progress>>,
}

struct Progress {
    serial: u32,
    amount: Spring<1>,
    mode: Mode,
}

fn progress_target(activity: &Activity) -> Option<(u32, u16)> {
    match activity.detail() {
        Detail::Live(job) => job.progress.map(|amount| (job.serial, amount.min(1000))),
        Detail::Volume(volume) => Some((0, u16::from(volume.percent.min(100)) * 10)),
        Detail::Brightness(percent) | Detail::Keyboard(percent) => {
            Some((0, u16::from((*percent).min(100)) * 10))
        }
        _ => None,
    }
}

// what an `Interrupt::AutoExpand` opened, and what it puts back at `until`
#[derive(Debug)]
struct Auto {
    // the island it opened on
    monitor: String,

    until: Instant,

    prior: Prior,

    // the islands that held the keyboard before, so hold it again once restored
    held: Vec<String>,
}

#[derive(Clone, Default)]
struct Island {
    // the pointer is in the input region and has not pressed Escape, so a press can take focus
    armed: bool,

    // opened without a press (IPC, keybind), so OnDemand never got focus; held until collapse,
    // since niri drops the focus on any switch to OnDemand, even right after a press
    held: bool,

    // the toplevel focused when the pointer entered, before OnDemand dropped it; none if nothing was
    hover_focus: Option<Option<u64>>,

    // the toplevel focused when this Surface took the keyboard; the outer Option is whether it took one
    stolen: Option<Option<u64>>,

    // focus this once the layer has let the keyboard go, if the user has not focused another toplevel
    restore: Option<Restore>,

    // the pointer is in the input region
    inside: bool,

    /*
     * the visit the island waits on, as `kanade dmenu` does and the first-start tour (ADR 0123):
     * neither the hold nor the grace collapses it
     */
    waits: Option<u64>,

    /*
     * the small form a morph took from under the pointer, its area held in the input region until
     * the pointer is over the body it heads for or leaves, so a body growing elsewhere along a side
     * edge (Peek, Tray) never leaves a still pointer out
     */
    under: Option<Shape>,

    // when a collapse to Rest has faded the Surface out, so its freed heap can be trimmed
    release_at: Option<Instant>,
    departure_at: Option<Instant>,
    compact_from: Option<f32>,

    // none until the first morph; each body axis keeps its own position and velocity
    shape: Option<Body>,

    // content follows the body's monotonic phase while geometry may overshoot
    content: Crossfade<Content>,

    // the track the content shows, while it is a Media Activity's, dissolving to each new one
    track: Option<Dissolve<Track>>,

    // beside the body, coming out from under it and tucking back
    satellites: Satellites,

    // a Split's segments trading places, from 1 where they stood to 0 where they are now
    swap: Option<Spring<1>>,

    // the segment of the body under the pointer, the one a hover, click or right click acts on
    segment: Segment,

    // what the pointer started: a Peek after the hover delay, or a collapse after the grace
    due: Option<Due>,
}

// a toplevel to focus again after a Surface that took the keyboard collapses
#[derive(Debug, Clone, Copy)]
struct Restore {
    at: Instant,
    id: u64,
    left: u8,
}

// an input the island gives itself at `at`, unless something else happens first
#[derive(Debug, Clone, Copy, PartialEq)]
struct Due {
    at: Instant,
    input: Input,
}

impl Due {
    // still meaningful for the island in this Presentation
    fn applies(self, presentation: Presentation) -> bool {
        matches!(
            (self.input, presentation),
            (
                Input::Hover(_),
                Presentation::Rest | Presentation::Compact | Presentation::Split
            ) | (Input::Unhover, Presentation::Peek | Presentation::Tray(_))
                | (Input::Collapse, Presentation::Expanded(_))
        )
    }
}

impl Service for IslandService {
    fn new() -> Self {
        let timings = Timings::default();

        Self {
            islands: HashMap::new(),
            untouched: Island::default(),
            arbiter: Arbiter::default(),
            presentations: Presentations::default(),
            focused_output: None,
            confirmed_output: None,
            timings,
            press: Spring::new([1.0], timings.motion),
            pressed_on: None,
            sizes: Sizes::default(),
            auto: None,
            isolated: false,
            progress: HashMap::new(),
        }
    }

    const LISTENS: bool = true;

    /*
     * sleeps until the next deadline or a nudge, so an idle island never wakes;
     * a nudge sent between the read and the wait is still queued, so the wait never misses it.
     * A panic here listens again after 5 s: the runtime restarts every Service's listen
     */
    fn listen() {
        let receiver = NUDGE.receiver();

        loop {
            // no deadline waits forever, recv_timeout falls back to recv on overflow
            let wait = Self::read().next_wake().map_or(Duration::MAX, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            });

            if receiver.recv_timeout(wait) != Err(RecvTimeoutError::Timeout) {
                continue;
            }

            let now = Instant::now();

            // Write cannot be made quiet from here, so only write when something falls due
            if Self::read()
                .next_wake()
                .is_some_and(|deadline| deadline <= now)
            {
                Self::write().expire(now);
            }
        }
    }
}

impl IslandService {
    // A directly owned replay, with synthetic focus and no runtime Service reads or focus effects.
    pub(crate) fn for_inspection(timings: Timings, hang: Hang, now: Instant) -> Self {
        let mut island = Self::new();
        island.isolated = true;
        island.timings = timings;
        island.sizes.hang = hang;
        island.set_niri(Some("inspection".into()), false, now);
        island
    }

    // Deadlines run at their own instant, so sampling frequency cannot change a replay.
    pub(crate) fn advance_inspection(&mut self, now: Instant) {
        debug_assert!(self.isolated);
        while let Some(due) = self.next_wake().filter(|due| *due <= now) {
            self.expire(due);
        }
    }

    pub fn presentation(&self, monitor: &str) -> Presentation {
        self.presentations.get(monitor)
    }

    // for motion outside the island, like the Media Surface's own dissolve
    pub fn timings(&self) -> Timings {
        self.timings
    }

    // the config's timings, at start and on each reload; a motion under way keeps its own
    pub fn retime(&mut self, timings: Timings) {
        self.timings = timings;
        let now = Instant::now();

        // a reload across reduced motion puts the swell at rest rather than carrying a target the
        // new mode cannot show, so turning motion on or off never jumps
        if self.press.mode() != timings.motion {
            self.press
                .aim([1.0], timings.for_motion(PRESS), timings.motion, now);
        }

        self.follow_progress(now);
    }

    /*
     * a left press swells the island a little and the release settles it back, on a short
     * critically damped spring. A press already headed where it asks is not written again, since
     * a write wakes every window. Reduced motion never swells
     */
    pub fn set_pressed(&mut self, monitor: &str, pressed: bool, now: Instant) {
        if pressed {
            if self.pressed_on.as_deref() == Some(monitor) && self.press.target() == [PRESS_SCALE] {
                return;
            }
            if self.pressed_on.as_deref() != Some(monitor) {
                self.press = Spring::new([1.0], self.timings.motion);
                self.pressed_on = Some(monitor.to_owned());
            }
            self.press.damp(CRITICAL);
            self.press.aim(
                [PRESS_SCALE],
                self.timings.for_motion(PRESS),
                self.timings.motion,
                now,
            );
        } else {
            if self.pressed_on.as_deref() != Some(monitor) || self.press.target() == [1.0] {
                return;
            }
            self.press.damp(CRITICAL);
            self.press.aim(
                [1.0],
                self.timings.for_motion(PRESS),
                self.timings.motion,
                now,
            );
        }
    }

    // the island's press swell now; exactly 1.0, never moving, on other monitors or under reduced motion
    pub fn press_scale(&self, monitor: &str, now: Instant) -> f32 {
        if self.timings.motion == Mode::Reduced || self.pressed_on.as_deref() != Some(monitor) {
            return 1.0;
        }

        self.press.at(now)[0]
    }

    // false while the press swell still moves on `monitor`, so the view keeps asking for frames
    pub fn press_settled(&self, monitor: &str, now: Instant) -> bool {
        self.timings.motion == Mode::Reduced
            || self.pressed_on.as_deref() != Some(monitor)
            || self.press.settled(now)
    }

    /*
     * the config's largest body and what each output holds of it, where the Island hangs and what
     * the time's Peek holds, at start, on each reload and as outputs change (ADR 0030); a body
     * headed for the old ones morphs to the new, a small form standing upright along a side edge
     */
    pub fn resize(
        &mut self,
        (largest, peek): (Shape, TimePeek),
        fits: HashMap<String, Holds>,
        hang: Hang,
        now: Instant,
    ) -> bool {
        let changed = largest != self.sizes.largest
            || peek != self.sizes.peek
            || fits != self.sizes.fits
            || hang != self.sizes.hang;

        if changed {
            self.sizes.largest = largest;
            self.sizes.peek = peek;
            self.sizes.fits = fits;
            self.sizes.hang = hang;
            self.forget_gone(now);
            self.retarget(now);
        }

        changed
    }

    pub fn measure_compact(&mut self, widths: HashMap<Id, u16>, now: Instant) -> bool {
        if self.sizes.compact == widths {
            return false;
        }
        self.sizes.compact = widths;
        self.retarget(now);
        true
    }

    pub fn compact_width(&self, monitor: &str, content: Option<&Content>) -> f32 {
        let island = self.get(monitor);
        if let Some(content) = content
            && island
                .content
                .outgoing(0.0)
                .is_some_and(|outgoing| outgoing == content)
            && let Some(width) = island.compact_from
        {
            return width.min(self.sizes.holds(monitor).largest.width);
        }
        self.sizes.compact_width(
            content.unwrap_or_else(|| self.get(monitor).content.target()),
            self.sizes.holds(monitor),
        )
    }

    /*
     * an output that left keeps no island and no raised Surface or pin of its own, so nothing
     * names it again and no state grows with each one plugged in. An AutoExpand on it gives back
     * what it changed first, since its Surface went with the output
     */
    fn forget_gone(&mut self, now: Instant) {
        let here = Monitors::read();
        let exists = |monitor: &str| here.has(monitor);

        if self
            .auto
            .as_ref()
            .is_some_and(|auto| !exists(&auto.monitor))
        {
            self.restore(now);
        }

        if self
            .pressed_on
            .as_deref()
            .is_some_and(|monitor| !exists(monitor))
        {
            self.pressed_on = None;
            self.press = Spring::new([1.0], self.timings.motion);
        }

        self.presentations.retain(exists);
        self.islands.retain(|monitor, _| exists(monitor));
    }

    /*
     * how tall a list Surface's content asks its body to be, `fresh` as a new visit opens it and
     * `visit` in the one open now, posted by its sources and key handlers as it changes (ADR 0030)
     */
    pub fn fit(
        &mut self,
        surface: Surface,
        fresh: f32,
        visit: Option<(u64, f32)>,
        now: Instant,
    ) -> bool {
        let changed = self.sizes.ask(surface, fresh, visit);

        if changed {
            self.retarget(now);
        }

        changed
    }

    // a body headed for a size no longer asked for heads for the new one from where it stands
    fn retarget(&mut self, now: Instant) {
        let visit = self.visit();
        let response = self.timings.for_motion(self.timings.expand);

        for (monitor, island) in &mut self.islands {
            let sizes = (&self.sizes, visit, self.sizes.holds(monitor));
            reaim(island, sizes, self.timings, response, now);
        }

        let sizes = (&self.sizes, visit, self.sizes.holds(""));
        reaim(&mut self.untouched, sizes, self.timings, response, now);
    }

    // the canvas this output's island moves its body in, before the output clamps it
    fn canvas(&self, monitor: &str) -> Canvas {
        Canvas::around(self.sizes.largest_on(monitor), self.sizes.hang)
    }

    // the Surfaces whose Module is off, once at start: none of them opens, by click, command or AutoExpand
    pub fn withhold(&mut self, surfaces: &[Surface]) {
        self.presentations.withhold(surfaces);
    }

    // `launcher.style`, at start and on each reload, from a watcher outside this module (ADR 0131)
    pub fn set_launcher_style(&mut self, style: LauncherStyle) {
        self.presentations.set_launcher_style(style);
    }

    // where the Launcher opens, and while Detached the output and visit it shows on, if any
    pub fn launcher_style(&self) -> LauncherStyle {
        self.presentations.launcher_style()
    }

    pub fn detached_on(&self) -> Option<(&str, u64)> {
        self.presentations.detached_on()
    }

    // the output the Launcher stands on, in either host, if it is open at all
    pub fn open_launcher_on(&self) -> Option<String> {
        self.presentations
            .detached_on()
            .map(|(monitor, _)| monitor.to_owned())
            .or_else(|| {
                self.presentations
                    .expanded()
                    .filter(|&(_, surface)| surface == Surface::Launcher)
                    .map(|(monitor, _)| monitor.to_owned())
            })
    }

    // the tray items there are now; the pointer at Rest shows them, a slot each
    pub fn set_tray(&mut self, count: usize, now: Instant) {
        self.presentations.set_tray(count);
        self.sync(now);
    }

    pub fn tray(&self) -> usize {
        self.presentations.tray()
    }

    // niri's overview is open, so every island rests and passes the pointer through
    pub fn overview(&self) -> bool {
        self.presentations.overview()
    }

    // where FocusedOutput Activities and IPC commands go; every monitor while niri does not say
    pub fn focused(&self, monitor: &str) -> bool {
        self.focused_output
            .as_deref()
            .is_none_or(|focused| focused == monitor)
    }

    // The selected compositor's confirmed, present output; never a navigation fallback.
    pub fn confirmed_output(&self) -> Option<&str> {
        self.confirmed_output.as_deref()
    }

    /*
     * everything niri tells the core, in one update reconciled once, and whether it changed
     * anything. Focus moves the FocusedOutput Activities; the focused island is touched, so every
     * untouched one is unfocused
     */
    pub fn set_niri(
        &mut self,
        focused_output: Option<String>,
        overview: bool,
        now: Instant,
    ) -> bool {
        self.set_compositor(focused_output.clone(), focused_output, overview, now)
    }

    pub fn set_compositor(
        &mut self,
        focused_output: Option<String>,
        confirmed_output: Option<String>,
        overview: bool,
        now: Instant,
    ) -> bool {
        if focused_output == self.focused_output
            && confirmed_output == self.confirmed_output
            && overview == self.presentations.overview()
        {
            return false;
        }

        if let Some(monitor) = &focused_output {
            self.island(monitor);
        }

        // the overview ends every open Surface, so there is nothing to give back once it closes
        if overview && self.auto.take().is_some() {
            nudge();
        }

        let was = self.expanded_on().map(str::to_owned);

        self.focused_output = focused_output;
        self.confirmed_output = confirmed_output;
        self.presentations.set_overview(overview);
        self.sync(now);

        if overview {
            self.settle_focus(was.as_deref(), now);
        }

        true
    }

    // what the Arbiter shows on this island at `now`
    pub fn frame(&self, monitor: &str, now: Instant) -> Frame {
        self.arbiter.frame_on(
            now,
            arbiter::Island {
                focused: self.focused(monitor),
            },
            monitor,
        )
    }

    // what a raised island keeps showing under the OSD (`Arbiter::beneath`)
    fn beneath(&self, monitor: &str, now: Instant) -> Frame {
        self.arbiter.beneath_on(
            now,
            arbiter::Island {
                focused: self.focused(monitor),
            },
            monitor,
        )
    }

    // the Activity registered under `id`, shown or not
    pub fn activity(&self, id: &Id) -> Option<&Activity> {
        self.arbiter.activity(id)
    }

    // every Activity registered, shown or not, in no order
    pub fn activities(&self) -> impl Iterator<Item = &Activity> {
        self.arbiter.activities()
    }

    pub fn dnd(&self) -> bool {
        self.arbiter.dnd()
    }

    // the Surface open on any island; at most one island is Expanded
    pub fn surface(&self) -> Option<Surface> {
        self.presentations.expanded().map(|(_, surface)| surface)
    }

    // what the time's Peek holds on any output, for one not named
    pub fn peek(&self) -> TimePeek {
        self.sizes.peek
    }

    // the monitor of the one Expanded island, if any
    pub fn expanded_on(&self) -> Option<&str> {
        self.presentations.expanded().map(|(monitor, _)| monitor)
    }

    pub fn expanded(&self, monitor: &str) -> bool {
        matches!(self.presentation(monitor), Presentation::Expanded(_))
    }

    /*
     * whether the OSD floats over a Peek, an open Surface, or an active banner rather than ends or
     * displaces it; not over a Peek of the OSD itself. Only a Transient Feedback floats, as the
     * view's own fullscreen guard asks: a Persistent one would float over the Peek for good
     */
    pub fn floats(&self, monitor: &str, frame: &Frame) -> bool {
        let raised = matches!(
            self.presentation(monitor),
            Presentation::Peek | Presentation::Expanded(_)
        );
        let monitor_covered = !self.isolated
            && !self.overview()
            && Monitors::read()
                .all()
                .iter()
                .find(|m| m.name == monitor)
                .is_some_and(crate::sources::fullscreen::covers);
        let banner_active = !self.isolated && !monitor_covered && crate::banners::active(monitor);

        frame.feedback()
            && matches!(
                frame.primary.as_ref().map(Activity::lifetime),
                Some(Lifetime::Transient(_))
            )
            && (raised || banner_active)
            && self.presentations.peeked(monitor) != frame.primary.as_ref().map(Activity::id)
    }

    // re-syncs islands when Banners change so a waiting Feedback OSD surfaces or suppresses immediately
    pub fn sync_banners(&mut self, now: Instant) -> bool {
        if self
            .arbiter
            .activities()
            .any(|activity| activity.priority() == Priority::Feedback)
        {
            self.sync(now);
            true
        } else {
            false
        }
    }

    // read in the view at the frame's time
    pub fn shape(&self, monitor: &str, now: Instant) -> Shape {
        let shape = self.spring(monitor).map_or(
            self.sizes
                .target(Presentation::Rest, 0, self.sizes.holds(monitor)),
            |spring| Shape::from(spring.at(now)),
        );
        geometry::bounded(shape, self.canvas(monitor))
    }

    // what shows at `now` and how strongly, at most one of them visible
    pub fn content(&self, monitor: &str, now: Instant) -> [Option<(Content, f32)>; 2] {
        let island = self.get(monitor);

        let progress = island
            .shape
            .as_ref()
            .map_or(1.0, |spring| spring.progress(now));

        island.content.shown(progress)
    }

    pub fn arrival(&self, monitor: &str, now: Instant) -> f32 {
        let island = self.get(monitor);
        let progress = island.shape.as_ref().map_or(1.0, |body| body.progress(now));
        island.content.arrival(progress)
    }

    // Raw body velocity for deterministic motion inspection, before canvas bounding.
    pub fn velocity(&self, monitor: &str, now: Instant) -> [f32; 3] {
        self.spring(monitor)
            .map_or([0.0; 3], |body| body.velocity(now))
    }

    pub fn progress(&self, activity: &Activity, now: Instant) -> Option<(f32, bool)> {
        let (serial, amount) = progress_target(activity)?;
        let progress = self
            .progress
            .get(activity.id())
            .and_then(|states| states.iter().find(|progress| progress.serial == serial));
        Some(
            progress.map_or((f32::from(amount) / 1000.0, false), |progress| {
                (
                    (progress.amount.at(now)[0] / 1000.0).clamp(0.0, 1.0),
                    !progress.amount.settled(now),
                )
            }),
        )
    }

    fn follow_progress(&mut self, now: Instant) {
        let visible = |id: &Id, serial| {
            std::iter::once(&self.untouched)
                .chain(self.islands.values())
                .any(|island| {
                    let phase = island.shape.as_ref().map_or(1.0, |body| body.progress(now));
                    island.content.outgoing(phase).is_some_and(|content| {
                        [&content.activity, &content.satellite]
                            .into_iter()
                            .flatten()
                            .any(|activity| {
                                activity.id() == id
                                    && progress_target(activity)
                                        .is_some_and(|(start, _)| start == serial)
                            })
                    })
                })
        };
        self.progress.retain(|id, states| {
            states.retain(|progress| {
                self.arbiter.activities().any(|activity| {
                    activity.id() == id
                        && progress_target(activity)
                            .is_some_and(|(serial, _)| serial == progress.serial)
                }) || visible(id, progress.serial)
            });
            !states.is_empty()
        });
        for activity in self.arbiter.activities() {
            let Some((serial, amount)) = progress_target(activity) else {
                continue;
            };
            let target = [f32::from(amount)];
            if !self.progress.contains_key(activity.id()) {
                self.progress.insert(activity.id().clone(), Vec::new());
            }
            let states = self.progress.get_mut(activity.id()).unwrap();
            let index = states
                .iter()
                .position(|progress| progress.serial == serial)
                .unwrap_or_else(|| {
                    states.push(Progress {
                        serial,
                        amount: Spring::new(target, self.timings.motion),
                        mode: self.timings.motion,
                    });
                    states.len() - 1
                });
            let progress = &mut states[index];
            if progress.amount.target() != target || progress.mode != self.timings.motion {
                progress.mode = self.timings.motion;
                let response = if self.timings.motion == Mode::Spring {
                    self.timings.expand
                } else {
                    Duration::ZERO
                };
                progress
                    .amount
                    .aim(target, response, self.timings.motion, now);
            }
        }
    }

    /*
     * the track the content shows dissolving to the current one; the view checks it is the one it
     * draws, since a Crossfade fading a Media Activity out has already moved on from it
     */
    pub fn track(&self, monitor: &str) -> Option<&Dissolve<Track>> {
        self.get(monitor).track.as_ref()
    }

    // false while the view has to keep asking for frames
    pub fn settled(&self, monitor: &str, now: Instant) -> bool {
        let island = self.get(monitor);

        island
            .shape
            .as_ref()
            .is_none_or(|spring| spring.settled(now))
            && island.track.as_ref().is_none_or(|track| track.settled(now))
            && island.satellites.settled(now)
            && island.swap.as_ref().is_none_or(|swap| swap.settled(now))
    }

    // how far a Split's segments still are from where they now stand, 1 where they traded places
    pub fn swap(&self, monitor: &str, now: Instant) -> f32 {
        self.get(monitor)
            .swap
            .as_ref()
            .map_or(0.0, |swap| swap.at(now)[0])
    }

    pub fn segment(&self, monitor: &str) -> Segment {
        self.get(monitor).segment
    }

    // the Activity the pointer is over on `monitor`'s island, if any (`Presentations::under`)
    pub fn pointed(&self, monitor: &str) -> Option<&Id> {
        self.presentations.under(monitor, self.segment(monitor))
    }

    pub fn satellites(&self, monitor: &str) -> &Satellites {
        &self.get(monitor).satellites
    }

    pub fn armed(&self, monitor: &str) -> bool {
        self.get(monitor).armed
    }

    pub fn inside(&self, monitor: &str) -> bool {
        self.get(monitor).inside
    }

    pub fn under(&self, monitor: &str) -> Option<Shape> {
        self.get(monitor).under
    }

    // the pointer moved to `x`, `y` in the canvas; over the body the island heads for, it lets go of the small form it was under
    pub fn moved(&mut self, monitor: &str, x: f32, y: f32, canvas: Canvas) {
        let hang = self.sizes.hang;
        let Some(spring) = self.spring(monitor) else {
            return;
        };
        let target = geometry::bounded(Shape::from(spring.target()), canvas);
        let area = geometry::input_area(geometry::body(target, hang, canvas), canvas);

        if area.holds(x, y) {
            self.island(monitor).under = None;
        }
    }

    // the earliest moment some island or the Arbiter changes on its own
    fn deadline(&self) -> Option<Instant> {
        self.islands
            .values()
            .filter_map(|island| island.due.map(|due| due.at))
            .chain(self.arbiter.deadline())
            .chain(self.auto.as_ref().map(|auto| auto.until))
            .min()
    }

    // deadline, or a collapse whose Surface has faded and whose freed heap can be trimmed
    fn next_wake(&self) -> Option<Instant> {
        self.deadline()
            .into_iter()
            .chain(self.untouched.release_at)
            .chain(self.untouched.restore.map(|restore| restore.at))
            .chain(self.islands.values().filter_map(|island| island.release_at))
            .chain(
                self.islands
                    .values()
                    .filter_map(|island| island.restore.map(|restore| restore.at)),
            )
            .chain(self.untouched.shape.as_ref().and_then(Body::next_due))
            .chain(self.untouched.departure_at)
            .chain(
                self.islands
                    .values()
                    .filter_map(|island| island.departure_at),
            )
            .chain(
                self.islands
                    .values()
                    .filter_map(|island| island.shape.as_ref().and_then(Body::next_due)),
            )
            .min()
    }

    // where the body is going while it moves, None once it rests
    pub fn heading(&self, monitor: &str, now: Instant) -> Option<Shape> {
        self.spring(monitor)
            .filter(|spring| !spring.settled(now))
            .map(|spring| geometry::bounded(Shape::from(spring.target()), self.canvas(monitor)))
    }

    fn spring(&self, monitor: &str) -> Option<&Body> {
        self.get(monitor).shape.as_ref()
    }

    // right clicked to stay open after the pointer leaves
    pub fn pinned(&self, monitor: &str) -> bool {
        self.presentations.pinned(monitor)
    }

    /*
     * the Surface open in this visit waits for the user, as `kanade dmenu` does and the first-start
     * tour (ADR 0123): it stays open until the user answers, with Escape, a choice or another
     * Surface, however long they take
     */
    pub fn wait(&mut self, monitor: &str) {
        let visit = self.visit();
        let island = self.island(monitor);
        island.waits = Some(visit);

        if island.due.take().is_some() {
            nudge();
        }
    }

    fn waits(&self, monitor: &str) -> bool {
        self.get(monitor).waits == Some(self.visit())
    }

    // opened without a press, so it holds the keyboard until it collapses
    pub fn held(&self, monitor: &str) -> bool {
        self.get(monitor).held
    }

    // this opening of a Surface, see `Presentations::visit`
    pub fn visit(&self) -> u64 {
        self.presentations.visit()
    }

    /*
     * OnDemand focuses only on a press, so it must be on before the press that expands.
     * Exclusive would keep the keyboard from overlays opened later (niri gives it to the first
     * mapped exclusive surface), so only an island opened without a press holds it
     */
    pub fn keyboard(&self, monitor: &str) -> Keyboard {
        if self.held(monitor) {
            Keyboard::Exclusive
        } else if self.expanded(monitor) || self.armed(monitor) {
            Keyboard::OnDemand
        } else {
            Keyboard::None
        }
    }

    /*
     * a Preempt Activity arriving collapses the open Surface it shows on, an
     * existing one turned Preempt included, unless that is its own Surface; a repost of one already
     * up does not, so a Surface reopened over it stays. A pending AutoExpand gives the islands back
     * first. An AutoExpand one arriving opens its own Surface, as `auto_expand`
     */
    pub fn post(&mut self, activity: Activity, now: Instant) {
        let global = activity.scope() == Scope::Global;
        let id = activity.id().clone();
        let kind = activity.kind();

        let up = self.arbiter.interrupt(&id, now);
        let arrives = activity.interrupt() == Interrupt::Preempt && up != Some(Interrupt::Preempt);
        let expands = match activity.interrupt() {
            Interrupt::AutoExpand(duration) if !matches!(up, Some(Interrupt::AutoExpand(_))) => {
                Some(duration)
            }
            _ => None,
        };

        self.change(|arbiter| arbiter.post(activity, now));

        // DND may have dropped it, and what never arrived interrupts nothing
        let live = self.arbiter.contains(&id);
        let arrives = arrives && live;
        let expands = expands.filter(|_| live);

        // the islands go back first, so it preempts what it would have without the AutoExpand
        if arrives {
            self.restore(now);
        }

        // its own Surface already shows it, so stays
        let open = self
            .presentations
            .expanded()
            .filter(|(_, surface)| Surface::own(kind) != Some(*surface))
            .map(|(monitor, _)| monitor.to_owned());

        match open {
            Some(monitor) if arrives && (global || self.focused(&monitor)) => {
                self.give(&monitor, Input::Preempt, now);
            }
            _ => self.sync(now),
        }

        if let Some(duration) = expands {
            self.auto_expand(kind, duration, now);
        }
    }

    /*
     * opens the Kind's own Surface on the focused island for `duration`, then gives every island
     * it changed back what it showed. Another arriving meanwhile keeps the first's prior and
     * takes its own duration; nothing opens while the overview is or with no island to open on
     */
    fn auto_expand(&mut self, kind: Kind, duration: Duration, now: Instant) {
        let Some(surface) = Surface::own(kind) else {
            return;
        };
        let Some(monitor) = self
            .focused_output
            .clone()
            .or_else(|| self.expanded_on().map(str::to_owned))
        else {
            return;
        };

        self.island(&monitor);

        let was = self.expanded_on().map(str::to_owned);
        let Some(prior) = self.presentations.auto_expand(&monitor, surface) else {
            return;
        };

        let (prior, mut held) = match self.auto.take() {
            Some(auto) => (auto.prior.and(prior), auto.held),
            None => (prior, Vec::new()),
        };

        // nobody opened it, so it waits for nothing and holds no keyboard until it gives back
        for name in prior.monitors() {
            let island = self.island(name);

            if island.held && !held.iter().any(|other| other == name) {
                held.push(name.to_owned());
            }
            island.held = false;
            island.due = None;
        }

        self.auto = Some(Auto {
            monitor,
            until: now + duration,
            prior,
            held,
        });
        nudge();

        self.sync(now);
        self.settle_focus(was.as_deref(), now);
    }

    /*
     * the AutoExpand's time ran out: every island it changed shows what it did before, and waits
     * as it would have, holding the keyboard again or collapsing after the grace with nobody on it
     */
    fn restore(&mut self, now: Instant) {
        let was = self.expanded_on().map(str::to_owned);
        let Some(auto) = self.auto.take() else {
            return;
        };
        let monitors: Vec<String> = auto.prior.monitors().map(str::to_owned).collect();

        self.presentations.restore(auto.prior);

        for monitor in monitors {
            let presentation = self.presentation(&monitor);
            let pinned = self.pinned(&monitor);
            let grace = self.timings.grace;
            let was_held = auto.held.contains(&monitor);
            let island = self.island(&monitor);

            let expanded = matches!(presentation, Presentation::Expanded(_));
            island.held = was_held && expanded;

            island.due = match presentation {
                _ if island.inside || pinned => None,
                Presentation::Peek => Some((grace, Input::Unhover)),
                Presentation::Expanded(_) if island.held => Some((HOLD, Input::Collapse)),
                Presentation::Expanded(_) => Some((grace, Input::Collapse)),
                _ => None,
            }
            .map(|(delay, input)| Due {
                at: now + delay,
                input,
            });
        }

        nudge();
        self.sync(now);
        self.settle_focus(was.as_deref(), now);
    }

    /*
     * the user acted on the islands, so their choice owns them: a pending AutoExpand gives nothing
     * back, and its Surface waits like one the user opened, collapsing after the grace with nobody on it
     */
    pub fn claim(&mut self, now: Instant) {
        let Some(auto) = self.auto.take() else {
            return;
        };
        let expanded = self.expanded(&auto.monitor) && !self.pinned(&auto.monitor);
        let grace = self.timings.grace;
        let island = self.island(&auto.monitor);

        if expanded && !island.inside && island.due.is_none() {
            island.due = Some(Due {
                at: now + grace,
                input: Input::Collapse,
            });
        }

        nudge();
    }

    // an AutoExpand's Surface is open until it gives the islands back, so a click claims it
    pub fn auto(&self) -> bool {
        self.auto.is_some()
    }

    pub fn withdraw(&mut self, id: &Id, now: Instant) {
        self.change(|arbiter| {
            arbiter.withdraw(id, now);
        });
        self.sync(now);
    }

    pub fn set_dnd(&mut self, dnd: bool, now: Instant) {
        self.change(|arbiter| arbiter.set_dnd(dnd, now));
        self.sync(now);
    }

    // changes the Arbiter, telling listen() when that moves its deadline
    fn change(&mut self, change: impl FnOnce(&mut Arbiter)) {
        let before = self.arbiter.deadline();

        change(&mut self.arbiter);

        if self.arbiter.deadline() != before {
            nudge();
        }
    }

    /*
     * what an IPC command does, decided on a read so a call that changes nothing never writes.
     * It goes to the focused output; without niri every monitor counts as focused, so it goes to
     * the open island, and with none open there is nowhere to open
     */
    pub fn resolve(&self, command: Command) -> Result<Option<Effect>, NoFocus> {
        /*
         * the detached Launcher is no island's Surface, but a window of its own on an output, and
         * an IPC close or toggle reaches it the same way (ADR 0131)
         */
        let open = self.presentations.expanded().or_else(|| {
            self.presentations
                .detached_on()
                .map(|(monitor, _)| (monitor, Surface::Launcher))
        });

        // an island open on another output is not the focused one's to close
        let focused = open.filter(|&(monitor, _)| self.focused(monitor));
        let collapse = || Ok(focused.map(|(monitor, _)| Effect::Collapse(monitor.to_owned())));

        let surface = match command {
            // Activities and DND reach the Arbiter whatever the islands show
            Command::Post(activity) => return Ok(Some(Effect::Post(activity))),
            Command::Withdraw(id) => {
                return Ok(self.arbiter.contains(&id).then_some(Effect::Withdraw(id)));
            }
            Command::ToggleDnd => return Ok(Some(Effect::Dnd(!self.dnd()))),
            Command::SetDnd(dnd) => return Ok((dnd != self.dnd()).then_some(Effect::Dnd(dnd))),

            // nothing is open or opens while the overview is, nor while Auth owns the Island
            _ if self.overview() || self.surface() == Some(Surface::Auth) => return Ok(None),

            Command::Collapse => return collapse(),

            // a hold of the Peek a hover would show; an open Surface or a pointer Peek is left as it is
            Command::PeekDown | Command::PeekUp => {
                let fallback;
                let monitor = match self.focused_output.as_deref() {
                    Some(m) => m,
                    None => {
                        fallback = fallback_output();
                        match fallback.as_deref() {
                            Some(m) => m,
                            None => return Err(NoFocus),
                        }
                    }
                };
                let down = matches!(command, Command::PeekDown);
                let changes = match down {
                    true => self.presentations.can_hold(monitor),
                    false => {
                        self.presentations.holding(monitor)
                            || self
                                .auto
                                .as_ref()
                                .is_some_and(|auto| auto.prior.holds(monitor))
                    }
                };

                return Ok(changes.then(|| Effect::Peek(monitor.to_owned(), down)));
            }

            Command::Close(surface) | Command::Toggle(surface)
                if focused.is_some_and(|(_, shown)| shown == surface) =>
            {
                return collapse();
            }

            // shows another Surface, or none
            Command::Close(_) => return Ok(None),

            // its Module is off, so it opens nowhere and takes nothing over
            Command::Open(surface) | Command::Toggle(surface)
                if !self.presentations.offers(surface) =>
            {
                return Ok(None);
            }

            Command::Open(surface) | Command::Toggle(surface) => surface,
        };

        let fallback;
        let monitor = match self
            .focused_output
            .as_deref()
            .or(open.map(|(monitor, _)| monitor))
        {
            Some(monitor) => monitor,
            None => {
                fallback = fallback_output();
                match fallback.as_deref() {
                    Some(m) => m,
                    None => return Err(NoFocus),
                }
            }
        };

        // opening the Surface already showing still restarts the hold, which a pointer on it has none of
        if self.presentation(monitor) == Presentation::Expanded(surface)
            && self.inside(monitor)
            && self.auto.is_none()
        {
            return Ok(None);
        }

        Ok(Some(Effect::Open(monitor.to_owned(), surface)))
    }

    pub fn apply(&mut self, effect: Effect, now: Instant) {
        match effect {
            Effect::Open(monitor, surface) => self.open(&monitor, surface, now),
            Effect::Collapse(monitor) => self.input(&monitor, Input::Collapse, now),
            Effect::Peek(monitor, down) => {
                if !down && let Some(auto) = &mut self.auto {
                    Presentations::clear_held_in_prior(&mut auto.prior, &monitor);
                }
                self.input(
                    &monitor,
                    if down { Input::Hold } else { Input::Release },
                    now,
                );
            }
            Effect::Post(activity) => self.post(activity, now),
            Effect::Withdraw(id) => self.withdraw(&id, now),
            Effect::Dnd(dnd) => self.set_dnd(dnd, now),
        }
    }

    // expands without a press, so the island holds the keyboard to still get Escape, for a while
    pub fn open(&mut self, monitor: &str, surface: Surface, now: Instant) {
        if surface != Surface::Auth && self.presentations.auth_open() {
            return;
        }

        self.input(monitor, Input::Open(surface), now);

        // nothing opens while the overview is, and a hold without a Surface would starve the keyboard
        let expanded = self.expanded(monitor);

        /*
         * the first-start tour waits for the user and takes no keyboard (ADR 0123): it opens over a
         * start with a window focused, where typing has to reach that window, and it stays until the
         * user closes it rather than for the hold
         */
        if surface == Surface::Welcome {
            let island = self.island(monitor);
            island.held = false;

            if island.due.take().is_some() {
                nudge();
            }

            // the visit it just opened, which the user's press then ends
            if expanded {
                self.wait(monitor);
            }

            return;
        }

        /*
         * polkit's prompt waits for an answer nothing else on screen can give (ADR 0146), so it
         * holds the keyboard the password is typed with and stays until it is answered, cancelled, or
         * the session locks, rather than for the hold
         */
        if surface == Surface::Auth {
            self.island(monitor).held = expanded;

            if expanded {
                self.wait(monitor);
            }

            return;
        }

        let island = self.island(monitor);
        island.held = expanded;

        // a pointer already on it collapses after the grace once it leaves instead
        if expanded && !island.inside {
            island.due = Some(Due {
                at: now + HOLD,
                input: Input::Collapse,
            });
            nudge();
        }
    }

    /*
     * a key the open Surface consumed: someone is using it, so a held island the pointer is not on
     * waits the whole hold again. Keys it ignores never get here, so they still do not extend it
     */
    pub fn attend(&mut self, monitor: &str, now: Instant) {
        self.claim(now);

        let island = self.island(monitor);

        if island.held
            && !island.inside
            && island.due.is_some_and(|due| due.input == Input::Collapse)
        {
            island.due = Some(Due {
                at: now + HOLD,
                input: Input::Collapse,
            });
            nudge();
        }
    }

    /*
     * collapses `surface` where it is open, as a Preempt would: the islands go back first if a
     * pending AutoExpand would give it back, and a pending AutoExpand is not taken over
     */
    pub fn displace(&mut self, surface: Surface, now: Instant) {
        if self
            .auto
            .as_ref()
            .is_some_and(|auto| auto.prior.opens(surface))
        {
            self.restore(now);
        }

        self.close_expanded(surface, now);
    }

    // the user's input, or an IPC command, which takes a pending AutoExpand over
    pub fn input(&mut self, monitor: &str, input: Input, now: Instant) {
        if input.claims() {
            self.claim(now);
        }

        self.give(monitor, input, now);
    }

    /*
     * collapses `surface` only while it is still the one opened in `visit`, in this one write, so
     * work that ends after its Surface closed never collapses the next one
     */
    pub fn finish(&mut self, monitor: &str, visit: u64, surface: Surface, now: Instant) {
        // the detached Launcher is no island's Surface, so its own visit ends it (ADR 0131)
        let detached = surface == Surface::Launcher
            && self.presentations.detached_on() == Some((monitor, visit));

        if detached
            || self.visit() == visit
                && self.presentation(monitor) == Presentation::Expanded(surface)
        {
            if surface == Surface::Auth {
                self.claim(now);
                self.close_expanded(surface, now);
            } else {
                self.input(monitor, Input::Collapse, now);
            }
        }
    }

    fn close_expanded(&mut self, surface: Surface, now: Instant) {
        let was = self.expanded_on().map(str::to_owned);
        let Some(monitor) = self.presentations.close_surface(surface) else {
            return;
        };

        let island = self.island(&monitor);
        island.held = false;
        if island.due.take().is_some() {
            nudge();
        }
        self.sync(now);
        self.settle_focus(was.as_deref(), now);
    }

    // an input to the Presentation, the user's or one the island gives itself
    fn give(&mut self, monitor: &str, input: Input, now: Instant) {
        // touched before the Presentation is, so sync gives it its own Frame from now on
        let island = self.island(monitor);

        // input that decides something ends a pending Peek or grace; scrolling an open island the
        // pointer just left, which decides nothing yet, still lets it collapse
        if input.decides() && island.due.take().is_some() {
            nudge();
        }

        let was = self.expanded_on().map(str::to_owned);
        self.presentations.input(monitor, input);

        /*
         * a pinned island stays open with nobody on it, so it waits for nothing and gives back a
         * held keyboard: holding it unattended would starve every other window
         */
        if self.presentations.pinned(monitor)
            && self.presentations.get(monitor) != Presentation::Expanded(Surface::Auth)
        {
            let island = self.island(monitor);
            island.held = false;

            if island.due.take().is_some() {
                nudge();
            }
        }

        self.sync(now);
        self.settle_focus(was.as_deref(), now);
    }

    /*
     * every island follows its Frame and its Presentation, since a post reaches many islands and
     * opening one collapses any other. The primary of a Presentation is the Frame's
     */
    fn sync(&mut self, now: Instant) {
        // Scope::Output is dropped from the shared untouched frame (`frame` passes ""). Name the
        // output first, or that island never gets the notice and a later hover clones the empty state.
        let outputs: Vec<String> = self
            .arbiter
            .activities()
            .filter_map(Activity::output)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect();

        for output in &outputs {
            self.island(output);
        }

        let id = |activity: &Option<Activity>| activity.as_ref().map(Activity::id).cloned();

        let untouched = self.arbiter.frame(
            now,
            arbiter::Island {
                focused: self.focused_output.is_none(),
            },
        );
        let untouched_satellite = untouched.satellites.first().cloned();

        self.presentations
            .set_untouched(id(&untouched.primary), id(&untouched_satellite));

        let frames: Vec<_> = self
            .islands
            .keys()
            .map(|monitor| {
                let mut frame = self.frame(monitor, now);

                // a Peek or a Surface stays open, the OSD floating over it (`view::hud`)
                if self.floats(monitor, &frame) {
                    frame = self.beneath(monitor, now);
                }

                let satellite = frame.satellites.first().cloned();

                (monitor.clone(), frame, satellite)
            })
            .collect();

        for (monitor, frame, satellite) in &frames {
            self.presentations
                .set_shown(monitor, id(&frame.primary), id(satellite));
        }

        /*
         * the top Satellite is a segment of the body while it is Split; a Peek shows one Activity
         * alone, so the top Satellite is a dot beside it, unless it is the one peeked
         */
        let marks = |frame: &Frame, presentation, peeked: Option<&Id>| {
            if matches!(presentation, Presentation::Expanded(_)) {
                return Vec::new();
            }
            let segment = matches!(presentation, Presentation::Split)
                || peeked.is_some() && peeked == frame.satellites.first().map(Activity::id);

            Mark::of(frame, segment)
        };

        let presentation = self.presentations.untouched();
        follow(
            &mut self.untouched,
            Content::new(
                presentation,
                untouched.primary.clone(),
                untouched_satellite,
                None,
            ),
            marks(&untouched, presentation, None),
            self.timings,
            (
                &self.sizes,
                self.presentations.visit(),
                self.sizes.holds(""),
            ),
            now,
        );

        for (monitor, frame, satellite) in frames {
            let presentation = self.presentations.get(&monitor);
            let peeked = self.presentations.peeked(&monitor);
            let marks = marks(&frame, presentation, peeked);
            let content = Content::new(presentation, frame.primary, satellite, peeked);

            if let Some(island) = self.islands.get_mut(&monitor) {
                let holds = self.sizes.holds(&monitor);
                let sizes = (&self.sizes, self.presentations.visit(), holds);
                follow(island, content, marks, self.timings, sizes, now);
            }
        }
        self.follow_progress(now);
    }

    fn get(&self, monitor: &str) -> &Island {
        self.islands.get(monitor).unwrap_or(&self.untouched)
    }

    pub fn set_armed(&mut self, monitor: &str, armed: bool) {
        self.island(monitor).armed = armed;
    }

    // the pointer moved over `segment`; a Peek still due peeks the one it is over when it falls due
    pub fn set_segment(&mut self, monitor: &str, segment: Segment) {
        let island = self.island(monitor);

        island.segment = segment;

        if let Some(due) = &mut island.due
            && let Input::Hover(_) = due.input
        {
            due.input = Input::Hover(segment);
        }
    }

    /*
     * entering arms input and leaving disarms the keyboard; in, a Compact island may peek or a Rest
     * one show the Tray, and out, unpinned Peeks and Surfaces collapse after grace. each edge cancels
     * the other; with `peeks` off, entry shows neither
     */
    pub fn hover(&mut self, monitor: &str, inside: bool, peeks: bool, now: Instant) {
        let presentation = self.presentation(monitor);

        // nobody opened an AutoExpand's Surface, so the pointer leaving it is not a pointer leaving
        let pinned = self.pinned(monitor)
            || self.waits(monitor)
            || self
                .auto
                .as_ref()
                .is_some_and(|auto| auto.monitor == monitor);
        let Timings { hover, grace, .. } = self.timings;
        let isolated = self.isolated;
        let island = self.island(monitor);

        if island.inside == inside {
            return;
        }

        // before OnDemand, so a later Surface still knows who had the keyboard
        if inside && !isolated {
            island.hover_focus = Some(focused_toplevel());
        }

        // on before any press, since OnDemand focuses only on one
        island.inside = inside;
        island.armed = inside;
        island.under = None;

        let due = match (inside, presentation) {
            (true, Presentation::Rest | Presentation::Compact | Presentation::Split) if peeks => {
                Some((hover, Input::Hover(island.segment)))
            }
            (false, Presentation::Peek) if !pinned => Some((grace, Input::Unhover)),
            (false, Presentation::Tray(_)) => Some((grace, Input::Unhover)),
            (false, Presentation::Expanded(_)) if !pinned => Some((grace, Input::Collapse)),
            _ => None,
        };

        let due = due.map(|(delay, input)| Due {
            at: now + delay,
            input,
        });

        if island.due.is_some() || due.is_some() {
            island.due = due;
            nudge();
        }

        // a hover that never opened a Surface must not keep a stale toplevel for a later open
        if !inside && !matches!(presentation, Presentation::Expanded(_)) {
            island.hover_focus = None;
        }

        // in case sizes changed while the pointer was on the body
        if !inside {
            self.retarget(now);
        }
    }

    // applies every input that fell due by now, and drops the Transients that expired
    pub fn expire(&mut self, now: Instant) {
        if self.press.target() == [1.0] && self.press.settled(now) {
            self.pressed_on = None;
        }
        for island in std::iter::once(&mut self.untouched).chain(self.islands.values_mut()) {
            if let Some(body) = &mut island.shape {
                body.tick(now);
            }
            if island.departure_at.take_if(|at| *at <= now).is_some() {
                island.compact_from = None;
            }
        }
        let due: Vec<(String, Input)> = self
            .islands
            .iter_mut()
            .filter_map(|(monitor, island)| {
                // taken here, so the input below does not nudge listen() for its own deadline
                let due = island.due.take_if(|due| due.at <= now)?;

                Some((monitor.clone(), due.input))
            })
            .collect();

        for (monitor, input) in due {
            self.give(&monitor, input, now);
        }

        self.restore_focus(now);

        // the pointer still on its Surface keeps it open, as on one the user opened
        let ended = self.auto.as_ref().filter(|auto| auto.until <= now);

        match ended.map(|auto| self.inside(&auto.monitor)) {
            Some(true) => self.claim(now),
            Some(false) => self.restore(now),
            None => {}
        }

        // they were out of every Frame from their expiry on, the next sync shows that
        if self.arbiter.expire(now) {
            self.sync(now);
        }

        self.release_faded(now);
        self.follow_progress(now);
        let arbiter = &self.arbiter;
        self.sizes.compact.retain(|id, _| arbiter.contains(id));
    }

    // a collapse to Rest whose Surface has faded: one trim, not another island deadline
    fn release_faded(&mut self, now: Instant) {
        let mut faded = self.untouched.release_at.take_if(|at| *at <= now).is_some();

        for island in self.islands.values_mut() {
            faded |= island.release_at.take_if(|at| *at <= now).is_some();
        }

        if faded && !self.isolated {
            kanade_runtime::release_visit();
        }
    }

    // the first touch starts from where every untouched island is, mid-morph included
    fn island(&mut self, monitor: &str) -> &mut Island {
        self.islands
            .entry(monitor.to_owned())
            .or_insert_with(|| self.untouched.clone())
    }
}

// the island morphs to `content` and its Satellites to `marks`, unless already headed there
fn follow(
    island: &mut Island,
    content: Content,
    marks: Vec<Mark>,
    timings: Timings,
    (sizes, visit, holds): (&Sizes, u64, Holds),
    now: Instant,
) {
    let presentation = content.presentation;
    let expanded = matches!(presentation, Presentation::Expanded(_));
    let motion = timings.motion;
    if let Some(body) = &mut island.shape {
        body.configure(timings.damping, motion);
    }

    island.satellites.follow(
        marks,
        timings.expand,
        timings.collapse,
        timings.reduced_fade,
        motion,
        now,
    );

    island.held &= expanded;

    if island.due.is_some_and(|due| !due.applies(presentation)) {
        island.due = None;
        nudge();
    }

    // the same content in a new visit may be sized otherwise
    if content == *island.content.target() {
        reaim(
            island,
            (sizes, visit, holds),
            timings,
            timings.for_motion(timings.expand),
            now,
        );
        return;
    }

    /*
     * they slide from where they stand, the shape the same, so the spring alone carries the leg;
     * trading back mid-slide turns around from there
     */
    if island.content.target().swapped(&content) {
        let swap = island
            .swap
            .get_or_insert_with(|| Spring::new([0.0], motion));
        swap.complement();
        swap.aim([0.0], timings.for_motion(timings.expand), motion, now);
    }

    /*
     * content and shape start the leg together, the same shape too, so a new Activity in the same
     * form still crossfades; a level that moved starts none. An island that never changed has no
     * spring
     */
    let spring = island.shape.get_or_insert_with(|| {
        Body::new(
            sizes.target(Presentation::Rest, visit, holds).into(),
            motion,
        )
    });
    let from = island.content.target().presentation;
    let closing = rank(presentation) < rank(from);
    spring.configure(
        if closing {
            timings.closing_damping()
        } else {
            timings.damping
        },
        motion,
    );

    let track = match content.activity.as_ref().map(Activity::detail) {
        Some(Detail::Media(track)) => Some(track.clone()),
        _ => None,
    };

    let phase = spring.progress(now);
    let outgoing_width = island
        .content
        .outgoing(phase)
        .and(island.compact_from)
        .unwrap_or_else(|| sizes.compact_width(island.content.target(), holds));
    if island.content.to(content, spring.progress(now)) {
        island.compact_from = island.content.outgoing(0.0).map(|_| outgoing_width);
        if island.inside && island.under.is_none() && !matches!(from, Presentation::Expanded(_)) {
            island.under = Some(Shape::from(spring.target()));
        }

        let duration = timings.for_motion(response(from, presentation, timings));
        island.departure_at = island.content.outgoing(0.0).map(|_| now + duration);
        if island.departure_at.is_some() {
            nudge();
        }

        // the Surface still draws for the first half of the fade; trim once it is gone
        if presentation == Presentation::Rest && from != Presentation::Rest {
            island.release_at = Some(now + duration);
            nudge();
        } else if presentation != Presentation::Rest && island.release_at.take().is_some() {
            nudge();
        }

        let target = sizes
            .content_target(island.content.target(), visit, holds)
            .into();
        if closing {
            spring.collapse(target, duration, now);
        } else {
            spring.to(target, duration, now);
        }
        nudge();

        // new content fades in whole, its track with it
        island.track = track.map(|track| Dissolve::new(track, motion));
    } else if let (Some(dissolve), Some(track)) = (&mut island.track, track) {
        dissolve.to(track, timings.for_motion(timings.track_change()), now);
    }
}

/*
 * a body headed for a size no longer asked for heads for the new one from where it stands, its
 * content as it shows: re-aiming starts a new leg, which must not fade the content again. It
 * shrinks under the pointer while holding the previous bounds in `under` so a still pointer is
 * never left outside the input region
 */
fn reaim(
    island: &mut Island,
    (sizes, visit, holds): (&Sizes, u64, Holds),
    timings: Timings,
    duration: Duration,
    now: Instant,
) {
    let target: [f32; 3] = sizes
        .content_target(island.content.target(), visit, holds)
        .into();

    if let Some(spring) = &mut island.shape
        && spring.target() != target
    {
        let stands = spring.target();
        if island.inside && (target[0] < stands[0] || target[1] < stands[1]) {
            island.under.get_or_insert_with(|| Shape::from(stands));
        }

        spring.configure(timings.damping, timings.motion);
        island.content.rebase(spring.progress(now));
        if island.content.outgoing(0.0).is_none() {
            island.compact_from = None;
        }
        spring.to(target, duration, now);
        island.departure_at = island.content.outgoing(0.0).map(|_| now + duration);
        nudge();
    }
}

/*
 * a Surface replacing another changes the most at once, so it takes longest; down to a smaller
 * form collapses, anything else expands, a new Activity in the same form included
 */
fn response(from: Presentation, to: Presentation, timings: Timings) -> Duration {
    match (from, to) {
        (Presentation::Expanded(from), Presentation::Expanded(to)) if from != to => {
            timings.surface_change
        }
        _ if rank(to) < rank(from) => timings.collapse,
        _ => timings.expand,
    }
}

fn rank(presentation: Presentation) -> u8 {
    match presentation {
        Presentation::Rest => 0,
        Presentation::Compact | Presentation::Tray(_) => 1,
        Presentation::Split => 2,
        Presentation::Peek => 3,
        Presentation::Expanded(_) => 4,
    }
}

// an IPC command's change, from IslandService::resolve
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    Open(String, Surface),
    Collapse(String),
    // `peek down` (`true`) or `peek up` on this output
    Peek(String, bool),
    Post(Activity),
    Withdraw(Id),
    Dnd(bool),
}

// niri has not said which output is focused and no island is open to stand in for it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoFocus;

impl std::fmt::Display for NoFocus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("island: no focused output known, is niri running?")
    }
}

// never blocks: a nudge already queued wakes listen() just the same
fn nudge() {
    NUDGE.nudge();
}

/*
 * the toplevel to focus when a Surface that took the keyboard collapses. `previous` is who had it
 * when the keyboard was taken, `at_collapse` who has it now. Nothing was focused then, the user
 * focused a different toplevel since, or any Surface is still open, so collapse focuses nothing
 */
pub(crate) fn focus_to_restore(
    took_keyboard: bool,
    any_expanded: bool,
    previous: Option<u64>,
    at_collapse: Option<u64>,
) -> Option<u64> {
    if !took_keyboard || any_expanded {
        return None;
    }

    let previous = previous?;

    match at_collapse {
        Some(now) if now != previous => None,
        _ => Some(previous),
    }
}

// an output to fall back to when niri has reported no focused output
fn fallback_output() -> Option<String> {
    #[cfg(test)]
    {
        None
    }

    #[cfg(not(test))]
    {
        let monitors = Monitors::read();
        if let Some(output) = crate::sources::umbriel::Umbriel::read()
            .seen
            .focused_output
            .clone()
            .filter(|name| monitors.has(name))
        {
            return Some(output);
        }

        monitors.all().first().map(|m| m.name.clone())
    }
}

// the toplevel niri says is focused now, not the last one held across a layer-surface focus
fn focused_toplevel() -> Option<u64> {
    #[cfg(test)]
    {
        None
    }

    #[cfg(not(test))]
    {
        crate::sources::niri::Niri::read()
            .seen
            .windows
            .iter()
            .find(|window| window.is_focused)
            .map(|window| window.id)
    }
}

fn focus_toplevel(id: u64) {
    #[cfg(not(test))]
    {
        let _ = crate::sources::niri::focus_window(id);
    }

    #[cfg(test)]
    {
        let _ = id;
    }
}

impl IslandService {
    // a Surface opened or closed: remember who had the keyboard, and give it back on collapse
    fn settle_focus(&mut self, was: Option<&str>, now: Instant) {
        if self.isolated {
            return;
        }
        if let Some(monitor) = was.filter(|monitor| !self.expanded(monitor)) {
            self.release_focus(monitor, now);
        }

        // opening on this monitor or another drops every waiting restore, not only the opener's
        if self.expanded_on().is_some() {
            self.clear_restores();
        }

        if let Some(monitor) = self.expanded_on().map(str::to_owned) {
            self.remember_focus(&monitor);
        }
    }

    fn clear_restores(&mut self) {
        for island in self.islands.values_mut() {
            island.restore = None;
        }
    }

    fn remember_focus(&mut self, monitor: &str) {
        if self.keyboard(monitor) == Keyboard::None {
            return;
        }

        // every island, not only this one: another monitor's retry must not fire under this Surface
        self.clear_restores();

        let island = self.island(monitor);

        if island.stolen.is_some() {
            return;
        }

        let current = focused_toplevel();
        let previous = match (current, island.hover_focus) {
            (Some(id), _) => Some(id),
            (None, Some(saved)) => saved,
            (None, None) => None,
        };

        island.stolen = Some(previous);
    }

    fn release_focus(&mut self, monitor: &str, now: Instant) {
        let any_expanded = self.expanded_on().is_some();
        let island = self.island(monitor);
        let Some(previous) = island.stolen.take() else {
            return;
        };

        island.hover_focus = None;

        let Some(id) = focus_to_restore(true, any_expanded, previous, focused_toplevel()) else {
            return;
        };

        island.restore = Some(Restore {
            at: now + RESTORE_AFTER,
            id,
            left: RESTORE_TRIES,
        });
        nudge();
    }

    fn restore_focus(&mut self, now: Instant) {
        // a Surface on any monitor holds the keyboard; a retry for one that collapsed must not fire
        if self.expanded_on().is_some() {
            self.clear_restores();
            return;
        }

        let due: Vec<(String, u64, u8)> = self
            .islands
            .iter_mut()
            .filter_map(|(monitor, island)| {
                let restore = island.restore?;

                (restore.at <= now).then(|| {
                    island.restore = None;
                    (monitor.clone(), restore.id, restore.left)
                })
            })
            .collect();

        for (monitor, id, left) in due {
            let Some(id) = focus_to_restore(
                true,
                self.expanded_on().is_some(),
                Some(id),
                focused_toplevel(),
            ) else {
                continue;
            };

            focus_toplevel(id);

            if left > 1 {
                self.island(&monitor).restore = Some(Restore {
                    at: now + RESTORE_AFTER,
                    id,
                    left: left - 1,
                });
                nudge();
            }
        }
    }
}

/*
 * the island is the process's: a test that opens a Surface on it, or reads which one is open, shares
 * it with every other, so those take this turn
 */
#[cfg(test)]
pub(crate) static ISLAND_TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use crate::island::activity::fixture;
    use crate::island::activity::{Detail, Lifetime, Priority, Track, Workspace};
    use crate::island::geometry::{DEFAULT_LARGEST, REST};
    use crate::island::satellites::Mark;

    const MONITOR: &str = "eDP-1";

    #[test]
    fn departing_content_keeps_its_measured_width_and_progress_until_cleanup() {
        use crate::island::activity::Job;
        let start = Instant::now();
        let mut service = IslandService::for_inspection(Timings::default(), Hang::default(), start);
        let live = |serial, progress| {
            fixture::persistent(Id::new(Kind::Live, "departing"), Priority::Ongoing).with_detail(
                Detail::Live(Job {
                    serial,
                    title: if serial == 1 {
                        "Short"
                    } else {
                        "A longer replacement job"
                    }
                    .into(),
                    progress: Some(progress),
                    ..Job::default()
                }),
            )
        };
        let original = live(1, 0);
        service.post(original.clone(), start);
        service.measure_compact(HashMap::from([(original.id().clone(), 137)]), start);
        let changed = start + Duration::from_secs(2);
        let moving = live(1, 1000);
        service.post(moving.clone(), changed);
        let at = changed + ms(30);
        let fraction = service.progress(&moving, at).unwrap();
        assert!(fraction.0 > 0.0 && fraction.0 < 1.0);
        service.withdraw(original.id(), at);
        service.measure_compact(HashMap::new(), at);
        let displayed = service
            .content("inspection", at)
            .into_iter()
            .flatten()
            .next()
            .unwrap()
            .0;
        assert_eq!(service.compact_width("inspection", Some(&displayed)), 137.0);
        assert_eq!(service.progress(&moving, at), Some(fraction));
        service.post(live(2, 500), at);
        service.measure_compact(HashMap::from([(original.id().clone(), 207)]), at);
        assert_eq!(service.compact_width("inspection", Some(&displayed)), 137.0);
        assert_eq!(service.compact_width("inspection", None), 207.0);
        assert!(
            service
                .content("inspection", at)
                .into_iter()
                .flatten()
                .any(|(content, _)| content.activity.as_ref().is_some_and(
                    |activity| matches!(activity.detail(), Detail::Live(job) if job.serial == 1)
                ))
        );
        assert_eq!(service.progress(&moving, at), Some(fraction));
        assert_eq!(service.progress(&live(2, 500), at), Some((0.5, false)));
        service.withdraw(original.id(), at);
        service.measure_compact(HashMap::new(), at);
        assert_eq!(service.compact_width("inspection", Some(&displayed)), 137.0);
        assert_eq!(service.progress(&moving, at), Some(fraction));
        assert!(service.next_wake().is_some());
        service.advance_inspection(at + Duration::from_secs(2));
        assert!(service.sizes.compact.is_empty());
        assert!(service.progress.is_empty());
        assert_eq!(service.get("inspection").compact_from, None);
        assert_eq!(service.next_wake(), None);
    }

    #[test]
    fn closing_settle_runs_at_the_same_deadline_in_coarse_and_fine_replays() {
        let start = Instant::now();
        let closing = start + Duration::from_secs(2);
        let setup = || {
            let mut service =
                IslandService::for_inspection(Timings::default(), Hang::default(), start);
            service.open("inspection", Surface::Controls, start);
            service.input("inspection", Input::Collapse, closing);
            service
        };
        let mut coarse = setup();
        let mut fine = setup();
        let due = coarse.spring("inspection").unwrap().next_due().unwrap();
        assert_eq!(coarse.next_wake(), Some(due));
        let target = coarse.heading("inspection", closing).unwrap();
        for elapsed in 0..2000 {
            let now = closing + ms(elapsed);
            fine.advance_inspection(now);
            if now >= due {
                coarse.advance_inspection(now);
                assert_eq!(
                    coarse.shape("inspection", now),
                    fine.shape("inspection", now)
                );
                assert_eq!(
                    coarse.velocity("inspection", now),
                    fine.velocity("inspection", now)
                );
            }
        }
        let end = closing + Duration::from_secs(2);
        assert_eq!(coarse.shape("inspection", end), target);
        assert!(coarse.settled("inspection", end));
        assert_eq!(coarse.next_wake(), None);
    }

    #[test]
    fn progress_retargets_then_quiets_and_ends_with_its_identity() {
        use crate::island::activity::Job;
        let start = Instant::now();
        let mut service = IslandService::for_inspection(Timings::default(), Hang::default(), start);
        let live = |serial, progress| {
            fixture::persistent(Id::new(Kind::Live, "fraction"), Priority::Ongoing).with_detail(
                Detail::Live(Job {
                    serial,
                    progress,
                    ..Job::default()
                }),
            )
        };
        service.post(live(1, Some(0)), start);
        let moving = live(1, Some(1000));
        let changed = start + Duration::from_millis(20);
        service.post(moving.clone(), changed);
        assert_eq!(service.progress(&moving, changed), Some((0.0, true)));
        let middle = changed + Duration::from_millis(50);
        let fraction = service.progress(&moving, middle).unwrap().0;
        assert!(fraction > 0.0 && fraction < 1.0);
        let reversed = live(1, Some(0));
        service.post(reversed.clone(), middle);
        assert!((service.progress(&reversed, middle).unwrap().0 - fraction).abs() < 1e-6);
        let end = middle + Duration::from_secs(2);
        assert_eq!(service.progress(&reversed, end), Some((0.0, false)));
        let restarted = live(2, Some(500));
        service.post(restarted.clone(), end);
        assert_eq!(service.progress(&restarted, end), Some((0.5, false)));
        service.post(live(2, None), end);
        service.advance_inspection(end + Duration::from_secs(2));
        assert!(service.progress.is_empty());
        let end = end + Duration::from_secs(2);
        service.post(restarted.clone(), end);
        service.withdraw(restarted.id(), end);
        service.advance_inspection(end + Duration::from_secs(2));
        assert!(service.progress.is_empty());
        let end = end + Duration::from_secs(2);
        let level = |percent| {
            fixture::persistent(Id::new(Kind::Brightness, "display"), Priority::Ongoing)
                .with_detail(Detail::Brightness(percent))
        };
        service.post(level(0), end);
        service.post(level(100), end);
        assert_eq!(service.progress(&level(100), end), Some((0.0, true)));
        service.retime(Timings {
            motion: Mode::Reduced,
            ..Timings::default()
        });
        assert_eq!(
            service.progress(&level(100), end + Duration::from_secs(1)),
            Some((1.0, false))
        );
    }

    #[test]
    fn collapse_restores_the_toplevel_the_surface_took_unless_the_user_moved_on() {
        assert_eq!(focus_to_restore(true, false, Some(5), None), Some(5));
        assert_eq!(focus_to_restore(true, false, Some(5), Some(5)), Some(5));
        assert_eq!(focus_to_restore(true, false, Some(5), Some(9)), None);
        assert_eq!(focus_to_restore(true, false, None, None), None);
        assert_eq!(focus_to_restore(true, false, None, Some(9)), None);
        assert_eq!(focus_to_restore(false, false, Some(5), None), None);
        assert_eq!(focus_to_restore(true, true, Some(5), None), None);
        assert_eq!(focus_to_restore(true, true, Some(5), Some(5)), None);
    }

    #[test]
    fn untouched_island_takes_no_keyboard() {
        assert_eq!(IslandService::new().keyboard(MONITOR), Keyboard::None);
    }

    #[test]
    fn pointer_expanded_island_waits_for_the_press() {
        let mut island = IslandService::new();

        island.set_armed(MONITOR, true);
        assert_eq!(island.keyboard(MONITOR), Keyboard::OnDemand);

        island.input(MONITOR, Input::Click(Segment::Primary), Instant::now());
        assert_eq!(island.keyboard(MONITOR), Keyboard::OnDemand);
    }

    #[test]
    fn opened_island_holds_the_keyboard_through_pointer_input() {
        let mut island = IslandService::new();

        island.open(MONITOR, Surface::Controls, Instant::now());
        assert_eq!(island.keyboard(MONITOR), Keyboard::Exclusive);

        island.set_armed(MONITOR, true);
        island.input(MONITOR, Input::Click(Segment::Primary), Instant::now());
        assert_eq!(island.keyboard(MONITOR), Keyboard::Exclusive);
    }

    /*
     * the first-start tour (ADR 0123): a start has a window focused, so it takes no keyboard and
     * typing still reaches that window, and it stays until the user closes it rather than for the
     * hold an island opened without a press would get
     */
    #[test]
    fn the_welcome_tour_takes_no_keyboard_and_waits_for_the_user() {
        let now = Instant::now();
        let mut island = IslandService::new();

        island.open(MONITOR, Surface::Welcome, now);

        // OnDemand focuses only on a press, so typing still reaches the focused window
        assert_eq!(island.keyboard(MONITOR), Keyboard::OnDemand);
        assert_eq!(island.deadline(), None);

        // it waits on this visit, so neither the hold nor the grace ends it
        assert!(island.waits(MONITOR));
        island.expire(now + HOLD + GRACE);
        assert!(island.expanded(MONITOR));

        island.hover(MONITOR, true, true, now + HOLD);
        assert_eq!(island.keyboard(MONITOR), Keyboard::OnDemand);
        island.hover(MONITOR, false, true, now + HOLD + ms(100));
        island.expire(now + HOLD + GRACE + HOLD);
        assert!(island.expanded(MONITOR));
        assert_eq!(island.deadline(), None);

        // the press it waits for dismisses it (`welcome::surface` collapses it, since `expand`
        // would only claim the island it already shows), and it leaves no keyboard behind
        island.input(MONITOR, Input::Collapse, now + HOLD + GRACE + HOLD);
        assert!(!island.expanded(MONITOR));
        assert_eq!(island.keyboard(MONITOR), Keyboard::None);
        assert_eq!(island.deadline(), None);
    }

    #[test]
    fn collapse_releases_a_held_keyboard() {
        let mut island = IslandService::new();

        island.open(MONITOR, Surface::Controls, Instant::now());
        island.input(MONITOR, Input::Collapse, Instant::now());
        assert_eq!(island.keyboard(MONITOR), Keyboard::None);

        // a later pointer expand does not bring the hold back
        island.input(MONITOR, Input::Click(Segment::Primary), Instant::now());
        assert_eq!(island.keyboard(MONITOR), Keyboard::OnDemand);
    }

    // a list Surface's new ask moves its body, never fading what it shows out and back in
    #[test]
    fn a_surface_keeps_showing_whole_as_its_body_follows_a_new_ask() {
        let now = Instant::now();
        let mut island = IslandService::new();
        island.open(MONITOR, Surface::Launcher, now);

        let settled = now + Duration::from_secs(2);
        island.fit(
            Surface::Launcher,
            600.0,
            Some((island.visit(), 150.0)),
            settled,
        );

        for after in [1, 50, 100, 200] {
            let shown: Vec<_> = island
                .content(MONITOR, settled + Duration::from_millis(after))
                .into_iter()
                .flatten()
                .collect();

            assert_eq!(shown.len(), 1, "{after} ms: {shown:?}");
            assert_eq!(
                shown[0].0.presentation,
                Presentation::Expanded(Surface::Launcher)
            );
            assert_eq!(shown[0].1, 1.0, "{after} ms");
        }
    }

    // a body shrinks under the pointer, holding the previous bounds in under until the pointer moves inside
    #[test]
    fn a_body_shrinks_under_the_pointer_and_holds_the_input_region() {
        let now = Instant::now();
        let second = Duration::from_secs(2);
        let mut island = IslandService::new();
        let largest = geometry::largest(520.0, 600.0);
        island.resize(
            (largest, TimePeek::ALL),
            HashMap::new(),
            Hang::default(),
            now,
        );
        island.open(MONITOR, Surface::Launcher, now);
        island.fit(Surface::Launcher, 600.0, None, now);
        let fresh = island.shape(MONITOR, now + second);
        assert_eq!(fresh.height, 600.0);

        island.hover(MONITOR, true, true, now + second);
        island.fit(
            Surface::Launcher,
            600.0,
            Some((island.visit(), 150.0)),
            now + second,
        );
        assert_eq!(island.shape(MONITOR, now + 2 * second).height, 150.0);
        assert_eq!(island.under(MONITOR), Some(fresh));

        let canvas = Canvas::around(largest, Hang::default());
        let body = geometry::input_area(
            geometry::body(
                island.shape(MONITOR, now + 2 * second),
                Hang::default(),
                canvas,
            ),
            canvas,
        );
        island.moved(
            MONITOR,
            body.x + body.width / 2.0,
            body.y + body.height / 2.0,
            canvas,
        );
        assert_eq!(island.under(MONITOR), None);
    }

    // a small output shrinks only its own body
    #[test]
    fn a_small_output_shrinks_only_its_own_body() {
        let now = Instant::now();
        let second = Duration::from_secs(2);
        let mut island = IslandService::new();
        let small = Shape {
            height: DEFAULT_LARGEST.height - 100.0,
            ..DEFAULT_LARGEST
        };

        let holds = |largest| Holds {
            largest,
            peek: TimePeek::ALL,
        };

        island.resize(
            (DEFAULT_LARGEST, TimePeek::ALL),
            HashMap::from([
                (OTHER.to_owned(), holds(small)),
                (MONITOR.to_owned(), holds(DEFAULT_LARGEST)),
            ]),
            Hang::default(),
            now,
        );
        island.fit(Surface::Launcher, 5000.0, None, now);

        island.open(MONITOR, Surface::Launcher, now);
        assert_eq!(
            island.shape(MONITOR, now + second).height,
            DEFAULT_LARGEST.height
        );

        let later = now + 2 * second;
        island.open(OTHER, Surface::Launcher, later);
        assert_eq!(island.shape(OTHER, later + second).height, small.height);
    }

    // opening a Surface again starts a visit, which takes the fresh ask, not the last visit's
    #[test]
    fn opening_a_surface_again_takes_its_fresh_size() {
        let now = Instant::now();
        let second = Duration::from_secs(2);
        let mut island = IslandService::new();
        island.open(MONITOR, Surface::Launcher, now);
        island.fit(Surface::Launcher, 600.0, None, now);
        let fresh = island.shape(MONITOR, now + second).height;

        let first = island.visit();
        island.fit(Surface::Launcher, 600.0, Some((first, 150.0)), now + second);
        assert!(island.shape(MONITOR, now + 2 * second).height < fresh);

        island.open(MONITOR, Surface::Launcher, now + 2 * second);
        assert_ne!(island.visit(), first);
        assert_eq!(island.shape(MONITOR, now + 3 * second).height, fresh);
    }

    #[test]
    fn finishing_a_visit_collapses_only_that_visit() {
        let now = Instant::now();
        let mut island = IslandService::new();

        island.open(MONITOR, Surface::Launcher, now);
        let first = island.visit();
        island.input(MONITOR, Input::Collapse, now);

        island.open(MONITOR, Surface::Controls, now);
        island.finish(MONITOR, first, Surface::Launcher, now);
        assert!(island.expanded(MONITOR), "another Surface");

        island.input(MONITOR, Input::Collapse, now);
        island.open(MONITOR, Surface::Launcher, now);
        island.finish(MONITOR, first, Surface::Launcher, now);
        assert!(island.expanded(MONITOR), "a later visit");

        island.finish(MONITOR, island.visit(), Surface::Launcher, now);
        assert!(!island.expanded(MONITOR));
    }

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn ignored_held_island_collapses_after_the_hold() {
        let mut island = IslandService::new();
        let now = Instant::now();

        island.open(MONITOR, Surface::Controls, now);
        assert_eq!(island.deadline(), Some(now + HOLD));

        island.expire(now + HOLD - ms(1));
        assert_eq!(island.keyboard(MONITOR), Keyboard::Exclusive);

        island.expire(now + HOLD);
        assert!(!island.expanded(MONITOR));
        assert_eq!(island.keyboard(MONITOR), Keyboard::None);
        assert_eq!(island.deadline(), None);
    }

    // a dmenu waits for its user: no hold or grace dismisses it, Escape does, and the next
    // opening holds again
    #[test]
    fn a_waiting_island_outlasts_the_hold_and_the_grace() {
        let mut island = IslandService::new();
        let now = Instant::now();

        island.open(MONITOR, Surface::Launcher, now);
        island.wait(MONITOR);
        assert_eq!(island.deadline(), None);

        island.hover(MONITOR, true, true, now + ms(10));
        island.hover(MONITOR, false, true, now + ms(20));
        island.expire(now + HOLD + GRACE);
        assert!(island.expanded(MONITOR));
        assert_eq!(island.keyboard(MONITOR), Keyboard::Exclusive);

        island.input(MONITOR, Input::Collapse, now + HOLD + GRACE);
        assert!(!island.expanded(MONITOR));

        island.open(MONITOR, Surface::Launcher, now + HOLD + GRACE);
        assert_eq!(island.deadline(), Some(now + HOLD + GRACE + HOLD));
    }

    #[test]
    fn escape_within_the_hold_ends_it() {
        let mut island = IslandService::new();
        let now = Instant::now();

        island.open(MONITOR, Surface::Controls, now);
        island.input(MONITOR, Input::Collapse, now + ms(100));

        assert_eq!(island.keyboard(MONITOR), Keyboard::None);
        assert_eq!(island.deadline(), None);
    }

    #[test]
    fn pointer_on_a_held_island_trades_the_hold_for_the_grace() {
        let mut island = IslandService::new();
        let now = Instant::now();

        island.open(MONITOR, Surface::Controls, now);
        island.hover(MONITOR, true, true, now + ms(100));
        assert_eq!(island.deadline(), None);

        // resting on it past the hold keeps it open
        island.expire(now + HOLD);
        assert!(island.expanded(MONITOR));

        let out = now + HOLD + ms(100);
        island.hover(MONITOR, false, true, out);
        assert_eq!(island.deadline(), Some(out + GRACE));
    }

    #[test]
    fn opening_under_the_pointer_sets_no_hold() {
        let mut island = IslandService::new();
        let now = Instant::now();

        island.hover(MONITOR, true, true, now);
        island.open(MONITOR, Surface::Controls, now);

        assert_eq!(island.keyboard(MONITOR), Keyboard::Exclusive);
        assert_eq!(island.deadline(), None);
    }

    #[test]
    fn switching_the_surface_restarts_the_hold() {
        let mut island = IslandService::new();
        let now = Instant::now();
        let later = now + ms(2000);

        island.open(MONITOR, Surface::Media, now);
        island.open(MONITOR, Surface::Controls, later);

        assert_eq!(island.deadline(), Some(later + HOLD));
    }

    #[test]
    fn a_consumed_key_restarts_the_hold() {
        let mut island = IslandService::new();
        let now = Instant::now();
        let later = now + ms(4000);

        island.open(MONITOR, Surface::Notifications, now);
        island.attend(MONITOR, later);
        assert_eq!(island.deadline(), Some(later + HOLD));

        island.expire(now + HOLD);
        assert!(island.expanded(MONITOR));
    }

    #[test]
    fn a_key_holds_nothing_the_pointer_opened_or_rests_on() {
        let mut island = IslandService::new();
        let now = Instant::now();

        island.input(MONITOR, Input::Open(Surface::Notifications), now);
        island.attend(MONITOR, now + ms(100));
        assert_eq!(island.deadline(), None);

        island.open(MONITOR, Surface::Notifications, now);
        island.hover(MONITOR, true, true, now + ms(100));
        island.attend(MONITOR, now + ms(200));
        assert_eq!(island.deadline(), None);

        // and nothing once it collapsed
        island.input(MONITOR, Input::Collapse, now + ms(300));
        island.attend(MONITOR, now + ms(400));
        assert_eq!(island.deadline(), None);
    }

    // the pointer is on the open island
    fn expanded(now: Instant) -> IslandService {
        let mut island = IslandService::new();

        island.hover(MONITOR, true, true, now);
        island.input(MONITOR, Input::Click(Segment::Primary), now);

        island
    }

    fn media() -> Activity {
        fixture::persistent(Id::new(Kind::Media, "spotify"), Priority::Media)
    }

    // the pointer is on a Compact island
    fn compact(now: Instant) -> IslandService {
        let mut island = IslandService::new();

        island.post(media(), now);
        island.hover(MONITOR, true, true, now);

        island
    }

    // the Presentations showing at `at` and how strongly
    fn presentations(island: &IslandService, at: Instant) -> Vec<(Presentation, f32)> {
        island
            .content(MONITOR, at)
            .into_iter()
            .flatten()
            .map(|(content, opacity)| (content.presentation, opacity))
            .collect()
    }

    #[test]
    fn hover_peeks_after_the_delay() {
        let now = Instant::now();
        let mut island = compact(now);

        assert_eq!(island.deadline(), Some(now + HOVER_DELAY));

        island.expire(now + HOVER_DELAY - ms(1));
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);

        island.expire(now + HOVER_DELAY);
        assert_eq!(island.presentation(MONITOR), Presentation::Peek);
        assert_eq!(island.deadline(), None);
    }

    // a Peek grows under a still pointer, which must already have the keyboard for the press
    #[test]
    fn pointer_in_arms_the_keyboard_through_the_peek() {
        let now = Instant::now();
        let mut island = compact(now);

        assert_eq!(island.keyboard(MONITOR), Keyboard::OnDemand);

        island.expire(now + HOVER_DELAY);
        assert_eq!(island.keyboard(MONITOR), Keyboard::OnDemand);

        island.hover(MONITOR, false, true, now + ms(500));
        assert_eq!(island.keyboard(MONITOR), Keyboard::None);
    }

    #[test]
    fn pointer_out_before_the_delay_never_peeks() {
        let now = Instant::now();
        let mut island = compact(now);

        island.hover(MONITOR, false, true, now + ms(60));
        assert_eq!(island.deadline(), None);

        island.expire(now + HOVER_DELAY);
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
    }

    #[test]
    fn pointer_out_ends_a_peek_after_the_grace() {
        let now = Instant::now();
        let mut island = compact(now);

        island.expire(now + HOVER_DELAY);

        let out = now + ms(500);
        island.hover(MONITOR, false, true, out);
        assert_eq!(island.deadline(), Some(out + GRACE));

        island.expire(out + GRACE - ms(1));
        assert_eq!(island.presentation(MONITOR), Presentation::Peek);

        island.expire(out + GRACE);
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
    }

    #[test]
    fn pointer_back_in_keeps_the_peek() {
        let now = Instant::now();
        let mut island = compact(now);

        island.expire(now + HOVER_DELAY);
        island.hover(MONITOR, false, true, now + ms(500));
        island.hover(MONITOR, true, true, now + ms(600));

        // back on a Peek, there is nothing left to wait for
        assert_eq!(island.deadline(), None);

        island.expire(now + ms(2_000));
        assert_eq!(island.presentation(MONITOR), Presentation::Peek);
    }

    // at Rest the hover delay shows the time's form with the tray items, and leaving it waits out the grace
    #[test]
    fn hover_at_rest_shows_the_tray_after_the_delay() {
        let now = Instant::now();
        let mut island = IslandService::new();

        island.hover(MONITOR, true, true, now);
        island.expire(now + HOVER_DELAY);
        assert_eq!(island.presentation(MONITOR), Presentation::Tray(0));
        island.hover(MONITOR, false, true, now + HOVER_DELAY);
        island.expire(now + HOVER_DELAY + GRACE);

        let now = now + ms(5_000);
        island.set_tray(2, now);

        island.hover(MONITOR, true, true, now);
        assert_eq!(island.deadline(), Some(now + HOVER_DELAY));

        island.expire(now + HOVER_DELAY);
        assert_eq!(island.presentation(MONITOR), Presentation::Tray(2));

        let out = now + ms(1_000);
        island.hover(MONITOR, false, true, out);
        assert_eq!(island.deadline(), Some(out + GRACE));

        island.expire(out + GRACE);
        assert_eq!(island.presentation(MONITOR), Presentation::Rest);
    }

    #[test]
    fn click_during_the_delay_expands_and_cancels_it() {
        let now = Instant::now();
        let mut island = compact(now);

        island.input(MONITOR, Input::Click(Segment::Primary), now + ms(60));
        assert_eq!(island.deadline(), None);
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Media)
        );
    }

    #[test]
    fn withdrawal_hands_the_delay_to_rest_and_cancels_the_grace() {
        let now = Instant::now();
        let mut island = compact(now);

        // the pointer still on it, the delay goes on to Rest's own form
        island.withdraw(media().id(), now + ms(60));
        island.expire(now + HOVER_DELAY);
        assert_eq!(island.presentation(MONITOR), Presentation::Tray(0));

        // a Peek the pointer left rests at once, its grace has nothing to return to
        let mut island = compact(now);

        island.expire(now + HOVER_DELAY);
        island.hover(MONITOR, false, true, now + ms(500));
        island.withdraw(media().id(), now + ms(600));

        assert_eq!(island.presentation(MONITOR), Presentation::Rest);
        assert_eq!(island.deadline(), None);
    }

    #[test]
    fn pointer_out_collapses_when_the_grace_runs_out() {
        let now = Instant::now();
        let mut island = expanded(now);

        island.hover(MONITOR, false, true, now);

        assert!(!island.armed(MONITOR));
        assert_eq!(island.deadline(), Some(now + GRACE));

        island.expire(now + GRACE - ms(1));
        assert!(island.expanded(MONITOR));

        island.expire(now + GRACE);
        assert!(!island.expanded(MONITOR));
        assert_eq!(island.deadline(), None);
    }

    #[test]
    fn pointer_back_in_keeps_the_island_open() {
        let now = Instant::now();
        let mut island = expanded(now);

        island.hover(MONITOR, false, true, now);
        island.hover(MONITOR, true, true, now + ms(100));

        assert_eq!(island.deadline(), None);

        island.expire(now + GRACE);
        assert!(island.expanded(MONITOR));
    }

    #[test]
    fn repeated_leave_keeps_the_first_deadline() {
        let now = Instant::now();
        let mut island = expanded(now);

        island.hover(MONITOR, false, true, now);
        island.hover(MONITOR, false, true, now + ms(100));

        assert_eq!(island.deadline(), Some(now + GRACE));
    }

    #[test]
    fn leaving_a_resting_island_sets_no_deadline() {
        let mut island = IslandService::new();

        island.hover(MONITOR, true, true, Instant::now());
        island.hover(MONITOR, false, true, Instant::now());
        assert_eq!(island.deadline(), None);
    }

    #[test]
    fn explicit_collapse_cancels_the_grace() {
        let now = Instant::now();
        let mut island = expanded(now);

        island.hover(MONITOR, false, true, now);
        island.input(MONITOR, Input::Collapse, now);

        assert_eq!(island.deadline(), None);
    }

    #[test]
    fn collapsing_under_the_pointer_does_not_peek() {
        let now = Instant::now();
        let mut island = compact(now);

        island.input(MONITOR, Input::Click(Segment::Primary), now);
        island.input(MONITOR, Input::Collapse, now + ms(500));

        // Escape with the pointer still on the body; it has to leave and come back to peek
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
        assert_eq!(island.deadline(), None);
    }

    #[test]
    fn wheel_leaves_the_timers_and_the_motion_alone() {
        let now = Instant::now();
        let later = now + Duration::from_secs(1);

        let mut island = compact(now);

        island.input(MONITOR, Input::Wheel(3.0), now + ms(60));
        assert_eq!(island.deadline(), Some(now + HOVER_DELAY));

        let mut island = expanded(now);

        island.hover(MONITOR, false, true, later);
        island.input(MONITOR, Input::Wheel(3.0), later);

        assert_eq!(island.deadline(), Some(later + GRACE));
        assert!(island.settled(MONITOR, later));
    }

    #[test]
    fn a_pinned_surface_outlasts_the_pointer() {
        let now = Instant::now();
        let mut island = expanded(now);

        island.input(MONITOR, Input::RightClick(Segment::Primary), now);
        island.hover(MONITOR, false, true, now + ms(10));

        assert_eq!(island.deadline(), None);
        assert!(island.pinned(MONITOR));
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Controls)
        );

        // unpinned, leaving collapses after the grace again
        let back = now + ms(20);
        island.hover(MONITOR, true, true, back);
        island.input(MONITOR, Input::RightClick(Segment::Primary), back);
        island.hover(MONITOR, false, true, back);

        assert_eq!(island.deadline(), Some(back + GRACE));
    }

    #[test]
    fn right_click_during_the_hover_delay_peeks_pinned_at_once() {
        let now = Instant::now();
        let mut island = compact(now);

        island.input(MONITOR, Input::RightClick(Segment::Primary), now + ms(60));
        assert_eq!(island.deadline(), None);
        assert_eq!(island.presentation(MONITOR), Presentation::Peek);

        island.hover(MONITOR, false, true, now + ms(80));
        island.expire(now + Duration::from_secs(10));

        assert_eq!(island.presentation(MONITOR), Presentation::Peek);

        // Escape ends it
        island.input(MONITOR, Input::Collapse, now + Duration::from_secs(10));
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
        assert!(!island.pinned(MONITOR));
    }

    // a pinned island stays open by itself, so a held keyboard would never come back to anyone
    #[test]
    fn pinning_a_held_island_gives_the_keyboard_back() {
        let now = Instant::now();
        let mut island = IslandService::new();

        island.open(MONITOR, Surface::Launcher, now);
        island.hover(MONITOR, true, true, now + ms(10));
        island.input(MONITOR, Input::RightClick(Segment::Primary), now + ms(20));

        assert!(!island.held(MONITOR));
        assert_eq!(island.keyboard(MONITOR), Keyboard::OnDemand);

        island.hover(MONITOR, false, true, now + ms(30));
        island.expire(now + HOLD + GRACE);

        assert_eq!(island.deadline(), None);
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Launcher)
        );

        // unpinning does not bring the hold back
        island.input(
            MONITOR,
            Input::RightClick(Segment::Primary),
            now + HOLD + GRACE,
        );
        assert!(!island.held(MONITOR));
    }

    // a configured timing replaces its default everywhere it applies
    #[test]
    fn configured_timings_time_the_island() {
        let now = Instant::now();
        let mut island = IslandService::new();
        island.timings = Timings {
            expand: ms(400),
            hover: ms(300),
            grace: ms(600),
            ..Timings::default()
        };

        island.post(media(), now);
        island.hover(MONITOR, true, true, now);
        assert_eq!(island.deadline(), Some(now + ms(300)));

        island.expire(now + ms(300));
        assert_eq!(island.presentation(MONITOR), Presentation::Peek);

        island.hover(MONITOR, false, true, now + ms(300));
        assert_eq!(island.deadline(), Some(now + ms(900)));

        island.open(MONITOR, Surface::Controls, now + ms(1_000));
        assert!(!island.settled(MONITOR, now + ms(1_000) + EXPAND));
    }

    // geometry is there at once, the content crossfades for the configured reduced-motion duration
    #[test]
    fn reduced_motion_snaps_the_shape_and_fades_the_content() {
        let now = Instant::now();
        let mut island = IslandService::new();
        island.timings.motion = Mode::Reduced;
        island.timings.reduced_fade = ms(40);

        island.open(MONITOR, Surface::Controls, now);

        assert_eq!(island.shape(MONITOR, now), geometry::CONTROLS);
        assert!(!island.settled(MONITOR, now + ms(20)));
        assert!(island.settled(MONITOR, now + ms(40)));

        let content = |at| -> Vec<_> {
            island
                .content(MONITOR, at)
                .into_iter()
                .flatten()
                .map(|(content, _)| content.presentation)
                .collect()
        };

        assert_eq!(content(now + ms(10)), [Presentation::Rest]);
        assert_eq!(
            content(now + ms(70)),
            [Presentation::Expanded(Surface::Controls)]
        );
    }

    #[test]
    fn resizing_an_existing_body_morphs_between_edge_orientations_without_a_jump() {
        use geometry::{Canvas, DEFAULT_LARGEST, Edge, Hang};

        for edge in [Edge::Left, Edge::Right] {
            for battery in [false, true] {
                let start = Instant::now();
                let top = Hang::default();
                let side = Hang { edge, ..top };
                let peek = TimePeek {
                    battery,
                    ..TimePeek::default()
                };
                let mut island = IslandService::new();
                island.resize((DEFAULT_LARGEST, peek), HashMap::new(), top, start);

                // An Activity returning to Rest leaves a real spring on the untouched Island.
                let activity = timer("existing");
                let id = activity.id().clone();
                island.post(activity, start);
                island.withdraw(&id, start + ms(1000));
                let mut now = start + ms(2000);
                assert!(island.spring(MONITOR).is_some());
                assert_eq!(island.presentation(MONITOR), Presentation::Rest);
                assert_eq!(island.shape(MONITOR, now), geometry::REST);

                for hang in [side, top] {
                    let pose = island.shape(MONITOR, now);
                    let velocity = island.velocity(MONITOR, now);
                    assert!(island.resize((DEFAULT_LARGEST, peek), HashMap::new(), hang, now));
                    assert_eq!(island.presentation(MONITOR), Presentation::Rest);
                    assert_eq!(island.shape(MONITOR, now), pose);
                    assert_eq!(island.velocity(MONITOR, now), velocity);
                    let target = geometry::rest(hang, battery);
                    assert_eq!(island.heading(MONITOR, now), Some(target));
                    let canvas = Canvas::around(DEFAULT_LARGEST, hang);
                    assert_eq!(island.canvas(MONITOR), canvas);

                    now += ms(2000);
                    assert!(island.settled(MONITOR, now));
                    assert_eq!(island.shape(MONITOR, now), target);
                    assert_eq!(island.canvas(MONITOR), canvas);
                }
            }
        }
    }

    #[test]
    fn side_morphs_preserve_the_displayed_pose_from_the_first_leg() {
        use geometry::{Canvas, DEFAULT_LARGEST, Edge, Hang};

        for edge in [Edge::Left, Edge::Right] {
            for battery in [false, true] {
                let now = Instant::now();
                let hang = Hang {
                    edge,
                    ..Hang::default()
                };
                let peek = TimePeek {
                    battery,
                    ..TimePeek::default()
                };
                let mut island = IslandService::for_inspection(Timings::default(), hang, now);
                let monitor = "inspection";
                island.resize((DEFAULT_LARGEST, peek), HashMap::new(), hang, now);
                let canvas = Canvas::around(DEFAULT_LARGEST, hang);
                let rest = geometry::rest(hang, battery);
                assert_eq!(island.shape(monitor, now), rest);

                island.open(monitor, Surface::Controls, now);
                assert_eq!(island.shape(monitor, now), rest);
                assert_eq!(island.velocity(monitor, now), [0.0; 3]);
                assert_eq!(island.heading(monitor, now), Some(geometry::CONTROLS));

                for (elapsed, surface) in [
                    (40, None),
                    (75, Some(Surface::Media)),
                    (110, Some(Surface::Controls)),
                ] {
                    let at = now + ms(elapsed);
                    let pose = island.shape(monitor, at);
                    let velocity = island.velocity(monitor, at);
                    match surface {
                        Some(surface) => island.open(monitor, surface, at),
                        None => island.input(monitor, Input::Collapse, at),
                    }
                    assert_eq!(island.shape(monitor, at), pose);
                    assert_eq!(island.velocity(monitor, at), velocity);
                    assert_eq!(island.canvas(monitor), canvas);
                }

                let settled = now + ms(2000);
                assert_eq!(island.shape(monitor, settled), geometry::CONTROLS);
                island.input(monitor, Input::Collapse, settled);
                assert_eq!(island.shape(monitor, settled + ms(2000)), rest);
                assert_eq!(island.canvas(monitor), canvas);
            }
        }
    }

    #[test]
    fn a_size_reaim_uses_the_reloaded_motion_mode() {
        let start = Instant::now();
        let mut island = IslandService::new();
        island.open(MONITOR, Surface::Launcher, start);
        let now = start + ms(1000);
        island.retime(Timings {
            motion: Mode::Reduced,
            ..Timings::default()
        });
        assert!(island.fit(Surface::Launcher, 300.0, None, now));
        assert_eq!(island.heading(MONITOR, now).unwrap().height, 300.0);
        assert_eq!(island.shape(MONITOR, now).height, 300.0);
        assert!(island.settled(MONITOR, now + ms(100)));
        let now = now + ms(1000);
        island.retime(Timings {
            motion: Mode::Spring,
            ..Timings::default()
        });
        assert!(island.fit(Surface::Launcher, 350.0, None, now));
        assert_eq!(island.heading(MONITOR, now).unwrap().height, 350.0);
        assert_eq!(island.shape(MONITOR, now).height, 300.0);
        assert_ne!(island.shape(MONITOR, now + ms(20)).height, 300.0);
        assert_eq!(island.shape(MONITOR, now + ms(2000)).height, 350.0);
    }

    // the old content fades out with the start of the morph, the new one in toward its end
    #[test]
    fn content_crossfades_with_the_morph() {
        let now = Instant::now();
        let mut island = compact(now);

        let settled = now + Duration::from_secs(1);
        assert_eq!(
            island.content(MONITOR, settled),
            [
                None,
                Some((
                    Content::new(Presentation::Compact, Some(media()), None, None),
                    1.0
                ))
            ]
        );

        island.input(MONITOR, Input::Click(Segment::Primary), settled);

        let media = Presentation::Expanded(Surface::Media);
        let shown = |at| presentations(&island, at);

        assert_eq!(shown(settled), [(Presentation::Compact, 1.0)]);

        let mut seen_media = false;

        for step in 0..400 {
            let at = settled + ms(step);
            let content = shown(at);

            assert!(content.len() <= 1, "{content:?}");

            if let [(presentation, _)] = content[..] {
                assert!(
                    !seen_media || presentation == media,
                    "{content:?} at {step}"
                );
                seen_media |= presentation == media;
            }
        }

        assert_eq!(shown(settled + ms(1_000)), [(media, 1.0)]);
    }

    // Notifications and Launcher share one shape, so the body's phase still runs in place.
    #[test]
    fn same_shape_surface_switch_still_crossfades() {
        let now = Instant::now();
        let mut island = compact(now);

        island.input(MONITOR, Input::Click(Segment::Primary), now);
        island.input(MONITOR, Input::Open(Surface::Notifications), now);

        let notifications = Presentation::Expanded(Surface::Notifications);
        let launcher = Presentation::Expanded(Surface::Launcher);
        let switch = now + Duration::from_secs(1);

        assert_eq!(island.presentation(MONITOR), notifications);
        assert!(island.settled(MONITOR, switch));

        let shape = island.shape(MONITOR, switch);

        island.input(MONITOR, Input::Open(Surface::Launcher), switch);

        assert_eq!(island.presentation(MONITOR), launcher);
        assert_eq!(
            geometry::shape(
                notifications,
                geometry::DEFAULT_LARGEST,
                Hang::default(),
                TimePeek::ALL
            ),
            geometry::shape(
                launcher,
                geometry::DEFAULT_LARGEST,
                Hang::default(),
                TimePeek::ALL
            )
        );
        assert!(!island.settled(MONITOR, switch));

        let shown = |at| presentations(&island, at);

        assert_eq!(shown(switch), [(notifications, 1.0)]);

        /*
         * Notifications fades out to nothing, then Launcher fades in from nothing; never back, never
         * both. Nothing shows only at the instant of the handover, so each side of it is near empty
         */
        let mut last = (notifications, 1.0);
        let mut handover = None;
        let mut step = 0;

        while !island.settled(MONITOR, switch + ms(step)) {
            let at = switch + ms(step);

            assert_eq!(island.shape(MONITOR, at), shape);

            if let [now] = shown(at)[..] {
                match (last.0 == notifications, now.0 == notifications) {
                    (true, true) => assert!(now.1 <= last.1, "Notifications grew at {step} ms"),
                    (false, false) => assert!(now.1 >= last.1, "Launcher dipped at {step} ms"),
                    (true, false) => handover = Some((last.1, now.1)),
                    (false, true) => panic!("Notifications came back at {step} ms"),
                }

                last = now;
            } else {
                assert_eq!(shown(at), [], "both at {step} ms");
            }

            step += 1;

            assert!(step < 1_000, "never settled");
        }

        let (out, into) = handover.expect("never handed over to Launcher");

        assert!(out < 0.1 && into < 0.1, "handed over at {out} -> {into}");
        assert_eq!(shown(switch + ms(step)), [(launcher, 1.0)]);
    }

    // input that changes no Presentation starts no motion
    #[test]
    fn unchanged_presentation_stays_settled() {
        let now = Instant::now();
        let mut island = expanded(now);
        let later = now + Duration::from_secs(1);

        island.input(MONITOR, Input::Click(Segment::Primary), later);
        island.post(
            fixture::persistent(Id::new(Kind::Notification, "7"), Priority::Actionable),
            later,
        );

        assert!(island.settled(MONITOR, later));
    }

    #[test]
    fn every_monitor_is_focused_until_niri_says_which() {
        let now = Instant::now();
        let mut island = IslandService::new();

        assert!(island.focused(MONITOR) && island.focused("HDMI-A-1"));

        island.set_niri(Some(String::from("HDMI-A-1")), false, now);
        assert!(!island.focused(MONITOR) && island.focused("HDMI-A-1"));

        island.set_niri(None, false, now);
        assert!(island.focused(MONITOR) && island.focused("HDMI-A-1"));
    }

    // an open island under the pointer, with its grace running, morphs to rest and lets go of all
    #[test]
    fn overview_collapses_to_rest_and_drops_the_hold_and_the_timers() {
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        let mut island = compact(now);

        island.open(MONITOR, Surface::Controls, now);
        island.hover(MONITOR, false, true, now);
        assert_eq!(island.deadline(), Some(now + GRACE));

        island.set_niri(None, true, later);

        assert!(island.overview());
        assert_eq!(island.presentation(MONITOR), Presentation::Rest);
        assert_eq!(island.keyboard(MONITOR), Keyboard::None);
        assert_eq!(island.deadline(), None);
        assert!(!island.settled(MONITOR, later + ms(1)));
        assert_eq!(island.shape(MONITOR, later + Duration::from_secs(1)), REST);

        // IPC cannot open it meanwhile, nor take the keyboard
        island.open(MONITOR, Surface::Controls, later);
        assert_eq!(island.presentation(MONITOR), Presentation::Rest);
        assert_eq!(island.keyboard(MONITOR), Keyboard::None);

        // the primary comes back, the open Surface does not
        let closed = later + Duration::from_secs(1);
        island.set_niri(None, false, closed);

        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
        assert!(!island.settled(MONITOR, closed + ms(1)));
        assert_eq!(
            island.shape(MONITOR, closed + Duration::from_secs(1)),
            geometry::COMPACT
        );
    }

    #[test]
    fn opening_another_island_collapses_this_one() {
        let mut island = IslandService::new();
        let now = Instant::now();

        island.open(MONITOR, Surface::Controls, now);
        island.hover(MONITOR, true, true, now);
        island.hover(MONITOR, false, true, now);
        let later = now + ms(100);
        island.input("HDMI-A-1", Input::Click(Segment::Primary), later);

        assert!(island.expanded("HDMI-A-1"));
        assert!(!island.expanded(MONITOR));

        // its hold and its grace go with it, and it morphs back to rest
        assert_eq!(island.keyboard(MONITOR), Keyboard::None);
        assert_eq!(island.deadline(), None);
        assert!(!island.settled(MONITOR, later + ms(1)));
        assert_eq!(island.shape(MONITOR, later + Duration::from_secs(1)), REST);
    }

    const OTHER: &str = "HDMI-A-1";

    // the island after `command`, applied as the IPC handler does
    fn run(island: &mut IslandService, command: Command, now: Instant) -> Option<Effect> {
        let effect = island.resolve(command).expect("a focused output");

        if let Some(effect) = effect.clone() {
            island.apply(effect, now);
        }

        effect
    }

    fn focused_on(monitor: &str, now: Instant) -> IslandService {
        let mut island = IslandService::new();

        island.set_niri(Some(monitor.to_owned()), false, now);
        island
    }

    #[test]
    fn open_goes_to_the_focused_output_and_holds_the_keyboard() {
        let now = Instant::now();
        let mut island = focused_on(OTHER, now);

        assert_eq!(
            run(&mut island, Command::Open(Surface::Media), now),
            Some(Effect::Open(OTHER.to_owned(), Surface::Media))
        );
        assert_eq!(
            island.presentation(OTHER),
            Presentation::Expanded(Surface::Media)
        );
        assert_eq!(island.presentation(MONITOR), Presentation::Rest);
        assert_eq!(island.keyboard(OTHER), Keyboard::Exclusive);
    }

    #[test]
    fn open_switches_the_surface() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        run(&mut island, Command::Open(Surface::Media), now);

        assert_eq!(
            run(&mut island, Command::Open(Surface::Launcher), now),
            Some(Effect::Open(MONITOR.to_owned(), Surface::Launcher))
        );
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Launcher)
        );
    }

    #[test]
    fn opening_the_surface_showing_restarts_the_hold() {
        let now = Instant::now();
        let later = now + ms(4000);
        let mut island = focused_on(MONITOR, now);

        run(&mut island, Command::Open(Surface::Media), now);

        assert_eq!(
            run(&mut island, Command::Open(Surface::Media), later),
            Some(Effect::Open(MONITOR.to_owned(), Surface::Media))
        );
        assert_eq!(island.deadline(), Some(later + HOLD));

        island.expire(now + HOLD);
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Media)
        );
    }

    // under the pointer there is no hold to restart, so a repeat changes nothing and never writes
    #[test]
    fn opening_the_surface_showing_under_the_pointer_is_skipped() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.hover(MONITOR, true, true, now);
        run(&mut island, Command::Open(Surface::Media), now);

        assert_eq!(island.resolve(Command::Open(Surface::Media)), Ok(None));
    }

    #[test]
    fn open_on_the_focused_output_moves_the_open_island_there() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        run(&mut island, Command::Open(Surface::Controls), now);
        island.set_niri(Some(OTHER.to_owned()), false, now);

        // the same Surface open elsewhere is not showing on the focused output
        run(&mut island, Command::Toggle(Surface::Controls), now);

        assert_eq!(
            island.presentation(OTHER),
            Presentation::Expanded(Surface::Controls)
        );
        assert!(!island.expanded(MONITOR));
        assert_eq!(island.keyboard(MONITOR), Keyboard::None);
    }

    #[test]
    fn toggle_opens_switches_and_closes() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        run(&mut island, Command::Toggle(Surface::Media), now);
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Media)
        );

        run(&mut island, Command::Toggle(Surface::Controls), now);
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Controls)
        );

        assert_eq!(
            run(&mut island, Command::Toggle(Surface::Controls), now),
            Some(Effect::Collapse(MONITOR.to_owned()))
        );
        assert_eq!(island.presentation(MONITOR), Presentation::Rest);
        assert_eq!(island.keyboard(MONITOR), Keyboard::None);
    }

    #[test]
    fn close_collapses_only_the_surface_it_names() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        assert_eq!(island.resolve(Command::Close(Surface::Launcher)), Ok(None));

        run(&mut island, Command::Open(Surface::Controls), now);
        assert_eq!(island.resolve(Command::Close(Surface::Launcher)), Ok(None));

        assert_eq!(
            run(&mut island, Command::Close(Surface::Controls), now),
            Some(Effect::Collapse(MONITOR.to_owned()))
        );
        assert_eq!(island.presentation(MONITOR), Presentation::Rest);

        // open on another output, it is not the focused island's to close
        island.input(OTHER, Input::Click(Segment::Primary), now);
        assert_eq!(island.resolve(Command::Close(Surface::Controls)), Ok(None));
    }

    #[test]
    fn toggle_closes_a_pointer_opened_surface() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.input(MONITOR, Input::Click(Segment::Primary), now);
        run(&mut island, Command::Toggle(Surface::Controls), now);

        assert_eq!(island.presentation(MONITOR), Presentation::Rest);
    }

    #[test]
    fn collapse_closes_only_the_focused_island() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        assert_eq!(run(&mut island, Command::Collapse, now), None);

        island.input(OTHER, Input::Click(Segment::Primary), now);
        assert_eq!(run(&mut island, Command::Collapse, now), None);
        assert!(island.expanded(OTHER));

        island.set_niri(Some(OTHER.to_owned()), false, now);
        assert_eq!(
            run(&mut island, Command::Collapse, now),
            Some(Effect::Collapse(OTHER.to_owned()))
        );
        assert!(!island.expanded(OTHER));
    }

    #[test]
    fn without_niri_commands_go_to_the_open_island() {
        let now = Instant::now();
        let mut island = IslandService::new();

        assert_eq!(island.resolve(Command::Open(Surface::Media)), Err(NoFocus));
        assert_eq!(
            island.resolve(Command::Toggle(Surface::Media)),
            Err(NoFocus)
        );
        assert_eq!(island.resolve(Command::Collapse), Ok(None));

        island.input(OTHER, Input::Click(Segment::Primary), now);

        assert_eq!(
            run(&mut island, Command::Open(Surface::Media), now),
            Some(Effect::Open(OTHER.to_owned(), Surface::Media))
        );
        assert_eq!(
            run(&mut island, Command::Toggle(Surface::Media), now),
            Some(Effect::Collapse(OTHER.to_owned()))
        );
        assert_eq!(island.resolve(Command::Open(Surface::Media)), Err(NoFocus));

        island.input(OTHER, Input::Click(Segment::Primary), now);
        assert_eq!(
            run(&mut island, Command::Collapse, now),
            Some(Effect::Collapse(OTHER.to_owned()))
        );
    }

    #[test]
    fn overview_takes_no_command() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        run(&mut island, Command::Open(Surface::Media), now);
        island.set_niri(Some(MONITOR.to_owned()), true, now);

        for command in [
            Command::Open(Surface::Launcher),
            Command::Toggle(Surface::Media),
            Command::Close(Surface::Media),
            Command::Collapse,
        ] {
            assert_eq!(island.resolve(command.clone()), Ok(None), "{command:?}");
        }

        // the overview collapsed the island for good, so without niri nothing stands in for focus
        island.set_niri(None, false, now);
        assert_eq!(island.resolve(Command::Open(Surface::Media)), Err(NoFocus));
    }

    fn workspace() -> Activity {
        fixture::shown(Id::new(Kind::Workspace, MONITOR), Priority::Glance, OSD)
    }

    fn battery() -> Activity {
        Activity::new(
            Id::new(Kind::Battery, "BAT0"),
            Priority::Critical,
            Lifetime::Persistent,
            Scope::Global,
            Interrupt::Preempt,
        )
        .unwrap()
    }

    // brief, on the focused island, preempting
    fn call() -> Activity {
        Activity::new(
            Id::new(Kind::Notification, "call"),
            Priority::Critical,
            Lifetime::Transient(OSD),
            Scope::FocusedOutput,
            Interrupt::Preempt,
        )
        .unwrap()
    }

    const OSD: Duration = Duration::from_millis(1200);

    fn shown(island: &IslandService, monitor: &str, now: Instant) -> Option<Activity> {
        island.frame(monitor, now).primary
    }

    // the OSD floats over a pinned Peek, and leaves it as it was
    #[test]
    fn a_pinned_peek_stays_under_an_osd() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        let osd = fixture::shown(Id::new(Kind::Volume, "osd"), Priority::Feedback, OSD);

        island.post(media(), now);
        island.hover(MONITOR, true, true, now);
        island.input(MONITOR, Input::RightClick(Segment::Primary), now + ms(10));
        island.hover(MONITOR, false, true, now + ms(20));
        island.post(osd.clone(), now + ms(100));

        let frame = island.frame(MONITOR, now + ms(100));
        assert_eq!(frame.primary, Some(osd));
        assert!(island.floats(MONITOR, &frame));
        assert_eq!(island.presentation(MONITOR), Presentation::Peek);

        let gone = now + ms(100) + OSD;
        island.expire(gone);

        assert_eq!(shown(&island, MONITOR, gone), Some(media()));
        assert_eq!(island.presentation(MONITOR), Presentation::Peek);
        assert!(island.pinned(MONITOR));
    }

    // the accept case: shows, expires, and the persistent one returns with no re-post
    #[test]
    fn a_workspace_switch_over_a_persistent_shows_expires_and_returns() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.post(media(), now);
        island.post(workspace(), now + ms(100));

        let expiry = now + ms(100) + OSD;

        assert_eq!(shown(&island, MONITOR, now + ms(100)), Some(workspace()));
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
        assert_eq!(island.deadline(), Some(expiry));

        island.expire(expiry - ms(1));
        assert_eq!(
            island.get(MONITOR).content.target().activity,
            Some(workspace())
        );

        island.expire(expiry);
        assert_eq!(shown(&island, MONITOR, expiry), Some(media()));
        assert_eq!(island.get(MONITOR).content.target().activity, Some(media()));
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
        assert_eq!(island.deadline(), None);
    }

    // Compact to Compact keeps the shape while the body's phase times the crossfade.
    #[test]
    fn a_new_activity_in_the_same_form_crossfades() {
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        let mut island = focused_on(MONITOR, now);

        island.post(media(), now);
        assert!(island.settled(MONITOR, later));

        island.post(workspace(), later);

        assert!(!island.settled(MONITOR, later + ms(1)));
        assert_eq!(island.shape(MONITOR, later + ms(50)), geometry::COMPACT);
        assert_eq!(
            island.content(MONITOR, later)[0]
                .as_ref()
                .map(|(content, _)| content.activity.clone()),
            Some(Some(media()))
        );

        // a repost of the same Activity changes nothing on screen
        let settled = later + Duration::from_secs(1);
        island.post(workspace(), settled);
        assert!(island.settled(MONITOR, settled));
    }

    // another song in the same Media Activity dissolves in place, no crossfade leg, no morph
    #[test]
    fn a_new_track_dissolves_where_it_stands() {
        let song = |title: &str, playing| {
            media().with_detail(Detail::Media(Track {
                title: title.into(),
                artist: "Artist".into(),
                art: None,
                accent: None,
                playing,
            }))
        };
        let shown = |island: &IslandService, at| {
            island
                .content(MONITOR, at)
                .map(|shown| shown.map(|(content, opacity)| (content.activity, opacity)))
        };

        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        island.post(song("a", true), now);

        let later = now + Duration::from_secs(1);
        assert!(island.settled(MONITOR, later));

        island.post(song("b", true), later);

        assert_eq!(
            shown(&island, later),
            [None, Some((Some(song("b", true)), 1.0))]
        );
        assert_eq!(island.shape(MONITOR, later + ms(50)), geometry::COMPACT);

        let dissolve = island.track(MONITOR).unwrap();
        assert_eq!(dissolve.target().title, "b");
        assert_eq!(dissolve.from(later).map(|t| t.title.as_str()), Some("a"));
        assert!(!island.settled(MONITOR, later + ms(1)));

        // played or paused, it redraws where it stands
        let settled = later + Duration::from_secs(1);
        assert!(island.settled(MONITOR, settled));

        island.post(song("b", false), settled);
        assert!(island.settled(MONITOR, settled));
        assert!(!island.track(MONITOR).unwrap().target().playing);
    }

    // a Satellite coming out keeps the island asking for frames until it is in place
    #[test]
    fn a_satellite_coming_out_is_not_settled() {
        let timer = |key| fixture::persistent(Id::new(Kind::Timer, key), Priority::Ongoing);

        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        island.post(timer("a"), now);

        let later = now + Duration::from_secs(1);
        assert!(island.settled(MONITOR, later));

        island.post(timer("b"), later);
        assert_eq!(island.frame(MONITOR, later).satellites.len(), 1);
        assert!(!island.settled(MONITOR, later + ms(1)));
        assert!(island.settled(MONITOR, later + Duration::from_secs(1)));
    }

    fn timer(key: &str) -> Activity {
        fixture::persistent(Id::new(Kind::Timer, key), Priority::Ongoing)
    }

    // the ids a Split shows, primary then Satellite
    fn segments(island: &IslandService) -> (Option<Id>, Option<Id>) {
        let content = island.get(MONITOR).content.target();
        let id = |activity: &Option<Activity>| activity.as_ref().map(|a| a.id().clone());

        (id(&content.activity), id(&content.satellite))
    }

    // the top Satellite leaves the dots for the trailing segment, and comes back as one
    #[test]
    fn split_follows_the_frame_and_takes_the_top_satellite_from_the_dots() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        island.post(battery(), now);
        island.post(timer("a"), now);
        island.post(timer("b"), now);

        let later = now + Duration::from_secs(1);
        assert_eq!(island.presentation(MONITOR), Presentation::Split);
        assert_eq!(
            segments(&island),
            (Some(battery().id().clone()), Some(timer("b").id().clone()))
        );
        let dots = |island: &IslandService| -> Vec<Mark> {
            island
                .satellites(MONITOR)
                .shown(later)
                .into_iter()
                .map(|shown| shown.mark.clone())
                .collect()
        };
        assert_eq!(dots(&island), vec![Mark::Activity(timer("a"))]);

        island.withdraw(timer("a").id(), later);
        island.withdraw(timer("b").id(), later);
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
        assert_eq!(segments(&island), (Some(battery().id().clone()), None));
    }

    /*
     * a Peek out of a Split shows one Activity, so the top Satellite is drawn nowhere else: the
     * dots keep it unless it is the one peeked
     */
    #[test]
    fn a_peek_out_of_a_split_keeps_the_other_satellites_as_dots() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        island.post(battery(), now);
        island.post(timer("a"), now);
        island.post(timer("b"), now);

        // the pointer over the primary peeks it, and the top Satellite is a dot beside it
        island.hover(MONITOR, true, true, now);
        island.set_segment(MONITOR, Segment::Primary);
        island.expire(now + HOVER_DELAY);
        assert_eq!(island.presentation(MONITOR), Presentation::Peek);

        let later = now + Duration::from_secs(1);
        let dots = |island: &IslandService| -> Vec<Mark> {
            island
                .satellites(MONITOR)
                .shown(later)
                .into_iter()
                .map(|shown| shown.mark.clone())
                .collect()
        };
        assert_eq!(
            dots(&island),
            vec![Mark::Activity(timer("a")), Mark::Activity(timer("b"))]
        );
    }

    /*
     * along a side edge Peek and Tray are shorter than the pill they grow from, so a pointer still
     * at its end would be left out of the region (niri reports that as a leave) and the island
     * would collapse; on every edge the region holds where the pointer was until it moves on
     */
    #[test]
    fn a_small_form_growing_under_a_still_pointer_never_leaves_it_out() {
        use geometry::{COMPACT, Canvas, DEFAULT_LARGEST, Edge, Hang, REST, Side, input_area};

        let edges = [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right];
        let sides = [Side::Start, Side::Middle, Side::End];

        for (edge, side) in edges
            .into_iter()
            .flat_map(|edge| sides.map(|side| (edge, side)))
        {
            let hang = Hang { edge, side };
            let canvas = Canvas::around(DEFAULT_LARGEST, hang);
            let region = |island: &IslandService, at| {
                let shape = island.shape(MONITOR, at);
                let area = input_area(geometry::body(shape, hang, canvas), canvas);

                geometry::holding(area, island.under(MONITOR), hang, canvas)
            };
            let corners = |area: geometry::Rect| {
                let (right, bottom) = (area.right() - 1.0, area.y + area.height - 1.0);

                [
                    (area.x, area.y),
                    (right, area.y),
                    (area.x, bottom),
                    (right, bottom),
                ]
            };

            // Compact to Peek, Rest to Tray
            for (small, tray) in [(COMPACT, 0), (REST, 1)] {
                let now = Instant::now();
                let mut island = IslandService::new();
                island.resize((DEFAULT_LARGEST, TimePeek::ALL), HashMap::new(), hang, now);
                island.set_tray(tray, now);
                if small == COMPACT {
                    island.post(media(), now);
                }
                let settled = now + Duration::from_secs(1);
                let from = region(&island, settled);

                island.hover(MONITOR, true, true, settled);
                island.expire(settled + HOVER_DELAY);
                assert_ne!(island.presentation(MONITOR), Presentation::Compact);

                // every frame of the morph, the region still holds each corner the pointer may be at
                for step in 0..=60 {
                    let at = settled + HOVER_DELAY + ms(step * 16);
                    let region = region(&island, at);
                    for (x, y) in corners(from) {
                        assert!(
                            region.holds(x, y),
                            "{hang:?} {small:?} left ({x}, {y}) out at {step}"
                        );
                    }
                }

                // moved onto the body it grew into, the region is the body's alone again
                let later = settled + Duration::from_secs(2);
                let body = input_area(
                    geometry::body(island.shape(MONITOR, later), hang, canvas),
                    canvas,
                );
                island.moved(
                    MONITOR,
                    body.x + body.width / 2.0,
                    body.y + body.height / 2.0,
                    canvas,
                );
                assert_eq!(island.under(MONITOR), None, "{hang:?} {small:?}");
            }
        }
    }

    // the segment the pointer is on when the hover delay ends peeks, not the one it came in on
    #[test]
    fn hover_peeks_the_segment_under_the_pointer_when_the_delay_ends() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        island.post(battery(), now);
        island.post(timer("a"), now);

        island.hover(MONITOR, true, true, now);
        island.set_segment(MONITOR, Segment::Satellite);
        island.expire(now + HOVER_DELAY);

        assert_eq!(island.presentation(MONITOR), Presentation::Peek);
        assert_eq!(segments(&island), (Some(timer("a").id().clone()), None));

        // a Peek shows one Activity, so the top Satellite is a dot no more there either
        assert!(
            island
                .satellites(MONITOR)
                .shown(now + Duration::from_secs(1))
                .is_empty()
        );

        island.hover(MONITOR, false, true, now + HOVER_DELAY);
        island.expire(now + HOVER_DELAY + GRACE);
        assert_eq!(island.presentation(MONITOR), Presentation::Split);
    }

    /*
     * a pointer still on the right end of a smaller body acts on the top Satellite once the body
     * becomes Split under it, with no motion to report the move
     */
    #[test]
    fn a_body_becoming_split_under_a_still_pointer_acts_on_the_segment_there() {
        use geometry::{COMPACT, input_area};

        let right_end = |shape| {
            let hang = geometry::Hang::default();
            let canvas =
                geometry::Canvas::around(geometry::DEFAULT_LARGEST, geometry::Hang::default());
            let body = geometry::body(shape, hang, canvas);

            geometry::segment(
                input_area(body, canvas).right() - 1.0,
                body.y,
                0.0,
                hang,
                canvas,
                COMPACT.width,
            )
        };

        // in Compact, a Satellite arriving before the hover delay ends is the one that peeks
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        island.post(battery(), now);
        island.hover(MONITOR, true, true, now);
        island.set_segment(MONITOR, right_end(COMPACT));

        island.post(timer("a"), now + ms(50));
        assert_eq!(island.presentation(MONITOR), Presentation::Split);
        island.expire(now + HOVER_DELAY);
        assert_eq!(island.presentation(MONITOR), Presentation::Peek);
        assert_eq!(segments(&island), (Some(timer("a").id().clone()), None));

        // at Rest, which takes no hover, a right click on the settled Split pins the Satellite
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        island.hover(MONITOR, true, true, now);
        island.set_segment(MONITOR, right_end(REST));

        island.post(battery(), now);
        island.post(timer("a"), now);
        let settled = now + Duration::from_secs(1);
        assert!(island.settled(MONITOR, settled));
        assert_eq!(island.presentation(MONITOR), Presentation::Split);

        island.input(MONITOR, Input::RightClick(island.segment(MONITOR)), settled);
        assert_eq!(island.presentation(MONITOR), Presentation::Peek);
        assert!(island.pinned(MONITOR));
        assert_eq!(segments(&island), (Some(timer("a").id().clone()), None));
    }

    // the primary trading places with the top Satellite slides both, with no fade
    #[test]
    fn segments_trading_places_slide_and_keep_asking_for_frames() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        island.post(timer("a"), now);
        island.post(timer("b"), now + ms(10));

        let settled = now + Duration::from_secs(1);
        assert_eq!(
            segments(&island),
            (Some(timer("a").id().clone()), Some(timer("b").id().clone()))
        );
        assert!(island.settled(MONITOR, settled));
        assert_eq!(island.swap(MONITOR, settled), 0.0);

        // past the dwell the newer one of the same Priority takes over
        let swapped = now + Duration::from_secs(2);
        island.expire(swapped);
        assert_eq!(
            segments(&island),
            (Some(timer("b").id().clone()), Some(timer("a").id().clone()))
        );
        assert_eq!(island.swap(MONITOR, swapped), 1.0);
        assert_eq!(
            presentations(&island, swapped),
            [(Presentation::Split, 1.0)]
        );
        assert!(!island.settled(MONITOR, swapped + ms(60)));

        let mid = island.swap(MONITOR, swapped + ms(60));
        assert!(0.0 < mid && mid < 1.0, "{mid}");

        let late = swapped + Duration::from_secs(1);
        assert_eq!(island.swap(MONITOR, late), 0.0);
        assert!(island.settled(MONITOR, late));
    }

    // switching on through workspaces: each step moves the pager's mark where it stands, mid-morph
    // or settled
    #[test]
    fn a_moved_level_redraws_in_place() {
        let level = |index| {
            workspace().with_detail(Detail::Workspace(Workspace {
                index,
                count: 9,
                name: None,
            }))
        };
        let showing = |island: &IslandService, at| {
            island.content(MONITOR, at).map(|shown| {
                shown.map(|(content, opacity)| {
                    (content.activity.map(|a| a.detail().clone()), opacity)
                })
            })
        };

        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.post(media(), now);
        island.post(level(2), now + ms(500));

        // mid-morph, the step only changes what fades in
        let mid = now + ms(560);
        let before = showing(&island, mid);
        island.post(level(3), mid);
        let after = showing(&island, mid);

        assert_eq!(before[0], after[0]);
        assert_eq!(
            before[1].as_ref().map(|(_, o)| *o),
            after[1].as_ref().map(|(_, o)| *o)
        );
        assert_eq!(
            island.get(MONITOR).content.target().activity,
            Some(level(3))
        );

        let settled = now + Duration::from_secs(1);
        assert!(island.settled(MONITOR, settled));

        island.post(level(4), settled);
        assert!(island.settled(MONITOR, settled));
        assert_eq!(
            showing(&island, settled),
            [None, Some((Some(level(4).detail().clone()), 1.0))]
        );
    }

    #[test]
    fn a_workspace_switch_shows_only_on_the_focused_island() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.post(workspace(), now);

        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
        assert_eq!(island.presentation(OTHER), Presentation::Rest);

        // focus moves it, an untouched island included
        island.set_niri(Some(OTHER.to_owned()), false, now + ms(100));

        assert_eq!(island.presentation(MONITOR), Presentation::Rest);
        assert_eq!(island.presentation(OTHER), Presentation::Compact);
        assert_eq!(island.presentation("DP-1"), Presentation::Rest);
    }

    // Scope::Output never reaches the shared untouched frame, so the output has to be named
    // before sync or the satellite is missing until something touches that output
    #[test]
    fn an_urgent_workspace_shows_on_an_output_the_island_has_not_touched() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        let urgent = Activity::new(
            Id::new(Kind::Workspace, "urgent-3"),
            Priority::Ongoing,
            Lifetime::Persistent,
            Scope::Global,
            Interrupt::None,
        )
        .unwrap()
        .on_output(OTHER);

        island.post(urgent.clone(), now);

        let showing = |island: &IslandService, monitor, at| {
            island
                .satellites(monitor)
                .shown(at)
                .into_iter()
                .filter_map(|shown| match shown.mark {
                    Mark::Activity(activity) => Some(activity.id().clone()),
                    Mark::Overflow(_) => None,
                })
                .collect::<Vec<_>>()
        };

        let later = now + Duration::from_secs(1);
        assert_eq!(showing(&island, OTHER, later), [urgent.id().clone()]);
        assert!(showing(&island, MONITOR, later).is_empty());
        assert!(showing(&island, "DP-1", later).is_empty());
        assert!(island.frame(OTHER, later).primary.is_none());
        assert_eq!(
            island.frame(OTHER, later).satellites.as_slice(),
            std::slice::from_ref(&urgent)
        );
        assert!(island.frame(MONITOR, later).satellites.is_empty());

        // a later hover must not replace this island with the shared empty state
        island.hover(OTHER, true, false, later);
        assert_eq!(showing(&island, OTHER, later), [urgent.id().clone()]);

        island.withdraw(urgent.id(), later);
        let gone = later + Duration::from_secs(1);
        assert!(showing(&island, OTHER, gone).is_empty());
        assert!(island.frame(OTHER, gone).satellites.is_empty());
    }

    #[test]
    fn global_post_morphs_every_island_touched_or_not() {
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        let mut island = focused_on(MONITOR, now);

        island.post(media(), now);

        for monitor in [MONITOR, OTHER, "DP-1"] {
            assert_eq!(island.presentation(monitor), Presentation::Compact);
            assert!(!island.settled(monitor, now + ms(1)), "{monitor}");
            assert_eq!(island.shape(monitor, later), geometry::COMPACT, "{monitor}");
        }

        // touching one mid-morph keeps its motion
        let mid = now + ms(60);
        let shape = island.shape(OTHER, mid);

        island.hover(OTHER, true, true, mid);
        assert_eq!(island.shape(OTHER, mid), shape);

        island.withdraw(media().id(), later);

        for monitor in [MONITOR, OTHER, "DP-1"] {
            assert_eq!(
                island.presentation(monitor),
                Presentation::Rest,
                "{monitor}"
            );
        }
    }

    #[test]
    fn click_opens_the_surface_of_what_shows() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        let toast = fixture::shown(
            Id::new(Kind::Notification, "7"),
            Priority::Actionable,
            Duration::from_secs(5),
        );

        island.post(media(), now);
        island.post(toast, now);
        island.input(MONITOR, Input::Click(Segment::Primary), now);

        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Notifications)
        );
    }

    // listen() wakes when the primary's dwell ends, and the island moves on to the newer one
    #[test]
    fn the_island_follows_the_primary_once_its_dwell_ends() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        let history = fixture::persistent(Id::new(Kind::Notification, "7"), Priority::Media);

        island.post(media(), now);
        island.post(history, now + ms(100));
        assert_eq!(island.deadline(), Some(now + arbiter::DWELL));

        island.input(MONITOR, Input::Click(Segment::Primary), now + ms(200));
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Media)
        );
        island.input(MONITOR, Input::Collapse, now + ms(300));

        island.expire(now + arbiter::DWELL);
        island.input(
            MONITOR,
            Input::Click(Segment::Primary),
            now + arbiter::DWELL,
        );
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Notifications)
        );
    }

    #[test]
    fn critical_arriving_collapses_the_open_surface_once() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.post(media(), now);
        island.open(MONITOR, Surface::Media, now);
        island.post(battery(), now + ms(100));

        // the song is beside the battery now
        assert_eq!(island.presentation(MONITOR), Presentation::Split);
        assert_eq!(island.keyboard(MONITOR), Keyboard::None);
        assert_eq!(shown(&island, MONITOR, now + ms(100)), Some(battery()));

        // reopened over it, a repost of the same Activity leaves it open
        island.input(MONITOR, Input::Click(Segment::Primary), now + ms(200));
        island.post(battery(), now + ms(300));

        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Controls)
        );
    }

    // the same Id escalated to Critical arrives, though it was registered all along
    #[test]
    fn ongoing_activity_becoming_critical_preempts_open_surface() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        let low = fixture::persistent(Id::new(Kind::Battery, "BAT0"), Priority::Ongoing);

        island.post(low, now);
        island.open(MONITOR, Surface::Controls, now + ms(100));
        island.post(battery(), now + ms(200));

        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
        assert_eq!(island.keyboard(MONITOR), Keyboard::None);
        assert_eq!(shown(&island, MONITOR, now + ms(200)), Some(battery()));
    }

    // past its expiry it is gone, even before expire() sweeps it, so a repost arrives again
    #[test]
    fn expired_critical_reposted_preempts_again() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        let call = call();

        island.post(call.clone(), now);

        let expiry = now + OSD;

        island.open(MONITOR, Surface::Controls, expiry);
        island.post(call.clone(), expiry);

        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
        assert_eq!(shown(&island, MONITOR, expiry), Some(call));
    }

    #[test]
    fn a_focused_output_preempt_preempts_only_the_focused_island() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        let call = call();

        island.input(OTHER, Input::Click(Segment::Primary), now);
        island.post(call.clone(), now);
        assert!(island.expanded(OTHER));

        island.withdraw(call.id(), now);
        island.set_niri(Some(OTHER.to_owned()), false, now);
        island.post(call, now);
        assert!(!island.expanded(OTHER));
    }

    // its own Surface already shows it, so stays open; any other collapses
    #[test]
    fn a_preempt_leaves_its_own_surface_open() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        let countdown = Activity::new(
            Id::new(Kind::Session, "countdown"),
            Priority::Critical,
            Lifetime::Persistent,
            Scope::Global,
            Interrupt::Preempt,
        )
        .unwrap();

        island.open(MONITOR, Surface::Session, now);
        island.input(MONITOR, Input::RightClick(Segment::Primary), now);
        island.post(countdown.clone(), now + ms(100));
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Session)
        );
        assert!(island.pinned(MONITOR));

        island.withdraw(countdown.id(), now + ms(200));
        island.open(MONITOR, Surface::Launcher, now + ms(200));
        island.post(countdown.clone(), now + ms(300));
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
        assert_eq!(shown(&island, MONITOR, now + ms(300)), Some(countdown));

        // any Kind with a Surface of its own
        let urgent = Activity::new(
            Id::new(Kind::Notification, "urgent"),
            Priority::Critical,
            Lifetime::Persistent,
            Scope::Global,
            Interrupt::Preempt,
        )
        .unwrap();

        island.open(MONITOR, Surface::Notifications, now + ms(400));
        island.post(urgent, now + ms(500));
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Notifications)
        );
    }

    #[test]
    fn critical_never_preempts_under_the_overview() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.set_niri(Some(MONITOR.to_owned()), true, now);
        island.post(battery(), now);
        assert_eq!(island.presentation(MONITOR), Presentation::Rest);

        island.set_niri(Some(MONITOR.to_owned()), false, now);
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
    }

    #[test]
    fn debug_commands_post_withdraw_and_toggle_dnd() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        assert_eq!(
            island.resolve(Command::Withdraw(media().id().clone())),
            Ok(None)
        );

        run(&mut island, Command::Post(media()), now);
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);

        run(&mut island, Command::Withdraw(media().id().clone()), now);
        assert_eq!(island.presentation(MONITOR), Presentation::Rest);

        assert_eq!(
            run(&mut island, Command::ToggleDnd, now),
            Some(Effect::Dnd(true))
        );
        assert!(island.dnd());
        assert_eq!(
            run(&mut island, Command::ToggleDnd, now),
            Some(Effect::Dnd(false))
        );
        assert!(!island.dnd());

        // setting it as it is writes nothing
        assert_eq!(island.resolve(Command::SetDnd(false)), Ok(None));
        assert_eq!(
            run(&mut island, Command::SetDnd(true), now),
            Some(Effect::Dnd(true))
        );
        assert_eq!(island.resolve(Command::SetDnd(true)), Ok(None));
        assert_eq!(
            run(&mut island, Command::SetDnd(false), now),
            Some(Effect::Dnd(false))
        );

        // the overview hides what they post, it does not refuse them
        island.set_niri(Some(MONITOR.to_owned()), true, now);
        assert_eq!(
            island.resolve(Command::Post(media())),
            Ok(Some(Effect::Post(media())))
        );
    }

    #[test]
    fn dnd_hides_a_toast_and_brings_it_back() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        let toast = fixture::shown(
            Id::new(Kind::Notification, "7"),
            Priority::Passive,
            Duration::from_secs(5),
        );

        island.post(toast.clone(), now);
        island.set_dnd(true, now + ms(100));
        assert_eq!(island.presentation(MONITOR), Presentation::Rest);

        island.set_dnd(false, now + ms(200));
        assert_eq!(shown(&island, MONITOR, now + ms(200)), Some(toast));
    }

    const AUTO: Duration = Duration::from_secs(3);

    // a Notification that opens its own Surface for AUTO
    fn arriving(key: &str, priority: Priority, lifetime: Lifetime) -> Activity {
        Activity::new(
            Id::new(Kind::Notification, key),
            priority,
            lifetime,
            Scope::Global,
            Interrupt::AutoExpand(AUTO),
        )
        .unwrap()
    }

    fn auto(key: &str) -> Activity {
        arriving(key, Priority::Passive, Lifetime::Persistent)
    }

    #[test]
    fn auto_expand_opens_its_surface_then_restores() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.post(media(), now);
        island.post(auto("7"), now);

        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Notifications)
        );

        // nobody opened it, so it holds no keyboard and nothing but its own time closes it
        assert_eq!(island.keyboard(MONITOR), Keyboard::OnDemand);
        assert_eq!(island.deadline(), Some(now + AUTO));

        island.expire(now + AUTO - ms(1));
        assert!(island.expanded(MONITOR));

        island.expire(now + AUTO);
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
        assert_eq!(island.deadline(), None);
    }

    // its Module is off: the Notification still shows Compact, and a pending restore stays pending
    #[test]
    fn a_withheld_surface_neither_auto_expands_nor_opens_on_command() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);
        island.withhold(&[Surface::Notifications, Surface::Launcher]);

        island.post(auto("7"), now);
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
        assert_eq!(island.deadline(), None);

        for command in [
            Command::Open(Surface::Notifications),
            Command::Toggle(Surface::Launcher),
        ] {
            assert_eq!(run(&mut island, command, now), None);
        }
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
        assert_eq!(island.keyboard(MONITOR), Keyboard::None);
    }

    #[test]
    fn auto_expand_gives_back_a_surface_the_user_had_open() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.open(MONITOR, Surface::Controls, now);
        island.post(auto("7"), now + ms(100));
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Notifications)
        );
        assert!(!island.held(MONITOR));

        let until = now + ms(100) + AUTO;
        island.expire(until);

        // as it was: held, and collapsing after a whole hold again
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Controls)
        );
        assert!(island.held(MONITOR));
        assert_eq!(island.deadline(), Some(until + HOLD));
    }

    #[test]
    fn displacing_a_surface_closes_only_it_and_leaves_an_auto_expand_pending() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.open(MONITOR, Surface::Launcher, now);
        island.displace(Surface::Session, now);
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Launcher)
        );

        island.open(MONITOR, Surface::Session, now);
        island.input(MONITOR, Input::RightClick(Segment::Primary), now);
        island.displace(Surface::Session, now);
        assert_eq!(island.presentation(MONITOR), Presentation::Rest);
        assert!(!island.pinned(MONITOR));

        // one an AutoExpand would give back stays closed
        island.open(MONITOR, Surface::Session, now);
        island.post(auto("7"), now + ms(100));
        island.displace(Surface::Session, now + ms(200));
        assert!(!island.expanded(MONITOR));
        island.expire(now + ms(100) + AUTO);
        assert!(!island.expanded(MONITOR));

        // another's AutoExpand is left pending, so still gives back what it collapsed
        let later = now + AUTO * 2;
        island.open(MONITOR, Surface::Controls, later);
        island.post(auto("8"), later);
        island.displace(Surface::Session, later + ms(100));
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Notifications)
        );
        island.expire(later + AUTO);
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Controls)
        );
    }

    #[test]
    fn auto_expand_gives_back_the_island_it_collapsed() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.hover(OTHER, true, true, now);
        island.input(OTHER, Input::Click(Segment::Primary), now);
        island.input(OTHER, Input::RightClick(Segment::Primary), now);
        island.post(auto("7"), now);

        // the Notification is Global, so the collapsed island shows it
        assert_eq!(island.presentation(OTHER), Presentation::Compact);
        assert!(island.expanded(MONITOR));

        island.expire(now + AUTO);

        assert_eq!(
            island.presentation(OTHER),
            Presentation::Expanded(Surface::Controls)
        );
        assert!(island.pinned(OTHER));
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
    }

    #[test]
    fn auto_expand_gives_back_a_peek_only_with_its_primary() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.post(media(), now);
        island.input(MONITOR, Input::RightClick(Segment::Primary), now);
        assert_eq!(island.presentation(MONITOR), Presentation::Peek);

        island.post(auto("7"), now);
        island.expire(now + AUTO);
        assert_eq!(island.presentation(MONITOR), Presentation::Peek);
        assert!(island.pinned(MONITOR));

        island.post(auto("8"), now + AUTO);
        island.withdraw(media().id(), now + AUTO);
        island.withdraw(auto("7").id(), now + AUTO);
        island.withdraw(auto("8").id(), now + AUTO);
        island.expire(now + AUTO * 2);
        assert_eq!(island.presentation(MONITOR), Presentation::Rest);
    }

    // the pointer coming and going is no choice, so the Surface still goes back
    #[test]
    fn hover_alone_keeps_the_restore() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.post(media(), now);
        island.post(auto("7"), now);
        island.hover(MONITOR, true, true, now + ms(100));
        island.hover(MONITOR, false, true, now + ms(200));

        assert_eq!(island.deadline(), Some(now + AUTO));

        island.expire(now + AUTO);
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
    }

    // the pointer still on it at its end keeps it open, then it waits like one the user opened
    #[test]
    fn the_pointer_on_it_at_the_deadline_keeps_it_open() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.post(media(), now);
        island.post(auto("7"), now);
        island.hover(MONITOR, true, true, now + ms(100));

        island.expire(now + AUTO);
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Notifications)
        );
        assert!(!island.auto());
        assert_eq!(island.deadline(), None);

        let out = now + AUTO + ms(500);
        island.hover(MONITOR, false, true, out);
        assert_eq!(island.deadline(), Some(out + GRACE));

        island.expire(out + GRACE);
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
    }

    // a Preempt is policy, not choice: the islands go back, then it preempts as it would have
    #[test]
    fn a_preempt_meanwhile_preempts_what_was_there() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.open(MONITOR, Surface::Controls, now);
        island.post(auto("7"), now);
        island.post(battery(), now + ms(100));

        assert!(!island.auto());
        assert!(!island.expanded(MONITOR));
        assert!(!island.held(MONITOR));
        assert_eq!(shown(&island, MONITOR, now + ms(100)), Some(battery()));

        island.expire(now + AUTO);
        assert!(!island.expanded(MONITOR));
    }

    // one on the focused island gives back an island it does not reach, which then stays
    #[test]
    fn a_focused_output_preempt_meanwhile_gives_back_the_other_island() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.hover(OTHER, true, true, now);
        island.input(OTHER, Input::Click(Segment::Primary), now);
        island.input(OTHER, Input::RightClick(Segment::Primary), now);
        island.post(auto("7"), now);
        island.post(call(), now + ms(100));

        assert!(!island.auto());
        assert!(!island.expanded(MONITOR));
        assert_eq!(
            island.presentation(OTHER),
            Presentation::Expanded(Surface::Controls)
        );
        assert!(island.pinned(OTHER));

        island.expire(now + AUTO);
        assert_eq!(
            island.presentation(OTHER),
            Presentation::Expanded(Surface::Controls)
        );
    }

    // a toast DND silences, though it preempts
    fn silenced() -> Activity {
        Activity::new(
            Id::new(Kind::Notification, "silenced"),
            Priority::Passive,
            Lifetime::Transient(Duration::from_secs(5)),
            Scope::FocusedOutput,
            Interrupt::Preempt,
        )
        .unwrap()
    }

    // DND drops it, so nothing arrived and nothing is preempted
    #[test]
    fn a_silenced_preempt_preempts_nothing() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.set_dnd(true, now);
        island.open(MONITOR, Surface::Controls, now);
        island.post(silenced(), now + ms(100));

        assert!(!island.arbiter.contains(silenced().id()));
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Controls)
        );
        assert!(island.held(MONITOR));
        assert_eq!(island.deadline(), Some(now + HOLD));
    }

    // nor does it disturb a pending restore
    #[test]
    fn a_silenced_preempt_keeps_a_pending_restore() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.open(MONITOR, Surface::Controls, now);
        island.post(auto("7"), now);
        island.set_dnd(true, now + ms(50));
        island.post(silenced(), now + ms(100));

        assert!(island.auto());
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Notifications)
        );

        island.expire(now + AUTO);
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Controls)
        );
    }

    type Act = fn(&mut IslandService, Instant);

    // any explicit action takes the islands over: nothing is given back
    #[test]
    fn a_user_action_meanwhile_keeps_their_choice() {
        let now = Instant::now();
        let later = now + ms(100);
        let actions: [(&str, Act); 6] = [
            ("click", |island, now| {
                island.input(MONITOR, Input::Click(Segment::Primary), now)
            }),
            ("pin", |island, now| {
                island.input(MONITOR, Input::RightClick(Segment::Primary), now)
            }),
            ("collapse", |island, now| {
                island.input(MONITOR, Input::Collapse, now)
            }),
            ("open", |island, now| {
                island.open(MONITOR, Surface::Launcher, now)
            }),
            ("key", |island, now| island.attend(MONITOR, now)),
            ("press", |island, now| island.claim(now)),
        ];

        for (action, act) in actions {
            let mut island = focused_on(MONITOR, now);

            island.post(media(), now);
            island.post(auto("7"), now);
            island.hover(MONITOR, true, true, now);
            act(&mut island, later);

            let chosen = island.presentation(MONITOR);
            assert!(!island.auto(), "{action}");

            // under the pointer, nothing closes what the user chose
            island.expire(now + AUTO);
            assert_eq!(island.presentation(MONITOR), chosen, "{action}");
        }
    }

    // claimed with the pointer away, it waits like one the user opened and left
    #[test]
    fn a_claimed_surface_collapses_after_the_grace() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.post(media(), now);
        island.post(auto("7"), now);
        island.claim(now + ms(100));

        assert_eq!(island.deadline(), Some(now + ms(100) + GRACE));

        island.expire(now + ms(100) + GRACE);
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
    }

    // a repost is no new arrival, so a Surface the user closed stays closed
    #[test]
    fn a_repost_does_not_expand_again() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.post(auto("7"), now);
        island.input(MONITOR, Input::Collapse, now + ms(100));
        island.post(auto("7"), now + ms(200));

        assert!(!island.expanded(MONITOR));
    }

    // a second gives back what was there before the first, at its own end
    #[test]
    fn a_second_auto_expand_keeps_the_first_prior() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.open(MONITOR, Surface::Controls, now);
        island.post(auto("7"), now);

        let media = Activity::new(
            Id::new(Kind::Media, "spotify"),
            Priority::Media,
            Lifetime::Persistent,
            Scope::Global,
            Interrupt::AutoExpand(AUTO),
        )
        .unwrap();
        island.post(media, now + ms(1000));
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Media)
        );

        island.expire(now + AUTO);
        assert!(island.expanded(MONITOR));

        island.expire(now + ms(1000) + AUTO);
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Controls)
        );
    }

    #[test]
    fn no_auto_expand_under_the_overview_or_dnd() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.set_niri(Some(MONITOR.to_owned()), true, now);
        island.post(auto("7"), now);
        island.set_niri(Some(MONITOR.to_owned()), false, now);
        assert!(!island.expanded(MONITOR));
        assert_eq!(island.deadline(), None);

        // DND drops the toast, so nothing arrived to open anything
        island.set_dnd(true, now);
        island.post(
            arriving("8", Priority::Passive, Lifetime::Transient(OSD)),
            now,
        );
        assert!(!island.expanded(MONITOR));
    }

    // the overview opening ends the Surface for good, so nothing comes back after it
    #[test]
    fn the_overview_ends_a_pending_restore() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.open(MONITOR, Surface::Controls, now);
        island.post(auto("7"), now);
        island.set_niri(Some(MONITOR.to_owned()), true, now + ms(100));
        island.set_niri(Some(MONITOR.to_owned()), false, now + ms(200));
        island.expire(now + AUTO);

        assert!(!island.expanded(MONITOR));
    }

    #[test]
    fn floats_is_true_when_raised_with_transient_feedback() {
        let now = Instant::now();
        let mut island = IslandService::new();
        let feedback = fixture::shown(
            Id::new(Kind::Volume, "default"),
            Priority::Feedback,
            Duration::from_secs(2),
        );
        let frame = Frame {
            primary: Some(feedback),
            satellites: Vec::new(),
            overflow: 0,
        };

        // At rest with no banner, floats is false
        assert_eq!(island.presentation(MONITOR), Presentation::Rest);
        assert!(!island.floats(MONITOR, &frame));

        // When expanded (e.g. Controls), floats is true so underlying content is preserved
        island.open(MONITOR, Surface::Controls, now);
        assert!(matches!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Controls)
        ));
        assert!(island.floats(MONITOR, &frame));

        // When collapsed, floats is false again
        island.input(MONITOR, Input::Collapse, now);
        assert!(!island.floats(MONITOR, &frame));
    }

    #[test]
    fn a_press_swells_on_a_short_spring_and_the_release_returns_it() {
        let now = Instant::now();
        let mut island = IslandService::new();

        assert_eq!(island.press_scale(MONITOR, now), 1.0);
        assert!(island.press_settled(MONITOR, now));

        island.set_pressed(MONITOR, true, now);
        assert_eq!(island.press_scale(MONITOR, now), 1.0);
        assert!(island.press_scale(MONITOR, now + ms(45)) > 1.0);
        assert!(!island.press_settled(MONITOR, now + ms(45)));

        // Another monitor stays completely unscaled while MONITOR swells and settles.
        assert_eq!(island.press_scale("DP-1", now + ms(45)), 1.0);
        assert!(island.press_settled("DP-1", now + ms(45)));

        let held = now + Duration::from_secs(1);
        assert_eq!(island.press_scale(MONITOR, held), PRESS_SCALE);
        assert!(island.press_settled(MONITOR, held));

        island.set_pressed(MONITOR, false, held);
        let falling = island.press_scale(MONITOR, held + ms(45));
        assert!(falling < PRESS_SCALE && falling > 1.0);
        assert!(!island.press_settled(MONITOR, held + ms(45)));
        assert_eq!(island.press_scale("DP-1", held + ms(45)), 1.0);
        assert!(island.press_settled("DP-1", held + ms(45)));
        assert_eq!(
            island.press_scale(MONITOR, held + Duration::from_secs(1)),
            1.0
        );
        assert!(island.press_settled(MONITOR, held + Duration::from_secs(1)));
    }

    #[test]
    fn a_press_already_held_is_not_written_again() {
        let now = Instant::now();
        let (mut once, mut twice) = (IslandService::new(), IslandService::new());

        once.set_pressed(MONITOR, true, now);
        twice.set_pressed(MONITOR, true, now);
        twice.set_pressed(MONITOR, true, now + ms(30));

        // a second write would restart the leg, and the two would part after it
        for at in [10, 30, 45, 60, 90] {
            assert_eq!(
                once.press_scale(MONITOR, now + ms(at)),
                twice.press_scale(MONITOR, now + ms(at))
            );
        }
    }

    #[test]
    fn reduced_motion_never_swells() {
        let now = Instant::now();
        let mut island = IslandService::new();
        island.retime(Timings {
            motion: Mode::Reduced,
            ..Timings::default()
        });

        island.set_pressed(MONITOR, true, now);
        assert_eq!(island.press_scale(MONITOR, now), 1.0);
        assert_eq!(island.press_scale(MONITOR, now + ms(45)), 1.0);
        assert_eq!(
            island.press_scale(MONITOR, now + Duration::from_secs(1)),
            1.0
        );
        assert!(island.press_settled(MONITOR, now));

        // turning motion back on under the same held press does not jump to the old target
        island.retime(Timings::default());
        assert_eq!(
            island.press_scale(MONITOR, now + Duration::from_secs(1)),
            1.0
        );
    }

    #[test]
    fn auth_keeps_keyboard_and_blocks_pin_commands_and_preemption_until_displaced() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.open(MONITOR, Surface::Auth, now);
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Auth)
        );
        assert!(island.held(MONITOR));
        assert_eq!(island.keyboard(MONITOR), Keyboard::Exclusive);

        // Right-click cannot pin Auth or release the held keyboard.
        island.input(MONITOR, Input::RightClick(Segment::Primary), now);
        assert!(!island.pinned(MONITOR));
        assert!(island.held(MONITOR));
        assert_eq!(island.keyboard(MONITOR), Keyboard::Exclusive);

        // Collapse, Preempt, AutoExpand, and other-monitor expand all leave Auth intact.
        island.input(MONITOR, Input::Collapse, now);
        island.post(battery(), now);
        island.post(auto("auth-blocked"), now);
        island.open(OTHER, Surface::Controls, now);
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Auth)
        );
        assert!(!island.expanded(OTHER));
        assert!(island.held(MONITOR));

        // Surface/peek IPC commands are no-ops, while Activity/DND commands still resolve.
        for command in [
            Command::Collapse,
            Command::PeekDown,
            Command::PeekUp,
            Command::Open(Surface::Controls),
            Command::Toggle(Surface::Launcher),
            Command::Close(Surface::Auth),
        ] {
            assert_eq!(island.resolve(command.clone()), Ok(None), "{command:?}");
        }
        assert_eq!(
            island.resolve(Command::ToggleDnd),
            Ok(Some(Effect::Dnd(true)))
        );

        // Overview opening after Auth is visible keeps Auth open; displace closes it.
        island.set_niri(Some(MONITOR.to_owned()), true, now);
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Auth)
        );
        assert_eq!(island.keyboard(MONITOR), Keyboard::Exclusive);

        island.displace(Surface::Auth, now);
        assert_eq!(island.presentation(MONITOR), Presentation::Rest);
        assert!(!island.held(MONITOR));
        assert_eq!(island.keyboard(MONITOR), Keyboard::None);
    }

    #[test]
    fn auto_expand_restores_pinned_peek_on_other_monitor() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.post(media(), now);
        island.input(OTHER, Input::RightClick(Segment::Primary), now);
        assert_eq!(island.presentation(OTHER), Presentation::Peek);
        assert!(island.pinned(OTHER));

        island.post(auto("7"), now + ms(50));
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Notifications)
        );
        assert_eq!(island.presentation(OTHER), Presentation::Compact);
        assert!(!island.pinned(OTHER));

        island.expire(now + ms(50) + AUTO);
        assert_eq!(island.presentation(OTHER), Presentation::Peek);
        assert!(island.pinned(OTHER));
    }

    #[test]
    fn peek_up_during_auto_expand_clears_saved_hold_without_claiming() {
        let now = Instant::now();
        let mut island = focused_on(MONITOR, now);

        island.post(media(), now);
        let down = island.resolve(Command::PeekDown).unwrap().unwrap();
        island.apply(down, now + ms(10));
        assert_eq!(island.presentation(MONITOR), Presentation::Peek);
        assert!(island.presentations.holding(MONITOR));

        island.post(auto("7"), now + ms(20));
        assert_eq!(
            island.presentation(MONITOR),
            Presentation::Expanded(Surface::Notifications)
        );
        assert!(island.auto());

        let up = island.resolve(Command::PeekUp).unwrap().unwrap();
        island.apply(up, now + ms(30));

        // Releasing PeekUp must not prematurely claim AutoExpand, and a duplicate PeekUp is a no-op.
        assert!(island.auto());
        assert_eq!(island.resolve(Command::PeekUp), Ok(None));

        island.expire(now + ms(20) + AUTO);
        assert!(!island.auto());
        assert_eq!(island.presentation(MONITOR), Presentation::Compact);
        assert!(!island.presentations.holding(MONITOR));
    }

    #[test]
    fn sync_banners_and_fullscreen_cover_control_feedback_floating() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "island::service::tests::sync_banners_and_fullscreen_cover_child",
                "--nocapture",
            ])
            .env("KANADE_TEST_SYNC_BANNERS", "1")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn sync_banners_and_fullscreen_cover_child() {
        use crate::banners::{Banner, Banners};
        use crate::sources::fullscreen::Fullscreen;
        use crate::sources::notifications::Urgency;
        use kanade_runtime::{Monitor, service};

        if std::env::var_os("KANADE_TEST_SYNC_BANNERS").is_none() {
            return;
        }

        let cfg = crate::config::Config::default();
        crate::modules::resolve_fixture(&cfg);
        crate::config::install(cfg);

        Monitors::publish(vec![Monitor {
            name: MONITOR.to_owned(),
            width: 1920,
            height: 1080,
        }]);
        service::watch::<Banners>(|| {
            let mut island = IslandService::write();
            if !island.sync_banners(Instant::now()) {
                island.quiet();
            }
        });

        let now = Instant::now();
        let feedback = fixture::shown(
            Id::new(Kind::Volume, "default"),
            Priority::Feedback,
            Duration::from_secs(30),
        );
        let frame = Frame {
            primary: Some(feedback.clone()),
            satellites: Vec::new(),
            overflow: 0,
        };

        IslandService::write().set_niri(Some(MONITOR.to_owned()), false, now);
        IslandService::write().post(feedback, now);
        assert!(!IslandService::read().floats(MONITOR, &frame));
        assert_eq!(
            IslandService::read().presentation(MONITOR),
            Presentation::Compact
        );

        let banner = Banner {
            id: 42,
            version: 1,
            toast: Default::default(),
            urgency: Urgency::Critical,
            default: false,
            actions: Vec::new(),
            reply: None,
            history: true,
            bypass_dnd: true,
            timeout: None,
        };

        Banners::write().arrive(banner, false, now);
        service::derive();
        assert!(crate::banners::active(MONITOR));
        assert!(IslandService::read().floats(MONITOR, &frame));
        assert_eq!(
            IslandService::read().presentation(MONITOR),
            Presentation::Rest
        );

        // Fullscreen covering MONITOR keeps the Layer::Top banner beneath it, so OSD must not float.
        Fullscreen::write().shown.insert(
            MONITOR.to_owned(),
            crate::sources::niri::Showing {
                app_id: Some(String::from("game")),
                tile: (1920.0, 1080.0),
                fullscreen: true,
            },
        );
        assert!(IslandService::write().sync_banners(Instant::now()));
        assert!(!IslandService::read().floats(MONITOR, &frame));
        assert_eq!(
            IslandService::read().presentation(MONITOR),
            Presentation::Compact
        );

        // Clear fullscreen, then close the banner: banner arrival/clearance restores via derive().
        Fullscreen::write().shown.clear();
        assert!(IslandService::write().sync_banners(Instant::now()));
        assert!(IslandService::read().floats(MONITOR, &frame));
        assert_eq!(
            IslandService::read().presentation(MONITOR),
            Presentation::Rest
        );

        Banners::write().close(42, Instant::now());
        service::derive();
        assert!(!crate::banners::active(MONITOR));
        assert!(!IslandService::read().floats(MONITOR, &frame));
        assert_eq!(
            IslandService::read().presentation(MONITOR),
            Presentation::Compact
        );
    }
}
