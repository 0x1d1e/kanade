//! Local calendars (ADR 0015, docs/archived/design.md Calendar): the events of the iCalendar (`.ics`)
//! files under `calendar.paths`, else `$XDG_DATA_HOME/calendars`, which is where vdirsyncer and
//! khal keep theirs, a directory of `.ics` files for each calendar, and of the files
//! `google-calendar` and `caldav` sync (ADR 0016, ADR 0044). Kanade only reads them; nothing here
//! talks to a network or holds an account.
//!
//! The files are read on this source's thread, parsed whole into `Calendars`, and read again
//! after a change under a watched place settles, or a config reload. The watch is inotify on each
//! directory, each subdirectory of it and each file named on its own, or the nearest parent while
//! one does not exist yet, so watching costs no idle wakeups.
//!
//! The Calendar Surface asks `occurrences`, off its draw thread, for the days it shows:
//! recurrences, their exceptions and time zones come from calcard, each moment then becomes local
//! time through `clock`. A rule is started again just before those days, so one begun long ago
//! expands near them, not from its first occurrence, and a change to it and the occurrences after
//! goes on from there. One that still runs to the limit near those days makes the result partial,
//! which the agenda tells.
//! An occurrence keeps its absolute start and end for order and length; its local times are for
//! showing, and read backwards across a change back from summer time.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use calcard::common::PartialDateTime;
use calcard::common::timezone::Tz;
use calcard::icalendar::dates::TimeOrDelta;
use calcard::icalendar::timezone::TzResolver;
use calcard::icalendar::{
    ICalendar, ICalendarAction, ICalendarComponent, ICalendarComponentType, ICalendarDay,
    ICalendarDuration, ICalendarEntry, ICalendarFrequency, ICalendarMonth, ICalendarParameterName,
    ICalendarParameterValue, ICalendarProperty, ICalendarRecurrenceRule, ICalendarRelated,
    ICalendarStatus, ICalendarValue, ICalendarWeekday,
};
use calcard::{Entry, Parser};
use chrono::{
    DateTime, Datelike, Days, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, TimeZone, Timelike,
    Weekday,
};
use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask, Watches};
use kanade_runtime::{MutexExt, service::Service};

use super::{google, meeting, subscriptions};
use crate::{clock, config, modules, supervise};

pub mod add;

// where the calendars are without `calendar.paths`, under the XDG data directory
const DIRECTORY: &str = "calendars";

// a save is several events, and a sync writes many files at once
const DEBOUNCE: Duration = Duration::from_millis(150);

// how deep a directory's subdirectories are read, past any nesting a sync tool makes
const DEPTH: usize = 8;

// a file larger is no calendar a person keeps, and is not read
const LARGEST: u64 = 32 * 1024 * 1024;

// the occurrences one file may expand to for a range, so one runaway rule costs a bounded time
const LIMIT: usize = 100_000;

// the calendars as last read
#[derive(Clone, Default)]
pub struct Calendars {
    // each read, so a view knows to ask again
    pub generation: u64,

    /*
     * changes on each read that finds files after none, or none after some, so a view never shows
     * the events of files gone for those found after none
     */
    pub found: u64,

    // the `.ics` files found, read or not
    pub files: usize,

    // today's events, for the time's Peek
    pub upcoming: Upcoming,

    // the events Kanade keeps in files of its own (ADR 0045) first, `own` of them, then the rest
    calendars: Arc<[ICalendar]>,
    own: usize,
}

/*
 * the events of a day, expanded on the reading thread, and again on its own when the day turns,
 * so the time's Peek never expands on its draw thread
 */
#[derive(Clone, Default)]
pub struct Upcoming {
    day: Option<NaiveDate>,
    events: Arc<[Occurrence]>,
}

impl Upcoming {
    fn of(calendars: &[ICalendar], day: NaiveDate) -> Self {
        let events = occurrences(calendars, day, day + Days::new(1), clock::local_time);

        Upcoming {
            day: Some(day),
            events: events.occurrences.into(),
        }
    }
}

impl Service for Calendars {
    fn new() -> Self {
        Calendars::default()
    }

    fn listen() {}
}

impl Calendars {
    // the events that fall on the days from `from` until `to`, in local time
    pub fn occurrences(&self, from: NaiveDate, to: NaiveDate) -> Events {
        let (own, others) = self.calendars.split_at(self.own);
        let mut events = occurrences(own, from, to, clock::local_time);
        let mut others = occurrences(others, from, to, clock::local_time);

        // a UID alone does not make an event Kanade's: a copy of its file elsewhere carries it too
        for occurrence in &mut others.occurrences {
            occurrence.added = None;
        }

        events.partial |= others.partial;
        events.occurrences.append(&mut others.occurrences);
        sort(&mut events.occurrences);
        events
    }

    // the events from `range.0` until `range.1`, in seconds since the epoch, with their alarms
    pub fn reminded(&self, range: (i64, i64)) -> Vec<Reminded> {
        reminded(&self.calendars, range, clock::local_time)
    }
}

// the events in a range, sorted by start with all-day ones first
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Events {
    pub occurrences: Vec<Occurrence>,

    // whether a rule ran to the limit near the range, so some of its occurrences are missing
    pub partial: bool,
}

// one time an event happens, in local time
#[derive(Debug, Clone, PartialEq)]
pub struct Occurrence {
    pub title: String,
    pub location: Option<String>,

    // what the local clock reads as it starts, for showing
    pub start: NaiveDateTime,

    // what it reads the moment after; an all-day one ends at the midnight after its last day, a
    // moment with no length at its start. Across a change back from summer time it can read
    // before the start
    pub end: NaiveDateTime,

    // its start and end in seconds since the epoch, which order it and give its length
    pub span: (i64, i64),
    pub all_day: bool,

    // the name of the file in `add::directory` it was typed into, so the Surface can change it
    pub added: Option<String>,
}

impl Occurrence {
    // whether it falls on `day`, a moment on the day it is at
    pub fn on(&self, day: NaiveDate) -> bool {
        let (start, end) = bounds(day, day.succ_opt().unwrap_or(day));

        if self.moment() {
            return self.start.date() == day;
        }

        self.start.min(self.end) < end && self.start.max(self.end) > start
    }

    // whether it has no length
    pub fn moment(&self) -> bool {
        self.span.0 == self.span.1
    }
}

// whether a thread is expanding a new day's events
static TURNING: AtomicBool = AtomicBool::new(false);

/*
 * today's events, from a view; on a new day they are yesterday's until a thread has expanded
 * today's, which then redraws it
 */
pub fn upcoming(today: NaiveDate) -> Arc<[Occurrence]> {
    let upcoming = Calendars::read().upcoming.clone();

    if upcoming.day != Some(today) && !TURNING.swap(true, Ordering::AcqRel) {
        let spawned = thread::Builder::new()
            .name("calendar-day".into())
            .spawn(move || {
                let calendars = Calendars::read().clone();
                let turned = Upcoming::of(&calendars.calendars, today);

                // a read since expanded its own day
                let mut service = Calendars::write();
                if service.generation == calendars.generation {
                    service.upcoming = turned;
                }
                drop(service);

                TURNING.store(false, Ordering::Release);
            });

        if let Err(error) = spawned {
            eprintln!("kanade: cannot expand today's events ({error})");
            TURNING.store(false, Ordering::Release);
        }
    }

    upcoming.events
}

// the watch over the places, shared so a config reload re-arms it from its own thread
struct Watch {
    watches: Watches,
    wants: HashMap<WatchDescriptor, Vec<Want>>,
}

// held for a whole read, so the watch and a reload never interleave
static WATCH: Mutex<Option<Watch>> = Mutex::new(None);

// resolved places last read, so unrelated config reloads skip re-parsing unchanged `.ics` files
static LAST_PLACES: Mutex<Option<Vec<PathBuf>>> = Mutex::new(None);

// true once the inotify watch fails; manual config reloads then re-read even if `places` did not
static WATCH_FAILED: AtomicBool = AtomicBool::new(false);

// what makes an event under one watch a change to the calendars
#[derive(Debug, Clone, PartialEq)]
enum Want {
    // an `.ics` file or a subdirectory appearing, changing or going in a calendar directory
    Calendars,

    // this entry: a file named on its own, or the next directory on the way to a missing place
    Named(OsString),

    // anything to the watched file itself
    Any,
}

const WATCHED_DIRECTORY: WatchMask = WatchMask::CREATE
    .union(WatchMask::CLOSE_WRITE)
    .union(WatchMask::MOVED_TO)
    .union(WatchMask::MOVED_FROM)
    .union(WatchMask::DELETE)
    .union(WatchMask::DELETE_SELF)
    .union(WatchMask::MOVE_SELF)
    .union(WatchMask::ONLYDIR);

const WATCHED_FILE: WatchMask = WatchMask::CLOSE_WRITE
    .union(WatchMask::DELETE_SELF)
    .union(WatchMask::MOVE_SELF);

/*
 * reads the calendars and follows them, on its own thread; one that cannot watch reads them once,
 * and again only on a config reload
 */
pub fn follow() {
    if let Err(error) = watch() {
        *WATCH.locked() = None;
        WATCH_FAILED.store(true, Ordering::Relaxed);

        let why = format!("calendar changes are not followed, reload by hand: {error}");

        eprintln!("kanade: {why}");
        supervise::stopped("calendar", why);
        reread();
    }
}

fn resolved_places() -> Vec<PathBuf> {
    let mut places = places(&config::get().calendars, data_home().as_deref());

    // Google's, once the sync thread vouched for it and a sync made it, either then telling this
    // to read again (ADR 0016)
    if modules::on("google-calendar") {
        places.extend(google::vouched().filter(|dir| dir.is_dir()));
    }

    // the feeds `calendar.subscriptions` names, mirrored by their thread (ADR 0062)
    if modules::on("calendar-subscriptions") {
        places.extend(subscriptions::directory().filter(|dir| dir.is_dir()));
    }

    // the events added in the Calendar Surface, whatever `calendar.paths` names (ADR 0045)
    places.extend(add::directory());

    places
}

/*
 * reads the calendars again from the places the config names and watches those places as they
 * are now; on the watch's thread after a change, or from google/subscriptions updates
 */
pub fn reread() {
    let mut watch = WATCH.locked();
    reread_with(&mut watch, resolved_places());
}

/*
 * config reload hook: skips synchronous `.ics` parsing when a prior read already loaded the exact
 * same resolved `places` list, and reads again when `calendar.paths` or source directories changed
 */
pub fn reread_config() {
    let mut watch = WATCH.locked();
    let places = resolved_places();

    if !WATCH_FAILED.load(Ordering::Relaxed) && LAST_PLACES.locked().as_ref() == Some(&places) {
        return;
    }

    reread_with(&mut watch, places);
}

fn reread_with(watch: &mut Option<Watch>, places: Vec<PathBuf>) {
    let found = find(&places);

    if let Some(watch) = watch.as_mut() {
        arm(watch, &found.targets);
    }

    let (mut own, mut calendars) = (Vec::new(), Vec::new());
    for file in &found.files {
        match read(file) {
            Ok(read) if kept_here(file, &read, add::directory().as_deref()) => own.extend(read),
            Ok(read) => calendars.extend(read),
            // only where and why: a calendar's contents are the user's own
            Err(why) => eprintln!("kanade: calendar {}: {why}", file.display()),
        }
    }

    store(found.files.len(), own, calendars);
    *LAST_PLACES.locked() = Some(places);
}

/*
 * whether `file` is one Kanade wrote: in the events directory, named for the UID of the events it
 * holds, which are only that one
 */
fn kept_here(file: &Path, calendars: &[ICalendar], events: Option<&Path>) -> bool {
    let Some(stem) = add::named(file, events) else {
        return false;
    };
    let uid = add::uid(stem);
    let mut uids = calendars
        .iter()
        .flat_map(|calendar| &calendar.components)
        .filter_map(|component| text(component, &ICalendarProperty::Uid))
        .peekable();

    uids.peek().is_some() && uids.all(|found| found == uid)
}

// the calendars read from `files` files, as a new generation; `own` are the ones Kanade wrote
fn store(files: usize, own: Vec<ICalendar>, others: Vec<ICalendar>) {
    let own_count = own.len();
    let calendars: Vec<ICalendar> = own.into_iter().chain(others).collect();
    let upcoming = Upcoming::of(&calendars, clock::today());
    let mut service = Calendars::write();

    service.upcoming = upcoming;
    service.generation += 1;
    if (service.files == 0) != (files == 0) {
        service.found += 1;
    }
    service.files = files;
    service.calendars = calendars.into();
    service.own = own_count;
}

fn watch() -> io::Result<()> {
    let mut inotify = Inotify::init()?;
    let mut buffer = [0; 4096];

    *WATCH.locked() = Some(Watch {
        watches: inotify.watches(),
        wants: HashMap::new(),
    });
    reread();

    loop {
        loop {
            let events = inotify.read_events_blocking(&mut buffer)?;

            if events.into_iter().any(|event| relevant(&event)) {
                break;
            }
        }

        // until a quiet DEBOUNCE, whatever came in it
        let mut quiet = Instant::now() + DEBOUNCE;

        while let Some(wait) = quiet.checked_duration_since(Instant::now()) {
            thread::sleep(wait);

            match inotify.read_events(&mut buffer) {
                Ok(mut events) => {
                    if events.any(|event| relevant(&event)) {
                        quiet = Instant::now() + DEBOUNCE;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }

        reread();
    }
}

// the places to read: the config's, else the default directory
fn places(configured: &[String], data_home: Option<&Path>) -> Vec<PathBuf> {
    if configured.is_empty() {
        return data_home
            .map(|home| vec![home.join(DIRECTORY)])
            .unwrap_or_default();
    }

    configured.iter().map(PathBuf::from).collect()
}

// $XDG_DATA_HOME, else ~/.local/share, as the XDG spec has it
fn data_home() -> Option<PathBuf> {
    env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| Path::new(&home).join(".local/share")))
}

// the `.ics` files under the places, and what to watch so a change to any shows
#[derive(Debug, Default, PartialEq)]
struct Found {
    files: Vec<PathBuf>,
    targets: Vec<(PathBuf, WatchMask, Want)>,
}

fn find(places: &[PathBuf]) -> Found {
    let mut found = Found::default();
    let mut seen = HashSet::new();

    for place in places {
        match fs::metadata(place) {
            Ok(metadata) if metadata.is_dir() => walk(place, 0, &mut seen, &mut found),
            Ok(_) => {
                if let (Some(dir), Some(name)) = (place.parent(), place.file_name()) {
                    found.targets.push((
                        dir.to_owned(),
                        WATCHED_DIRECTORY,
                        Want::Named(name.to_owned()),
                    ));
                }

                found.targets.push((place.clone(), WATCHED_FILE, Want::Any));

                if !found.files.contains(place) {
                    found.files.push(place.clone());
                }
            }
            Err(_) => {
                if let Some((dir, name)) = nearest(place) {
                    found
                        .targets
                        .push((dir.to_owned(), WATCHED_DIRECTORY, Want::Named(name)));
                }
            }
        }
    }

    found
}

// a directory's `.ics` files and its subdirectories', each directory once however it is reached
fn walk(dir: &Path, depth: usize, seen: &mut HashSet<PathBuf>, found: &mut Found) {
    let Ok(real) = dir.canonicalize() else {
        return;
    };
    if !seen.insert(real) {
        return;
    }

    found
        .targets
        .push((dir.to_owned(), WATCHED_DIRECTORY, Want::Calendars));

    let Ok(entries) = dir.read_dir() else {
        return;
    };
    let mut entries: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort();

    for path in entries {
        // followed through a symlink, as a sync tool may link a calendar in
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };

        if metadata.is_dir() {
            if depth < DEPTH {
                walk(&path, depth + 1, seen, found);
            }
        } else if metadata.is_file() && ics(path.as_os_str()) && !found.files.contains(&path) {
            found.files.push(path);
        }
    }
}

fn ics(name: &OsStr) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("ics"))
}

// the nearest parent of a missing place that exists, and the entry in it on the way to the place
fn nearest(place: &Path) -> Option<(&Path, OsString)> {
    let mut path = place;

    loop {
        let name = path.file_name()?.to_owned();
        let dir = path.parent()?;
        let dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };

        if dir.is_dir() {
            return Some((dir, name));
        }

        path = dir;
    }
}

// the watches for the places as they are now, the old ones removed
fn arm(watch: &mut Watch, targets: &[(PathBuf, WatchMask, Want)]) {
    for (old, _) in watch.wants.drain() {
        // fails for a watch the kernel already ended
        let _ = watch.watches.remove(old);
    }

    for (path, mask, want) in targets {
        match watch.watches.add(path, *mask) {
            Ok(descriptor) => watch
                .wants
                .entry(descriptor)
                .or_default()
                .push(want.clone()),
            Err(error) => eprintln!("kanade: cannot watch {}: {error}", path.display()),
        }
    }
}

/*
 * an event a current watch wants; an overflow, which comes from no watch, may have dropped a
 * change, so everything is read again
 */
fn relevant(event: &inotify::Event<&OsStr>) -> bool {
    if event.mask.contains(EventMask::Q_OVERFLOW) {
        return true;
    }

    let watch = WATCH.locked();
    let Some(wants) = watch.as_ref().and_then(|watch| watch.wants.get(&event.wd)) else {
        return false;
    };

    wanted(wants, event.mask, event.name)
}

fn wanted(wants: &[Want], mask: EventMask, name: Option<&OsStr>) -> bool {
    let ended = EventMask::DELETE_SELF | EventMask::MOVE_SELF | EventMask::IGNORED;

    mask.intersects(ended)
        || wants.iter().any(|want| match (want, name) {
            (Want::Any, _) => true,
            (Want::Calendars, Some(name)) => mask.contains(EventMask::ISDIR) || ics(name),
            (Want::Named(wanted), Some(name)) => name == wanted,
            (_, None) => false,
        })
}

// the calendars in one file, or why it has none
fn read(file: &Path) -> Result<Vec<ICalendar>, String> {
    let size = fs::metadata(file).map_err(|error| error.to_string())?.len();
    if size > LARGEST {
        return Err(format!("over {} MiB, not read", LARGEST / 1024 / 1024));
    }

    let text = fs::read_to_string(file).map_err(|error| error.to_string())?;

    let mut calendars: Vec<ICalendar> = parse(&text)?.into_iter().flat_map(series).collect();
    for calendar in &mut calendars {
        if !counted(calendar) {
            eprintln!(
                "kanade: calendar {}: a rule with over {COUNTED} occurrences runs from its start",
                file.display()
            );
        }
    }

    Ok(calendars)
}

pub(super) fn parse(text: &str) -> Result<Vec<ICalendar>, String> {
    let mut parser = Parser::new(text);
    let mut calendars = Vec::new();
    let mut problem = None;

    loop {
        match parser.entry() {
            Entry::ICalendar(calendar) => calendars.push(calendar),
            Entry::Eof => break,
            // what the line said stays unsaid, as it is the user's
            Entry::InvalidLine(_) => {
                problem.get_or_insert("a line that is not iCalendar");
            }
            Entry::UnexpectedComponentEnd { .. } | Entry::UnterminatedComponent(_) => {
                problem.get_or_insert("a component left open");
            }
            Entry::TooManyComponents => {
                problem.get_or_insert("too many components");
                break;
            }
            // a vCard, or what a later calcard adds, is no event
            _ => {}
        }
    }

    match (calendars.is_empty(), problem) {
        (false, _) => Ok(calendars),
        (true, Some(problem)) => Err(format!("not read: {problem}")),
        (true, None) => Err(String::from("no VCALENDAR in it")),
    }
}

/*
 * the events of `calendars` on the days from `from` until `to`, sorted by start with all-day ones
 * first; `local` gives the local time of seconds since the epoch, so a test picks the zone
 */
pub(super) fn occurrences(
    calendars: &[ICalendar],
    from: NaiveDate,
    to: NaiveDate,
    local: impl Fn(i64) -> Option<NaiveDateTime>,
) -> Events {
    let (start, end) = bounds(from, to);
    let (Some(start), Some(end)) = (instant(start, &local), instant(end, &local)) else {
        return Events::default();
    };
    let mut found = Events::default();

    for calendar in calendars {
        found.partial |= !expand(
            &bounded(calendar, (start, end), &local),
            LIMIT,
            (start, end),
            &local,
            &mut |occurrence, _, _| found.occurrences.push(occurrence),
        );
    }

    sort(&mut found.occurrences);
    found
}

/*
 * the occurrences that overlap `range`, in seconds since the epoch, each with its event's UID and
 * the alarms of it that show (ADR 0043); a rule that runs to the limit gives the ones it reached
 */
pub(super) fn reminded(
    calendars: &[ICalendar],
    range: (i64, i64),
    local: impl Fn(i64) -> Option<NaiveDateTime>,
) -> Vec<Reminded> {
    let mut found = Vec::new();

    for calendar in calendars {
        expand(
            &bounded(calendar, range, &local),
            LIMIT,
            range,
            &local,
            &mut |occurrence, calendar, event| {
                found.push(Reminded {
                    uid: text(event, &ICalendarProperty::Uid)
                        .unwrap_or_else(|| occurrence.title.clone()),
                    triggers: triggers(calendar, event, &local),
                    link: meeting::link(&[
                        text(event, &ICalendarProperty::Url)
                            .as_deref()
                            .unwrap_or(""),
                        occurrence.location.as_deref().unwrap_or(""),
                        text(event, &ICalendarProperty::Description)
                            .as_deref()
                            .unwrap_or(""),
                    ]),
                    occurrence,
                });
            },
        );
    }

    found
}

// an occurrence and what reminds of it
#[derive(Debug, Clone, PartialEq)]
pub struct Reminded {
    // its event's UID, the title for one with none; a change to one occurrence shares it
    pub uid: String,
    pub occurrence: Occurrence,

    // its event's own alarms that show, none for one that has none
    pub triggers: Vec<Trigger>,

    // the meeting its event links to, if its URL, location or description has one (`meeting`)
    pub link: Option<String>,
}

// when an alarm goes off (RFC 5545 3.8.6.3)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Trigger {
    // this many seconds after the occurrence starts, or ends; before it when negative
    Start(i64),
    End(i64),

    // at this moment, in seconds since the epoch, whichever occurrence it is
    At(i64),
}

/*
 * the triggers of an event's alarms that show, DISPLAY and AUDIO alike; an EMAIL or a PROCEDURE
 * is for another program, and Apple's ACTION:NONE is no alarm
 */
fn triggers(
    calendar: &ICalendar,
    event: &ICalendarComponent,
    local: &impl Fn(i64) -> Option<NaiveDateTime>,
) -> Vec<Trigger> {
    event
        .component_ids
        .iter()
        .filter_map(|&id| calendar.components.get(usize::try_from(id).ok()?))
        .filter(|alarm| alarm.component_type == ICalendarComponentType::VAlarm)
        .filter(|alarm| {
            matches!(
                alarm
                    .property(&ICalendarProperty::Action)
                    .and_then(|action| action.values.first()),
                Some(ICalendarValue::Action(
                    ICalendarAction::Display | ICalendarAction::Audio
                ))
            )
        })
        .filter_map(|alarm| trigger(alarm, local))
        .collect()
}

fn trigger(
    alarm: &ICalendarComponent,
    local: &impl Fn(i64) -> Option<NaiveDateTime>,
) -> Option<Trigger> {
    let entry = alarm.property(&ICalendarProperty::Trigger)?;

    match entry.values.first()? {
        ICalendarValue::Duration(duration) => {
            let seconds = duration.as_seconds();
            let end = entry.params.iter().any(|param| {
                param.name == ICalendarParameterName::Related
                    && param.value == ICalendarParameterValue::Related(ICalendarRelated::End)
            });

            Some(if end {
                Trigger::End(seconds)
            } else {
                Trigger::Start(seconds)
            })
        }
        // UTC as RFC 5545 asks; one with no zone is when the local clock reads it
        ICalendarValue::PartialDateTime(at) if at.has_time() => {
            let at = at.to_date_time()?;

            match at.offset {
                Some(_) => at
                    .to_date_time_with_tz(Tz::UTC)
                    .map(|at| Trigger::At(at.timestamp())),
                None => instant(at.date_time, local).map(Trigger::At),
            }
        }
        _ => None,
    }
}

// by start, all-day ones first
fn sort(found: &mut [Occurrence]) {
    found.sort_by(|a, b| {
        (a.span.0, !a.all_day, &a.title, a.span.1).cmp(&(b.span.0, !b.all_day, &b.title, b.span.1))
    });
}

/*
 * the events of one calendar that overlap `range`, in seconds since the epoch, up to `limit`;
 * false where its rules may have run to the limit. calcard stops there and says nothing, but each
 * occurrence it steps through it gives, but one an EXDATE takes or a change gives none for, so
 * fewer than the limit, less those, means none was cut
 */
fn expand(
    calendar: &ICalendar,
    limit: usize,
    (start, end): (i64, i64),
    local: &impl Fn(i64) -> Option<NaiveDateTime>,
    found: &mut impl FnMut(Occurrence, &ICalendar, &ICalendarComponent),
) -> bool {
    let events = calendar.expand_dates(Tz::Floating, limit).events;

    let recurs = calendar
        .components
        .iter()
        .any(|component| rule_of(component).is_some());
    let taken: usize = calendar
        .components
        .iter()
        .flat_map(|component| &component.entries)
        .map(|entry| match entry.name {
            ICalendarProperty::Exdate => entry.values.len(),
            ICalendarProperty::RecurrenceId => 1,
            _ => 0,
        })
        .sum();
    let whole = !recurs || events.len() + taken < limit;

    for event in events {
        let Some(component) = calendar.component_by_id(event.comp_id) else {
            continue;
        };
        if component.component_type != ICalendarComponentType::VEvent || cancelled(component) {
            continue;
        }

        let end_at = match event.end {
            TimeOrDelta::Time(end) => end,
            TimeOrDelta::Delta(delta) => event.start + delta,
        };
        let (Some(start_at), Some(end_at)) =
            (offset(component, event.start), offset(component, end_at))
        else {
            continue;
        };
        let Some(occurrence) = occurrence(component, &start_at, &end_at, local) else {
            continue;
        };

        let (starts, ends) = occurrence.span;
        let inside = if occurrence.moment() {
            starts >= start && starts < end
        } else {
            starts < end && ends > start
        };
        if inside {
            found(occurrence, calendar, component);
        }
    }

    whole
}

/*
 * a time calcard gave with no zone, in the UTC or offset its event's DTSTART is written in: it
 * expands a recurring event so written as though it had none, which would put a daily 09:00Z
 * meeting at 09:00 on every clock
 */
fn offset(component: &ICalendarComponent, at: DateTime<Tz>) -> Option<DateTime<Tz>> {
    let zone = start_of(component)
        .and_then(PartialDateTime::to_date_time)
        .and_then(|written| written.tz());

    match zone {
        Some(zone) if at.timezone().is_floating() => {
            zone.from_local_datetime(&at.naive_local()).single()
        }
        _ => Some(at),
    }
}

// the midnights that start `from` and `to`
fn bounds(from: NaiveDate, to: NaiveDate) -> (NaiveDateTime, NaiveDateTime) {
    (from.and_time(NaiveTime::MIN), to.and_time(NaiveTime::MIN))
}

fn occurrence(
    component: &ICalendarComponent,
    start: &DateTime<Tz>,
    end: &DateTime<Tz>,
    local: &impl Fn(i64) -> Option<NaiveDateTime>,
) -> Option<Occurrence> {
    let timed = start_of(component).is_none_or(PartialDateTime::has_time);

    let (start, end, span) = if timed {
        let starts = seconds(start, local)?;
        let start = moment(start, local)?;

        // no DTEND nor DURATION is a moment, RFC 5545 3.6.1, which calcard stretches to the day
        let lasting = component.property(&ICalendarProperty::Dtend).is_some()
            || component.property(&ICalendarProperty::Duration).is_some();
        let ending = lasting
            .then(|| Some((moment(end, local)?, seconds(end, local)?)))
            .flatten();

        // the length is in absolute time, as the local clock may go back within it
        match ending {
            Some((end, ends)) if ends > starts => (start, end, (starts, ends)),
            _ => (start, start, (starts, starts)),
        }
    } else {
        // a date is the same day in every zone, so it stays as written
        let first = start.naive_local().date();
        let after = end.naive_local().date().max(first.succ_opt()?);
        let (start, end) = bounds(first, after);

        (start, end, (instant(start, local)?, instant(end, local)?))
    };

    Some(Occurrence {
        title: text(component, &ICalendarProperty::Summary).unwrap_or_default(),
        location: text(component, &ICalendarProperty::Location),
        start,
        end,
        span,
        all_day: !timed,
        added: text(component, &ICalendarProperty::Uid)
            .as_deref()
            .and_then(add::stem)
            .map(str::to_owned),
    })
}

// the local time of a moment; one with no zone is the same wall time everywhere
fn moment(
    at: &DateTime<Tz>,
    local: &impl Fn(i64) -> Option<NaiveDateTime>,
) -> Option<NaiveDateTime> {
    if at.timezone().is_floating() {
        return Some(at.naive_local());
    }

    local(at.timestamp())
}

// a moment in seconds since the epoch; one with no zone is when the local clock reads it
fn seconds(at: &DateTime<Tz>, local: &impl Fn(i64) -> Option<NaiveDateTime>) -> Option<i64> {
    if at.timezone().is_floating() {
        return instant(at.naive_local(), local);
    }

    Some(at.timestamp())
}

/*
 * when the local clock reads `at`, in seconds since the epoch: the first time in an hour it
 * repeats, and in one it skips, when it would have read it had it not. The zone's offsets a day
 * either side are the ones in force, as it changes at most once in two days
 */
fn instant(at: NaiveDateTime, local: &impl Fn(i64) -> Option<NaiveDateTime>) -> Option<i64> {
    const DAY: i64 = 24 * 3600;

    let wall = at.and_utc().timestamp();
    let offset = |near: i64| local(near).map(|read| read.and_utc().timestamp() - near);
    let (before, after) = (offset(wall - DAY)?, offset(wall + DAY)?);

    [wall - before, wall - after]
        .into_iter()
        .filter(|&seconds| local(seconds) == Some(at))
        .min()
        .or(Some(wall - before))
}

pub(super) fn start_of(component: &ICalendarComponent) -> Option<&PartialDateTime> {
    match component
        .property(&ICalendarProperty::Dtstart)?
        .values
        .first()?
    {
        ICalendarValue::PartialDateTime(start) => Some(start),
        _ => None,
    }
}

pub(super) fn text(component: &ICalendarComponent, property: &ICalendarProperty) -> Option<String> {
    component
        .property(property)?
        .values
        .first()?
        .as_text()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn cancelled(component: &ICalendarComponent) -> bool {
    component
        .property(&ICalendarProperty::Status)
        .and_then(|status| status.values.first())
        .is_some_and(|status| matches!(status, ICalendarValue::Status(ICalendarStatus::Cancelled)))
}

/*
 * `restart` makes each rule a copy starting a margin before the range and ending one past it, in its
 * own zone, so calcard's expansion does not spend its limit outside the range.
 */
fn bounded<'a>(
    calendar: &'a ICalendar,
    (start, end): (i64, i64),
    local: &impl Fn(i64) -> Option<NaiveDateTime>,
) -> Cow<'a, ICalendar> {
    if !calendar
        .components
        .iter()
        .any(|component| rule_of(component).is_some())
    {
        return Cow::Borrowed(calendar);
    }

    let zones = calendar.build_tz_resolver().with_default(Tz::Floating);
    let changes = changes(calendar, &zones);
    let mut copy = calendar.clone();
    let mut taken = Vec::new();

    for master in &mut copy.components {
        let (Some(rule), Some(first)) = (
            rule_of(master).cloned(),
            moment_of(master, ICalendarProperty::Dtstart, None, &zones),
        ) else {
            continue;
        };
        let margin = margin(&rule);
        let (Some(before), Some(last)) = (
            first
                .reading(start, local)
                .and_then(|from| from.checked_sub_signed(margin)),
            first
                .reading(end, local)
                .and_then(|to| to.checked_add_signed(margin)),
        ) else {
            continue;
        };

        if first.at > last {
            master
                .entries
                .retain(|entry| entry.name != ICalendarProperty::Rrule);
            continue;
        }

        // calcard reads an UNTIL as the time it names, whatever its zone
        let until = rule
            .until
            .as_ref()
            .and_then(PartialDateTime::to_date_time)
            .map(|until| until.date_time);
        if until.is_none_or(|until| until > last) {
            for entry in &mut master.entries {
                if let Some(ICalendarValue::RecurrenceRule(rule)) = entry.values.first_mut() {
                    let mut until = PartialDateTime {
                        hour: Some(0),
                        minute: Some(0),
                        ..PartialDateTime::default()
                    };
                    write(&mut until, last);
                    rule.until = Some(until);
                }
            }
        }

        taken.extend(restart(master, &first, before, &zones, calendar, &changes));
    }

    copy.components.extend(taken);

    Cow::Owned(copy)
}

/*
 * how far past the range, in its own time, a rule expands each side: past a change of the clock
 * for one more often than daily, which may run to the limit in a day; past the days of an ISO week
 * a year's rule makes in the next year for any other
 */
fn margin(rule: &ICalendarRecurrenceRule) -> TimeDelta {
    if rule.freq >= ICalendarFrequency::Hourly {
        TimeDelta::hours(1)
    } else {
        TimeDelta::days(9)
    }
}

// a change to one occurrence, or with RANGE=THISANDFUTURE to it and the ones after, as calcard reads it
struct Change {
    // the component, in the calendar it is in
    index: usize,

    // calcard's key for its rule: the SEQUENCE, which both share
    sequence: i64,

    // the occurrence it changes, and when it starts instead
    from: DateTime<Tz>,
    to: DateTime<Tz>,
    onward: bool,
}

fn changes(calendar: &ICalendar, zones: &TzResolver<&str>) -> Vec<Change> {
    calendar
        .components
        .iter()
        .enumerate()
        .filter_map(|(index, component)| {
            let entry = component.property(&ICalendarProperty::RecurrenceId)?;
            let Some(ICalendarValue::PartialDateTime(changed)) = entry.values.first() else {
                return None;
            };
            let start_zone = component
                .property(&ICalendarProperty::Dtstart)
                .and_then(|entry| entry.tz_id());
            let from = changed
                .to_date_time_with_tz(zones.resolve_or_default(entry.tz_id().or(start_zone)))?;
            let to = match start_of(component) {
                Some(start) => start.to_date_time_with_tz(zones.resolve_or_default(start_zone))?,
                None => from,
            };

            Some(Change {
                index,
                sequence: sequence(component),
                from,
                to,
                onward: entry
                    .params
                    .iter()
                    .any(|param| param.name == ICalendarParameterName::Range),
            })
        })
        .collect()
}

fn sequence(component: &ICalendarComponent) -> i64 {
    match component
        .property(&ICalendarProperty::Sequence)
        .and_then(|entry| entry.values.first())
    {
        Some(ICalendarValue::Integer(sequence)) => *sequence,
        _ => i64::MAX,
    }
}

/*
 * advances recurrence expansion near the query range by stepping whole periods forward
 * while preserving duration (DTEND), keeping occurrence alignment for EXDATE and
 * RECURRENCE-ID, carrying forward prior modifications, and excluding COUNT rules.
 */
fn restart(
    component: &mut ICalendarComponent,
    start: &Written,
    before: NaiveDateTime,
    zones: &TzResolver<&str>,
    calendar: &ICalendar,
    changes: &[Change],
) -> Option<ICalendarComponent> {
    let end = moment_of(component, ICalendarProperty::Dtend, Some(start), zones);
    let mut rule = rule_of(component)?.clone();
    if rule.count.is_some() || !restartable(&rule) {
        return None;
    }

    let timed = start_of(component).is_some_and(PartialDateTime::has_time);
    let length = match (&end, component.property(&ICalendarProperty::Duration)) {
        (Some(end), _) => end.at - start.at,
        (None, Some(duration)) => match duration.values.first() {
            Some(ICalendarValue::Duration(duration)) => {
                duration.to_time_delta().unwrap_or_default()
            }
            _ => TimeDelta::zero(),
        },
        (None, None) if timed => TimeDelta::zero(),
        (None, None) => TimeDelta::days(1),
    };
    let length = length.max(TimeDelta::zero());

    let sequence = sequence(component);
    let changes: Vec<&Change> = changes
        .iter()
        .filter(|change| change.sequence == sequence)
        .collect();

    implied(&mut rule, start.at);

    let mut at = moved_near(
        &rule,
        start,
        end.as_ref(),
        before.checked_sub_signed(length)?,
    )?;
    let mut taken = None;

    // the last change onward before the new start, which calcard would have met on the way
    let first = start.zone.from_local_datetime(&at).single()?;
    if let Some(change) = changes
        .iter()
        .filter(|change| change.onward && change.from < first)
        .max_by_key(|change| change.from)
    {
        taken = take_over(
            component,
            calendar.components.get(change.index)?,
            change,
            first,
            &changes,
            zones,
        );

        // where it cannot, the rule starts again before the first change onward, as it is
        if taken.is_none() {
            let earliest = changes
                .iter()
                .filter(|change| change.onward)
                .map(|change| change.from.with_timezone(&start.zone).naive_local())
                .min()?;
            let target = earliest.checked_sub_signed(margin(&rule) + length)?;
            at = moved_near(&rule, start, end.as_ref(), target)?;
        }
    }
    let shift = at - start.at;

    for entry in &mut component.entries {
        match (&entry.name, entry.values.first_mut()) {
            (ICalendarProperty::Dtstart, Some(ICalendarValue::PartialDateTime(value))) => {
                write(value, at);
            }
            (ICalendarProperty::Dtend, Some(ICalendarValue::PartialDateTime(value))) => {
                if let Some(end) = &end {
                    write(value, end.at + shift);
                }
            }
            (ICalendarProperty::Rrule, Some(ICalendarValue::RecurrenceRule(value))) => {
                **value = rule.clone();
            }
            _ => {}
        }
    }

    taken
}

/*
 * the rule's start moved a whole number of periods on, to `target` or before; a time the clock
 * skips or repeats is no DTSTART calcard reads, so a period earlier. None for one not after the
 * start, or past the rule's UNTIL
 */
fn moved_near(
    rule: &ICalendarRecurrenceRule,
    start: &Written,
    end: Option<&Written>,
    target: NaiveDateTime,
) -> Option<NaiveDateTime> {
    // calcard reads UNTIL as a wall time, as `at` is
    let until = rule.until.as_ref().and_then(PartialDateTime::to_date_time);

    (0..4).find_map(|back| {
        let at = moved(rule, start.at, target, back)?;
        let shift = at - start.at;
        let fits = at > start.at
            && until.as_ref().is_none_or(|until| at <= until.date_time)
            && start.exists(at)
            && end.is_none_or(|end| end.exists(end.at + shift));

        fits.then_some(at)
    })
}

/*
 * calcard applies a change onward by the same offset until another, naming it by its component;
 * the copy is therefore a clone of `changed` taking over at `first`. Do not take over across a
 * change or EXDATE at either end, or one moved across `first`.
 */
fn take_over(
    master: &ICalendarComponent,
    changed: &ICalendarComponent,
    change: &Change,
    first: DateTime<Tz>,
    changes: &[&Change],
    zones: &TzResolver<&str>,
) -> Option<ICalendarComponent> {
    let by = change.to - change.from;
    let moved = first.checked_add_signed(by)?;
    let zone = first.timezone();

    let clash = changes.iter().any(|other| {
        other.from == first
            || other.from == moved
            || (other.from < first
                && other
                    .from
                    .checked_sub_signed(by)
                    .is_some_and(|at| at >= first))
    });
    let skipped = exdates(master, zones).any(|exdate| exdate == moved);
    let timed = |component| start_of(component).map(PartialDateTime::has_time);
    if clash || skipped || timed(master) != timed(changed) {
        return None;
    }

    let begins = master.property(&ICalendarProperty::Dtstart)?;
    let mut from = begins.clone();
    from.name = ICalendarProperty::RecurrenceId;
    from.params.extend(
        changed
            .property(&ICalendarProperty::RecurrenceId)?
            .params
            .iter()
            .filter(|param| param.name == ICalendarParameterName::Range)
            .cloned(),
    );
    let mut to = begins.clone();
    for (entry, at) in [(&mut from, first), (&mut to, moved)] {
        let Some(ICalendarValue::PartialDateTime(value)) = entry.values.first_mut() else {
            return None;
        };
        write(value, at.with_timezone(&zone).naive_local());
        if value.to_date_time_with_tz(zone) != Some(at) {
            return None;
        }
    }

    // calcard gives the occurrences after the change the rule's length
    let lasting = changed.property(&ICalendarProperty::Dtend).is_some()
        || changed.property(&ICalendarProperty::Duration).is_some();
    let length = lasting.then(|| default_length(master)).flatten();

    let mut taken = changed.clone();
    taken.entries.retain(|entry| {
        !matches!(
            entry.name,
            ICalendarProperty::RecurrenceId
                | ICalendarProperty::Dtstart
                | ICalendarProperty::Dtend
                | ICalendarProperty::Duration
        )
    });
    taken.entries.extend([from, to]);
    if let Some(length) = length {
        let seconds = length.num_seconds();
        taken.entries.push(ICalendarEntry {
            name: ICalendarProperty::Duration,
            params: Vec::new(),
            values: vec![ICalendarValue::Duration(ICalendarDuration {
                neg: seconds < 0,
                weeks: 0,
                days: 0,
                hours: 0,
                minutes: 0,
                seconds: u32::try_from(seconds.unsigned_abs()).ok()?,
            })],
        });
    }

    Some(taken)
}

// a rule's EXDATEs, as calcard reads them
fn exdates<'a>(
    master: &'a ICalendarComponent,
    zones: &'a TzResolver<&str>,
) -> impl Iterator<Item = DateTime<Tz>> + 'a {
    let start_zone = master
        .property(&ICalendarProperty::Dtstart)
        .and_then(|entry| entry.tz_id());

    master
        .entries
        .iter()
        .filter(|entry| entry.name == ICalendarProperty::Exdate)
        .flat_map(move |entry| {
            let zone = zones.resolve_or_default(entry.tz_id().or(start_zone));

            entry.values.iter().filter_map(move |value| match value {
                ICalendarValue::PartialDateTime(at) => at.to_date_time_with_tz(zone),
                _ => None,
            })
        })
}

// the length calcard gives a rule's occurrences, from the times its start and end name
fn default_length(master: &ICalendarComponent) -> Option<TimeDelta> {
    let start = start_of(master)?;
    let begins = start.to_date_time()?.date_time;

    if let Some(ICalendarValue::PartialDateTime(end)) = master
        .property(&ICalendarProperty::Dtend)
        .and_then(|entry| entry.values.first())
    {
        return Some(end.to_date_time()?.date_time - begins);
    }
    if let Some(ICalendarValue::Duration(duration)) = master
        .property(&ICalendarProperty::Duration)
        .and_then(|entry| entry.values.first())
    {
        return duration.to_time_delta();
    }

    // one with a time lasts to the end of its day, RFC 5545 3.6.1 as calcard reads it
    if start.has_time() {
        return Some(begins.with_hour(23)?.with_minute(59)?.with_second(59)? - begins);
    }

    Some(TimeDelta::days(1))
}

// a DTSTART or DTEND as calcard reads it: the local time it names, in its zone
struct Written {
    at: NaiveDateTime,

    // a fixed offset for UTC or an offset, where every time exists once
    zone: Tz,
}

impl Written {
    // whether `at` is a time calcard reads in the zone, once
    fn exists(&self, at: NaiveDateTime) -> bool {
        self.zone.from_local_datetime(&at).single().is_some()
    }

    // what its zone's clock reads at `at` seconds since the epoch; with none, the local clock
    fn reading(
        &self,
        at: i64,
        local: &impl Fn(i64) -> Option<NaiveDateTime>,
    ) -> Option<NaiveDateTime> {
        if self.zone.is_floating() {
            return local(at);
        }

        Some(
            DateTime::from_timestamp(at, 0)?
                .with_timezone(&self.zone)
                .naive_local(),
        )
    }
}

// a DTEND without a TZID is in its DTSTART's zone, as calcard reads it
fn moment_of(
    component: &ICalendarComponent,
    property: ICalendarProperty,
    start: Option<&Written>,
    zones: &TzResolver<&str>,
) -> Option<Written> {
    let entry = component.property(&property)?;
    let Some(ICalendarValue::PartialDateTime(value)) = entry.values.first() else {
        return None;
    };
    let read = value.to_date_time()?;

    let zone = match (read.tz(), entry.tz_id()) {
        (Some(zone), _) => zone,
        (None, Some(name)) => zones.resolve_or_default(Some(name)),
        (None, None) => start.map_or(Tz::Floating, |start| start.zone),
    };

    Some(Written {
        at: read.date_time,
        zone,
    })
}

/*
 * whether a rule starts again exactly anywhere a whole number of periods on: each hourly to
 * yearly one does, as calcard steps it evenly, skipping hours and days its filters leave out. One
 * more often does while it steps evenly, which a filter on days or on hours, or for one each
 * second on minutes, breaks: calcard skips those a whole hour or day at a time
 */
fn restartable(rule: &ICalendarRecurrenceRule) -> bool {
    let days = !(rule.bymonth.is_empty()
        && rule.byweekno.is_empty()
        && rule.byyearday.is_empty()
        && rule.bymonthday.is_empty()
        && rule.byday.is_empty());

    match rule.freq {
        ICalendarFrequency::Minutely => !days && rule.byhour.is_empty(),
        ICalendarFrequency::Secondly => !days && rule.byhour.is_empty() && rule.byminute.is_empty(),
        _ => true,
    }
}

// the parts of a rule its first occurrence implies, written out, as calcard fills them in
fn implied(rule: &mut ICalendarRecurrenceRule, start: NaiveDateTime) {
    // each under 60, so they fit
    let (hour, minute, second) = (
        start.hour() as u8,
        start.minute() as u8,
        start.second() as u8,
    );
    let (month, day) = (start.month() as u8, start.day() as i8);

    let days = rule.byweekno.is_empty()
        && rule.byyearday.is_empty()
        && rule.bymonthday.is_empty()
        && rule.byday.is_empty();
    if days {
        match rule.freq {
            ICalendarFrequency::Yearly => {
                if rule.bymonth.is_empty() {
                    rule.bymonth = vec![ICalendarMonth::new(month, false)];
                }
                rule.bymonthday = vec![day];
            }
            ICalendarFrequency::Monthly => rule.bymonthday = vec![day],
            ICalendarFrequency::Weekly => {
                rule.byday = vec![ICalendarDay {
                    ordwk: None,
                    weekday: weekday(start.weekday()),
                }];
            }
            _ => {}
        }
    }

    if rule.byhour.is_empty() && rule.freq < ICalendarFrequency::Hourly {
        rule.byhour = vec![hour];
    }
    if rule.byminute.is_empty() && rule.freq < ICalendarFrequency::Minutely {
        rule.byminute = vec![minute];
    }
    if rule.bysecond.is_empty() && rule.freq < ICalendarFrequency::Secondly {
        rule.bysecond = vec![second];
    }
}

fn weekday(day: Weekday) -> ICalendarWeekday {
    match day {
        Weekday::Mon => ICalendarWeekday::Monday,
        Weekday::Tue => ICalendarWeekday::Tuesday,
        Weekday::Wed => ICalendarWeekday::Wednesday,
        Weekday::Thu => ICalendarWeekday::Thursday,
        Weekday::Fri => ICalendarWeekday::Friday,
        Weekday::Sat => ICalendarWeekday::Saturday,
        Weekday::Sun => ICalendarWeekday::Sunday,
    }
}

/*
 * `start` a whole number of the rule's periods on, the last at or before `target`'s period, less
 * `back` more: one period, or an hour's worth of a rule more often than hourly. A month's or a
 * year's period starts on its first day, as the rule's own days are written out
 */
fn moved(
    rule: &ICalendarRecurrenceRule,
    start: NaiveDateTime,
    target: NaiveDateTime,
    back: i64,
) -> Option<NaiveDateTime> {
    let interval = i64::from(rule.interval.unwrap_or(1).max(1));

    match rule.freq {
        ICalendarFrequency::Secondly
        | ICalendarFrequency::Minutely
        | ICalendarFrequency::Hourly => {
            let unit = interval
                * match rule.freq {
                    ICalendarFrequency::Secondly => 1,
                    ICalendarFrequency::Minutely => 60,
                    _ => 3600,
                };
            let periods = (target - start).num_seconds() / unit - back * (3600 / unit).max(1);

            start.checked_add_signed(TimeDelta::try_seconds(periods.checked_mul(unit)?)?)
        }
        ICalendarFrequency::Daily | ICalendarFrequency::Weekly => {
            let unit = interval
                * if rule.freq == ICalendarFrequency::Weekly {
                    7
                } else {
                    1
                };
            let periods = (target.date() - start.date()).num_days() / unit - back;

            start.checked_add_signed(TimeDelta::try_days(periods.checked_mul(unit)?)?)
        }
        ICalendarFrequency::Monthly | ICalendarFrequency::Yearly => {
            let unit = interval
                * if rule.freq == ICalendarFrequency::Yearly {
                    12
                } else {
                    1
                };
            let months = |at: NaiveDateTime| i64::from(at.year()) * 12 + i64::from(at.month0());
            let periods = (months(target) - months(start)) / unit - back;
            let month = months(start).checked_add(periods.checked_mul(unit)?)?;

            NaiveDate::from_ymd_opt(
                i32::try_from(month.div_euclid(12)).ok()?,
                u32::try_from(month.rem_euclid(12)).ok()? + 1,
                1,
            )
            .map(|first| first.and_time(start.time()))
        }
    }
}

// sets a date, and its time if it has one, keeping its zone
fn write(value: &mut PartialDateTime, at: NaiveDateTime) {
    value.year = u16::try_from(at.year()).ok();
    value.month = u8::try_from(at.month()).ok();
    value.day = u8::try_from(at.day()).ok();

    if value.has_time() {
        value.hour = u8::try_from(at.hour()).ok();
        value.minute = u8::try_from(at.minute()).ok();
        value.second = u8::try_from(at.second()).ok();
    }
}

fn rule_of(component: &ICalendarComponent) -> Option<&ICalendarRecurrenceRule> {
    match component
        .property(&ICalendarProperty::Rrule)?
        .values
        .first()?
    {
        ICalendarValue::RecurrenceRule(rule) => Some(rule),
        _ => None,
    }
}

/*
 * a rule whose COUNT is over the limit made into one that ends at its last occurrence, as an
 * UNTIL, so `restart` can start it near the range: counting takes its occurrences from its own
 * start, a limit's worth at a time, each walk starting again at the last one found. Read once
 * with the file; false for one too long to walk, which keeps its COUNT
 */
fn counted(calendar: &mut ICalendar) -> bool {
    let Some(master) = calendar.components.iter_mut().find(|component| {
        component
            .property(&ICalendarProperty::RecurrenceId)
            .is_none()
            && rule_of(component).and_then(|rule| rule.count).unwrap_or(0) as usize > LIMIT
    }) else {
        return true;
    };

    let mut walk = bare(master);
    let Some(ICalendarValue::PartialDateTime(first)) = walk
        .property(&ICalendarProperty::Dtstart)
        .and_then(|entry| entry.values.first())
        .cloned()
    else {
        return true;
    };
    let (Some(start), Some(mut rule)) = (first.to_date_time(), rule_of(&walk).cloned()) else {
        return true;
    };
    let start = start.date_time;
    let mut left = rule.count.unwrap_or(0) as usize;
    let mut from = start;
    let mut last = None;
    let mut walked = 0;

    loop {
        // after the first walk, its start is the last occurrence found, which it finds again
        let again = usize::from(last.is_some());
        let ask = (left + again).min(LIMIT);
        rule.count = u32::try_from(ask).ok();

        let found = starts(&mut walk, from, &rule);

        let new = found
            .iter()
            .filter(|&&at| last.is_none_or(|last| at > last))
            .count();
        left = left.saturating_sub(new);
        walked += new;
        last = found.iter().copied().max().or(last);

        if left == 0 || found.len() < ask || new == 0 {
            break;
        }
        if walked >= COUNTED {
            return false;
        }

        if again == 0 {
            implied(&mut rule, start);
        }
        let Some(next) = last else {
            break;
        };
        from = next;
    }

    let Some(last) = last else {
        return true;
    };
    for entry in &mut master.entries {
        if let Some(ICalendarValue::RecurrenceRule(rule)) = entry.values.first_mut() {
            rule.count = None;
            // a date's rule ends on a date, any other at a time
            let mut until = PartialDateTime {
                hour: first.has_time().then_some(0),
                minute: first.has_time().then_some(0),
                ..PartialDateTime::default()
            };
            write(&mut until, last);
            rule.until = Some(until);
        }
    }

    true
}

// how many occurrences `counted` walks at most
const COUNTED: usize = 10 * LIMIT;

// a rule's start and itself alone, with no zone: the rule steps through its local times alone
fn bare(master: &ICalendarComponent) -> ICalendarComponent {
    let mut walk = master.clone();
    walk.entries.retain_mut(|entry| match entry.name {
        ICalendarProperty::Dtstart => {
            entry
                .params
                .retain(|param| param.name != ICalendarParameterName::Tzid);
            true
        }
        ICalendarProperty::Rrule => true,
        _ => false,
    });

    walk
}

// the starts of a bare rule's first occurrences, up to the limit, from `from` by `rule`
fn starts(
    walk: &mut ICalendarComponent,
    from: NaiveDateTime,
    rule: &ICalendarRecurrenceRule,
) -> Vec<NaiveDateTime> {
    for entry in &mut walk.entries {
        match (&entry.name, entry.values.first_mut()) {
            (ICalendarProperty::Dtstart, Some(ICalendarValue::PartialDateTime(value))) => {
                write(value, from);
            }
            (ICalendarProperty::Rrule, Some(ICalendarValue::RecurrenceRule(value))) => {
                **value = rule.clone();
            }
            _ => {}
        }
    }

    let head = ICalendarComponent {
        component_type: ICalendarComponentType::VCalendar,
        ..ICalendarComponent::default()
    };

    ICalendar {
        components: vec![head, walk.clone()],
    }
    .expand_dates(Tz::Floating, LIMIT)
    .events
    .iter()
    .map(|event| event.start.naive_local())
    .collect()
}

/*
 * split recurring events from the rest because calcard's occurrence limit applies to a whole
 * calendar, so a runaway rule would otherwise hide the events after it. Copies keep time zones and
 * each event's alarms (ADR 0043).
 */
fn series(calendar: ICalendar) -> Vec<ICalendar> {
    let uid = |component: &ICalendarComponent| text(component, &ICalendarProperty::Uid);

    let recurring: HashSet<String> = calendar
        .components
        .iter()
        .filter(|component| component.property(&ICalendarProperty::Rrule).is_some())
        .filter_map(uid)
        .collect();

    // each event's alarms by its place, to go with it
    let mut alarms: HashMap<usize, Vec<ICalendarComponent>> = HashMap::new();
    for (index, event) in calendar.components.iter().enumerate() {
        if event.component_type != ICalendarComponentType::VEvent {
            continue;
        }

        let of: Vec<ICalendarComponent> = event
            .component_ids
            .iter()
            .filter_map(|&id| calendar.components.get(usize::try_from(id).ok()?))
            .filter(|alarm| alarm.component_type == ICalendarComponentType::VAlarm)
            .map(|alarm| ICalendarComponent {
                component_ids: Vec::new(),
                ..alarm.clone()
            })
            .collect();
        if !of.is_empty() {
            alarms.insert(index, of);
        }
    }

    let mut head = Vec::new();
    let mut timezones = Vec::new();
    let mut rest = Vec::new();
    let mut each: Vec<(Option<String>, Vec<ICalendarComponent>)> = Vec::new();

    for (index, mut component) in calendar.components.into_iter().enumerate() {
        component.component_ids.clear();

        match component.component_type {
            ICalendarComponentType::VCalendar => {
                head.push(component);
            }
            ICalendarComponentType::VTimezone => {
                timezones.push(component);
            }
            ICalendarComponentType::VEvent => {
                component.entries.retain(|entry| {
                    !matches!(
                        entry.name,
                        ICalendarProperty::Attendee
                            | ICalendarProperty::Organizer
                            | ICalendarProperty::Attach
                            | ICalendarProperty::Comment
                            | ICalendarProperty::Categories
                            | ICalendarProperty::Contact
                            | ICalendarProperty::Resources
                            | ICalendarProperty::RelatedTo
                            | ICalendarProperty::RequestStatus
                            | ICalendarProperty::Created
                            | ICalendarProperty::Dtstamp
                            | ICalendarProperty::LastModified
                            | ICalendarProperty::Other(_)
                    )
                });

                let key = uid(&component).filter(|uid| recurring.contains(uid));
                let alone =
                    key.is_none() && component.property(&ICalendarProperty::Rrule).is_some();

                // the event, then its alarms
                let mut with = vec![component];
                with.extend(alarms.remove(&index).unwrap_or_default());

                if key.is_none() && !alone {
                    rest.extend(with);
                } else if let Some(group) = each
                    .iter_mut()
                    .find(|(uid, _)| key.is_some() && *uid == key)
                {
                    group.1.extend(with);
                } else {
                    each.push((key, with));
                }
            }
            _ => {}
        }
    }

    fn tzid(component: &ICalendarComponent) -> Option<&str> {
        component
            .property(&ICalendarProperty::Tzid)
            .and_then(|entry| entry.values.first())
            .and_then(|value| value.as_text())
    }

    // the VCALENDAR first, as calcard reads a calendar's root, then only time zones these events name
    let with_head = |events: Vec<ICalendarComponent>| {
        let mut components: Vec<ICalendarComponent> = Vec::with_capacity(head.len() + events.len());
        components.extend(head.iter().cloned());
        {
            let referenced: HashSet<&str> = events
                .iter()
                .flat_map(|component| &component.entries)
                .flat_map(|entry| {
                    let params = entry
                        .parameters(&ICalendarParameterName::Tzid)
                        .filter_map(|value| value.as_text());
                    let values = (entry.name == ICalendarProperty::Tzid)
                        .then(|| entry.values.iter().filter_map(|value| value.as_text()))
                        .into_iter()
                        .flatten();
                    params.chain(values)
                })
                .collect();

            for tz in &timezones {
                if tzid(tz).is_some_and(|id| referenced.contains(id)) {
                    components.push(tz.clone());
                }
            }
        }
        components.extend(events);
        link(&mut components);

        ICalendar { components }
    };

    let mut found: Vec<ICalendar> = each
        .into_iter()
        .map(|(_, events)| with_head(events))
        .collect();
    if !rest.is_empty() {
        found.push(with_head(rest));
    }

    found
}

// each event's children again: the alarms right after it, as `series` placed them
fn link(components: &mut [ICalendarComponent]) {
    let mut event = None;

    for index in 0..components.len() {
        match components[index].component_type {
            ICalendarComponentType::VEvent => event = Some(index),
            ICalendarComponentType::VAlarm => {
                if let (Some(event), Ok(id)) = (event, u32::try_from(index)) {
                    components[event].component_ids.push(id);
                }
            }
            _ => event = None,
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    fn day(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    fn at(date: NaiveDate, hour: u32, minute: u32) -> NaiveDateTime {
        date.and_hms_opt(hour, minute, 0).unwrap()
    }

    // a zone two hours east of UTC, all year
    fn plus_two(seconds: i64) -> Option<NaiveDateTime> {
        DateTime::from_timestamp(seconds + 2 * 3600, 0).map(|at| at.naive_utc())
    }

    fn calendar(events: &str) -> Vec<ICalendar> {
        parse(&format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//EN\r\n{events}END:VCALENDAR\r\n"
        ))
        .expect("a calendar")
        .into_iter()
        .flat_map(series)
        .map(|mut calendar| {
            assert!(counted(&mut calendar));
            calendar
        })
        .collect()
    }

    // New York's local time, daylight saving and all
    fn new_york(seconds: i64) -> Option<NaiveDateTime> {
        let zone: Tz = "America/New_York".parse().ok()?;
        DateTime::from_timestamp(seconds, 0).map(|at| at.with_timezone(&zone).naive_local())
    }

    // the events in a range, which all show
    fn complete(
        calendars: &[ICalendar],
        from: NaiveDate,
        to: NaiveDate,
        local: impl Fn(i64) -> Option<NaiveDateTime>,
    ) -> Vec<Occurrence> {
        let found = occurrences(calendars, from, to, local);
        assert!(!found.partial, "some of {from} to {to} missing");

        found.occurrences
    }

    // what calcard's whole expansion gives, with no limit and no restart
    fn whole(
        calendars: &[ICalendar],
        from: NaiveDate,
        to: NaiveDate,
        local: impl Fn(i64) -> Option<NaiveDateTime>,
    ) -> Vec<Occurrence> {
        let (start, end) = bounds(from, to);
        let range = (
            instant(start, &local).unwrap(),
            instant(end, &local).unwrap(),
        );
        let mut found = Vec::new();
        for calendar in calendars {
            assert!(expand(
                calendar,
                usize::MAX,
                range,
                &local,
                &mut |occurrence, _, _| found.push(occurrence),
            ));
        }
        sort(&mut found);
        found
    }

    fn event(lines: &[&str]) -> String {
        let mut text = String::from("BEGIN:VEVENT\r\n");
        for line in lines {
            text.push_str(line);
            text.push_str("\r\n");
        }
        text.push_str("END:VEVENT\r\n");
        text
    }

    fn titles(found: &[Occurrence]) -> Vec<(&str, NaiveDateTime)> {
        found
            .iter()
            .map(|occurrence| (occurrence.title.as_str(), occurrence.start))
            .collect()
    }

    #[test]
    fn a_timed_event_reads_in_local_time() {
        let calendars = calendar(&event(&[
            "UID:1",
            "SUMMARY:Standup",
            "LOCATION:Room 4",
            "DTSTART:20261008T080000Z",
            "DTEND:20261008T083000Z",
        ]));

        let found = complete(&calendars, day(2026, 10, 1), day(2026, 11, 1), plus_two);

        assert_eq!(
            found,
            [Occurrence {
                title: String::from("Standup"),
                location: Some(String::from("Room 4")),
                start: at(day(2026, 10, 8), 10, 0),
                end: at(day(2026, 10, 8), 10, 30),
                span: (1_791_446_400, 1_791_448_200),
                all_day: false,
                added: None,
            }]
        );
    }

    // a zone the file names converts through UTC, daylight saving and all
    #[test]
    fn a_named_zone_converts_to_local_time() {
        let calendars = calendar(&event(&[
            "UID:1",
            "SUMMARY:Call",
            "DTSTART;TZID=America/New_York:20260707T090000",
            "DURATION:PT1H",
        ]));

        let found = complete(&calendars, day(2026, 7, 1), day(2026, 8, 1), plus_two);

        // 09:00 EDT is 13:00 UTC, 15:00 at UTC+2
        assert_eq!(titles(&found), [("Call", at(day(2026, 7, 7), 15, 0))]);
        assert_eq!(found[0].end, at(day(2026, 7, 7), 16, 0));
    }

    // no zone is the same wall time wherever it is read
    #[test]
    fn a_floating_time_stays_as_written() {
        let calendars = calendar(&event(&[
            "UID:1",
            "SUMMARY:Lunch",
            "DTSTART:20261008T120000",
            "DTEND:20261008T130000",
        ]));

        let found = complete(&calendars, day(2026, 10, 8), day(2026, 10, 9), plus_two);

        assert_eq!(titles(&found), [("Lunch", at(day(2026, 10, 8), 12, 0))]);
    }

    #[test]
    fn an_all_day_event_covers_its_days() {
        let calendars = calendar(&event(&[
            "UID:1",
            "SUMMARY:Trip",
            "DTSTART;VALUE=DATE:20261008",
            "DTEND;VALUE=DATE:20261010",
        ]));

        let found = complete(&calendars, day(2026, 10, 1), day(2026, 11, 1), plus_two);
        let trip = &found[0];

        assert!(trip.all_day);
        assert_eq!(
            (trip.start, trip.end),
            bounds(day(2026, 10, 8), day(2026, 10, 10))
        );
        assert!(!trip.on(day(2026, 10, 7)));
        assert!(trip.on(day(2026, 10, 8)));
        assert!(trip.on(day(2026, 10, 9)));
        assert!(!trip.on(day(2026, 10, 10)));

        // a date alone lasts the day
        let calendars = calendar(&event(&[
            "UID:2",
            "SUMMARY:Holiday",
            "DTSTART;VALUE=DATE:20261008",
        ]));
        let found = complete(&calendars, day(2026, 10, 1), day(2026, 11, 1), plus_two);
        assert_eq!(
            (found[0].start, found[0].end),
            bounds(day(2026, 10, 8), day(2026, 10, 9))
        );
    }

    // RFC 5545 3.6.1: a time with no end and no duration is a moment, not the rest of the day
    #[test]
    fn a_time_with_no_end_is_a_moment() {
        let calendars = calendar(&event(&[
            "UID:1",
            "SUMMARY:Call",
            "DTSTART:20261008T150000",
        ]));

        let found = complete(&calendars, day(2026, 10, 8), day(2026, 10, 9), plus_two);

        assert_eq!(found[0].start, found[0].end);
        assert!(found[0].on(day(2026, 10, 8)));
        assert!(!found[0].on(day(2026, 10, 9)));
    }

    #[test]
    fn a_long_event_falls_on_each_day_it_spans() {
        let calendars = calendar(&event(&[
            "UID:1",
            "SUMMARY:Night shift",
            "DTSTART:20261008T220000",
            "DTEND:20261009T060000",
        ]));

        let found = complete(&calendars, day(2026, 10, 9), day(2026, 10, 10), plus_two);

        assert_eq!(
            titles(&found),
            [("Night shift", at(day(2026, 10, 8), 22, 0))]
        );
        assert!(found[0].on(day(2026, 10, 8)) && found[0].on(day(2026, 10, 9)));

        // ending at midnight is not on the next day
        let calendars = calendar(&event(&[
            "UID:2",
            "SUMMARY:Late",
            "DTSTART:20261008T220000",
            "DTEND:20261009T000000",
        ]));
        let found = complete(&calendars, day(2026, 10, 1), day(2026, 11, 1), plus_two);
        assert!(!found[0].on(day(2026, 10, 9)));
    }

    // a rule with no end shows in any month, however far, with its exceptions
    #[test]
    fn an_endless_rule_recurs_in_any_range() {
        let calendars = calendar(&format!(
            "{}{}",
            event(&[
                "UID:weekly",
                "SUMMARY:Review",
                "DTSTART:20200106T100000",
                "DTEND:20200106T110000",
                "RRULE:FREQ=WEEKLY;BYDAY=MO",
                "EXDATE:20261012T100000",
            ]),
            event(&[
                "UID:weekly",
                "SUMMARY:Review, moved",
                "RECURRENCE-ID:20261019T100000",
                "DTSTART:20261020T140000",
                "DTEND:20261020T150000",
            ]),
        ));

        let found = complete(&calendars, day(2026, 10, 1), day(2026, 11, 1), plus_two);

        assert_eq!(
            titles(&found),
            [
                ("Review", at(day(2026, 10, 5), 10, 0)),
                ("Review, moved", at(day(2026, 10, 20), 14, 0)),
                ("Review", at(day(2026, 10, 26), 10, 0)),
            ]
        );

        // decades on, still there
        let found = complete(&calendars, day(2090, 1, 1), day(2090, 1, 8), plus_two);
        assert_eq!(titles(&found), [("Review", at(day(2090, 1, 2), 10, 0))]);
    }

    // an endless rule ends near the range, so it never crowds out the file's other events
    #[test]
    fn an_endless_rule_leaves_room_for_the_rest() {
        let calendars = calendar(&format!(
            "{}{}{}",
            event(&[
                "UID:flood",
                "SUMMARY:Flood",
                "DTSTART:20000101T000000",
                "RRULE:FREQ=MINUTELY",
            ]),
            event(&[
                "UID:hourly",
                "SUMMARY:Ping",
                "DTSTART:20200101T000000",
                "DURATION:PT1M",
                "RRULE:FREQ=HOURLY",
            ]),
            event(&[
                "UID:once",
                "SUMMARY:Dentist",
                "DTSTART:20261008T090000",
                "DTEND:20261008T100000",
            ]),
        ));

        let found = complete(&calendars, day(2026, 10, 8), day(2026, 10, 9), plus_two);

        assert_eq!(found.iter().filter(|o| o.title == "Ping").count(), 24);
        assert!(found.iter().any(|o| o.title == "Dentist"));
    }

    // an hourly rule begun long ago still shows its every occurrence today
    #[test]
    fn an_old_frequent_rule_recurs_now() {
        let calendars = calendar(&event(&[
            "UID:hourly",
            "SUMMARY:Ping",
            "DTSTART:20100101T001500",
            "DURATION:PT5M",
            "RRULE:FREQ=HOURLY",
        ]));

        let found = complete(&calendars, day(2026, 10, 1), day(2026, 11, 1), plus_two);

        assert_eq!(found.len(), 31 * 24);
        assert_eq!(found[0].start, at(day(2026, 10, 1), 0, 15));
        assert_eq!(found[1].start, at(day(2026, 10, 1), 1, 15));
        assert_eq!(found.last().unwrap().start, at(day(2026, 10, 31), 23, 15));
        assert!(found.iter().all(|o| o.span.1 - o.span.0 == 300));
    }

    // a rule started again near the range gives what its whole expansion does there
    #[test]
    fn a_restarted_rule_matches_its_whole_expansion() {
        let rules: &[&[&str]] = &[
            &[
                "DTSTART:20100315T093000",
                "DTEND:20100315T103000",
                "RRULE:FREQ=DAILY;UNTIL=20270301T000000",
                "EXDATE:20261010T093000",
            ],
            &[
                "DTSTART:20110104T180000",
                "DURATION:PT2H",
                "RRULE:FREQ=WEEKLY;INTERVAL=3;BYDAY=TU,TH;UNTIL=20270301T000000",
            ],
            &[
                "DTSTART:20100131T120000",
                "RRULE:FREQ=MONTHLY;UNTIL=20270301T000000",
            ],
            &[
                "DTSTART:20120127T160000",
                "RRULE:FREQ=MONTHLY;INTERVAL=5;BYDAY=-1FR;UNTIL=20270301T000000",
            ],
            &[
                "DTSTART;VALUE=DATE:20100104",
                "RRULE:FREQ=YEARLY;BYWEEKNO=1;BYDAY=MO,SU;UNTIL=20270301",
            ],
            &[
                "DTSTART;VALUE=DATE:20120229",
                "DTEND;VALUE=DATE:20120302",
                "RRULE:FREQ=YEARLY;UNTIL=20290301",
            ],
            &[
                "DTSTART:20100101T020000",
                "DTEND:20100104T020000",
                "RRULE:FREQ=DAILY;INTERVAL=5;UNTIL=20270301T000000",
            ],
            &[
                "DTSTART:20240101T013000",
                "DURATION:PT30M",
                "RRULE:FREQ=HOURLY;INTERVAL=5;UNTIL=20270301T000000",
            ],
            &[
                "DTSTART:20250101T010000",
                "RRULE:FREQ=HOURLY;INTERVAL=5;BYHOUR=1,6,11;UNTIL=20270301T000000",
            ],
            &[
                "DTSTART:20100106T080000",
                "RRULE:FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,WE,FR;BYSETPOS=-1;WKST=SU;UNTIL=20270301T000000",
            ],
            &[
                "DTSTART;TZID=America/New_York:20100315T020000",
                "RRULE:FREQ=MONTHLY;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=1,-1;UNTIL=20270301T000000",
            ],
            &[
                "DTSTART:20100104T090000",
                "DURATION:PT15M",
                "RRULE:FREQ=HOURLY;BYDAY=MO,WE;BYHOUR=9,14;UNTIL=20270301T000000",
            ],
            &[
                "DTSTART:20150103T050000",
                "RRULE:FREQ=HOURLY;INTERVAL=7;BYDAY=SA,SU;UNTIL=20270301T000000",
            ],
            &[
                "DTSTART:20260201T090500",
                "RRULE:FREQ=MINUTELY;INTERVAL=7;BYHOUR=9,10;BYDAY=TU;UNTIL=20270301T000000",
            ],
            &[
                "DTSTART:20260101T000300",
                "RRULE:FREQ=MINUTELY;INTERVAL=7;UNTIL=20270301T000000",
            ],
            &[
                "DTSTART;TZID=America/New_York:20150104T013000",
                "DTEND;TZID=America/New_York:20150104T023000",
                "RRULE:FREQ=DAILY;INTERVAL=3;UNTIL=20270301T000000",
            ],
            &[
                "DTSTART;TZID=America/New_York:20100103T023000",
                "DURATION:PT1H",
                "RRULE:FREQ=WEEKLY;UNTIL=20270301T000000",
            ],
        ];
        let ranges = [
            (day(2026, 3, 1), day(2026, 4, 1)),
            (day(2026, 10, 1), day(2026, 11, 1)),
            (day(2026, 10, 31), day(2026, 11, 8)),
            (day(2026, 12, 25), day(2027, 1, 10)),
            (day(2028, 2, 25), day(2028, 3, 5)),
        ];

        for (index, rule) in rules.iter().enumerate() {
            let uid = format!("UID:{index}");
            let lines: Vec<&str> = [uid.as_str(), "SUMMARY:Rule"]
                .into_iter()
                .chain(rule.iter().copied())
                .collect();
            let calendars = calendar(&event(&lines));
            let mut shown = 0;

            for &(from, to) in &ranges {
                let restarted = complete(&calendars, from, to, new_york);
                assert_eq!(
                    restarted,
                    whole(&calendars, from, to, new_york),
                    "{rule:?} from {from} to {to}"
                );
                shown += restarted.len();
            }
            assert!(shown > 0, "{rule:?}");
        }
    }

    // a rule started again keeps its exceptions, a moved occurrence and a change to the rest
    #[test]
    fn a_restarted_rule_keeps_its_exceptions() {
        let calendars = calendar(&format!(
            "{}{}{}",
            event(&[
                "UID:daily",
                "SUMMARY:Walk",
                "DTSTART:20100101T070000",
                "DURATION:PT1H",
                "RRULE:FREQ=DAILY",
                "EXDATE:20261006T070000",
            ]),
            event(&[
                "UID:daily",
                "SUMMARY:Walk, late",
                "RECURRENCE-ID:20261007T070000",
                "DTSTART:20261007T200000",
                "DURATION:PT1H",
            ]),
            event(&[
                "UID:daily",
                "SUMMARY:Run",
                "RECURRENCE-ID;RANGE=THISANDFUTURE:20261008T070000",
                "DTSTART:20261008T060000",
                "DURATION:PT1H",
            ]),
        ));

        let found = complete(&calendars, day(2026, 10, 5), day(2026, 10, 9), plus_two);

        assert_eq!(
            found,
            whole(&calendars, day(2026, 10, 5), day(2026, 10, 9), plus_two)
        );
        assert_eq!(found.iter().filter(|o| o.title == "Walk, late").count(), 1);
        assert!(!found.iter().any(|o| o.start.date() == day(2026, 10, 6)));
        assert_eq!(
            titles(&found[found.len() - 1..]),
            [("Run", at(day(2026, 10, 8), 6, 0))]
        );
    }

    // a rule that cannot start again and runs to the limit before the range says some are missing
    #[test]
    fn a_rule_that_runs_to_the_limit_says_so() {
        let rule = |start: &str| {
            calendar(&event(&[
                "UID:1",
                "SUMMARY:Busy",
                start,
                "RRULE:FREQ=MINUTELY;BYHOUR=9",
            ]))
        };
        let october =
            |calendars| occurrences(calendars, day(2026, 10, 1), day(2026, 11, 1), plus_two);

        let old = rule("DTSTART:20100101T090000");
        let old = october(&old);
        assert!(old.partial);
        assert!(old.occurrences.is_empty());

        let new = rule("DTSTART:20260901T090000");
        let new = october(&new);
        assert!(!new.partial);
        assert_eq!(new.occurrences.len(), 31 * 60);
    }

    // a rule each second starts again just before a day, which it fills; six weeks of it are more
    // than the limit, and say so
    #[test]
    fn a_rule_each_second_fills_a_day() {
        let calendars = calendar(&event(&[
            "UID:tick",
            "SUMMARY:Tick",
            "DTSTART:20100101T000000",
            "RRULE:FREQ=SECONDLY",
        ]));

        let found = complete(&calendars, day(2026, 10, 8), day(2026, 10, 9), plus_two);
        assert_eq!(found.len(), 24 * 3600);
        assert_eq!(found[0].start, at(day(2026, 10, 8), 0, 0));
        assert_eq!(
            found[found.len() - 1].start,
            day(2026, 10, 8).and_hms_opt(23, 59, 59).unwrap()
        );

        let weeks = occurrences(&calendars, day(2026, 9, 28), day(2026, 11, 9), plus_two);
        assert!(weeks.partial);
        assert_eq!(weeks.occurrences[0].start, at(day(2026, 9, 28), 0, 0));
    }

    // an old change moves and names later occurrences without expanding the rule from it; the last
    // change, EXDATEs and in-range changes must match. A 2025-to-year-end rule fits calcard's limit.
    #[test]
    fn an_old_change_onward_holds_now() {
        let series = |zone: &str, [begins, moved, again]: [&str; 3], rule: &str| {
            calendar(&format!(
                "{}{}{}{}",
                event(&[
                    "UID:hourly",
                    "SUMMARY:Check",
                    &format!("DTSTART{zone}:{begins}0101T000000"),
                    "DURATION:PT10M",
                    rule,
                    &format!("EXDATE{zone}:20261010T121500"),
                ]),
                event(&[
                    "UID:hourly",
                    "SUMMARY:Moved",
                    &format!("RECURRENCE-ID;RANGE=THISANDFUTURE{zone}:{moved}0301T050000"),
                    &format!("DTSTART{zone}:{moved}0301T051500"),
                    "DURATION:PT30M",
                ]),
                event(&[
                    "UID:hourly",
                    "SUMMARY:Moved again",
                    &format!("RECURRENCE-ID;RANGE=THISANDFUTURE{zone}:{again}0601T101500"),
                    &format!("DTSTART{zone}:{again}0601T103000"),
                    "DURATION:PT30M",
                ]),
                event(&[
                    "UID:hourly",
                    "SUMMARY:Once",
                    &format!("RECURRENCE-ID{zone}:20261012T081500"),
                    &format!("DTSTART{zone}:20261012T090000"),
                    "DURATION:PT5M",
                ]),
            ))
        };

        for zone in ["", ";TZID=America/New_York"] {
            let recent = series(
                zone,
                ["2025", "2025", "2026"],
                "RRULE:FREQ=HOURLY;UNTIL=20270101T000000",
            );
            for (from, to) in [
                (day(2026, 10, 1), day(2026, 11, 1)),
                (day(2026, 10, 26), day(2026, 11, 9)),
            ] {
                let found = complete(&recent, from, to, new_york);
                assert_eq!(found, whole(&recent, from, to, new_york), "{zone} {from}");
            }

            let calendars = series(zone, ["2010", "2011", "2012"], "RRULE:FREQ=HOURLY");
            assert_eq!(
                complete(&calendars, day(2026, 10, 1), day(2026, 11, 1), new_york),
                complete(&recent, day(2026, 10, 1), day(2026, 11, 1), new_york),
                "{zone}"
            );

            let october = complete(&calendars, day(2026, 10, 1), day(2026, 11, 1), new_york);
            assert_eq!(october.len(), 31 * 24 - 1, "{zone}");
            assert!(
                october
                    .iter()
                    .all(|o| o.title == "Moved again" || o.title == "Once")
            );
            assert!(
                october
                    .iter()
                    .filter(|o| o.title == "Moved again")
                    .all(|o| o.start.minute() == 15 && o.span.1 - o.span.0 == 600)
            );
            assert_eq!(
                titles(
                    &complete(&calendars, day(2026, 10, 12), day(2026, 10, 13), new_york)[7..10]
                ),
                [
                    ("Moved again", at(day(2026, 10, 12), 7, 15)),
                    ("Once", at(day(2026, 10, 12), 9, 0)),
                    ("Moved again", at(day(2026, 10, 12), 9, 15)),
                ]
            );
        }
    }

    // a change onward that cannot take over where the rule starts again keeps it starting before
    // the change, so it still holds
    #[test]
    fn a_change_onward_that_cannot_take_over_holds() {
        let calendars = calendar(&format!(
            "{}{}",
            event(&[
                "UID:daily",
                "SUMMARY:Day",
                "DTSTART;VALUE=DATE:20100101",
                "RRULE:FREQ=DAILY",
            ]),
            event(&[
                "UID:daily",
                "SUMMARY:Morning",
                "RECURRENCE-ID;RANGE=THISANDFUTURE;VALUE=DATE:20110301",
                "DTSTART:20110301T090000",
                "DURATION:PT1H",
            ]),
        ));

        let (from, to) = (day(2026, 10, 1), day(2026, 11, 1));
        let found = complete(&calendars, from, to, plus_two);
        assert_eq!(found, whole(&calendars, from, to, plus_two));
        assert!(found.iter().all(|o| o.title == "Morning"));
        // each runs a day, the rule's own length, so the last of September reaches into the range
        assert_eq!(found.len(), 32);
    }

    // a COUNT over the limit still ends at its last occurrence, which it counts from its start
    #[test]
    fn a_long_count_ends_where_it_should() {
        let calendars = calendar(&event(&[
            "UID:count",
            "SUMMARY:Tick",
            "DTSTART:20100101T000000",
            "RRULE:FREQ=MINUTELY;INTERVAL=2;COUNT=250000",
        ]));

        // the 250000th starts 499998 minutes on: 14 Dec 2010, 05:18
        let found = complete(&calendars, day(2010, 12, 14), day(2010, 12, 15), plus_two);
        assert_eq!(found.last().unwrap().start, at(day(2010, 12, 14), 5, 18));
        assert_eq!(found.len(), 5 * 30 + 9 + 1);
    }

    // an event across the hour the clock repeats keeps its length and order
    #[test]
    fn an_event_across_the_repeated_hour_keeps_its_length() {
        let calendars = calendar(&format!(
            "{}{}",
            event(&[
                "UID:1",
                "SUMMARY:Across",
                "DTSTART:20261101T055000Z",
                "DTEND:20261101T061000Z",
            ]),
            event(&[
                "UID:2",
                "SUMMARY:After",
                "DTSTART:20261101T063000Z",
                "DTEND:20261101T064000Z",
            ]),
        ));

        let found = complete(&calendars, day(2026, 11, 1), day(2026, 11, 2), new_york);

        assert_eq!(
            titles(&found),
            [
                ("Across", at(day(2026, 11, 1), 1, 50)),
                ("After", at(day(2026, 11, 1), 1, 30)),
            ]
        );
        let across = &found[0];
        assert_eq!(across.end, at(day(2026, 11, 1), 1, 10));
        assert_eq!(across.span.1 - across.span.0, 20 * 60);
        assert!(!across.moment());
        assert!(across.on(day(2026, 11, 1)));
    }

    // a rule with a count or an end keeps it, the clamp only shortening one past the range
    #[test]
    fn a_rule_keeps_its_own_end() {
        let calendars = calendar(&format!(
            "{}{}",
            event(&[
                "UID:count",
                "SUMMARY:Course",
                "DTSTART;VALUE=DATE:20261001",
                "RRULE:FREQ=DAILY;COUNT=3",
            ]),
            event(&[
                "UID:until",
                "SUMMARY:Sprint",
                "DTSTART;VALUE=DATE:20261001",
                "RRULE:FREQ=WEEKLY;UNTIL=20261015",
            ]),
        ));

        let found = complete(&calendars, day(2026, 9, 1), day(2027, 1, 1), plus_two);

        assert_eq!(found.iter().filter(|o| o.title == "Course").count(), 3);
        assert_eq!(found.iter().filter(|o| o.title == "Sprint").count(), 3);
    }

    #[test]
    fn cancelled_events_and_todos_do_not_show() {
        let calendars = calendar(&format!(
            "{}BEGIN:VTODO\r\nUID:t\r\nSUMMARY:Task\r\nDTSTART:20261008T090000\r\nEND:VTODO\r\n",
            event(&[
                "UID:1",
                "SUMMARY:Off",
                "STATUS:CANCELLED",
                "DTSTART:20261008T090000",
            ]),
        ));

        assert_eq!(
            complete(&calendars, day(2026, 10, 1), day(2026, 11, 1), plus_two),
            []
        );
    }

    #[test]
    fn all_day_events_sort_first_then_by_start() {
        let calendars = calendar(&format!(
            "{}{}{}",
            event(&["UID:1", "SUMMARY:B", "DTSTART:20261008T090000"]),
            event(&["UID:2", "SUMMARY:A", "DTSTART:20261008T080000"]),
            event(&["UID:3", "SUMMARY:Day", "DTSTART;VALUE=DATE:20261008"]),
        ));

        let found = complete(&calendars, day(2026, 10, 8), day(2026, 10, 9), plus_two);

        assert_eq!(
            found.iter().map(|o| o.title.as_str()).collect::<Vec<_>>(),
            ["Day", "A", "B"]
        );
    }

    #[test]
    fn a_file_holds_any_number_of_calendars() {
        let one = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nEND:VCALENDAR\r\n";

        assert_eq!(parse(&one.repeat(3)).map(|found| found.len()), Ok(3));
        assert_eq!(parse(""), Err(String::from("no VCALENDAR in it")));
        assert!(
            parse("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\n").is_ok(),
            "read as far as it goes"
        );
    }

    // a file's contents are never said, only where it is
    #[test]
    fn a_bad_file_says_nothing_of_its_contents() {
        let problem = parse("secret meeting with someone\r\n").unwrap_err();

        assert!(!problem.contains("secret"), "{problem}");
    }

    #[test]
    fn the_default_place_is_the_data_directory() {
        assert_eq!(
            places(&[], Some(Path::new("/home/you/.local/share"))),
            [PathBuf::from("/home/you/.local/share/calendars")]
        );
        assert_eq!(
            places(&[String::from("/a.ics")], Some(Path::new("/x"))),
            [PathBuf::from("/a.ics")]
        );
    }

    // directories are read recursively, files named on their own as they are, and a missing
    // place is waited for at its nearest parent
    #[test]
    fn places_find_their_files_and_watches() {
        let root = std::env::temp_dir().join(format!("kanade-calendar-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("cal/work")).unwrap();
        fs::write(root.join("cal/a.ics"), "").unwrap();
        fs::write(root.join("cal/color"), "").unwrap();
        fs::write(root.join("cal/work/b.ICS"), "").unwrap();
        fs::write(root.join("one.ics"), "").unwrap();
        std::os::unix::fs::symlink(root.join("cal"), root.join("cal/work/loop")).unwrap();

        let found = find(&[
            root.join("cal"),
            root.join("one.ics"),
            root.join("missing/deeper"),
        ]);

        assert_eq!(
            found.files,
            [
                root.join("cal/a.ics"),
                root.join("cal/work/b.ICS"),
                root.join("one.ics"),
            ]
        );
        assert_eq!(
            found.targets,
            [
                (root.join("cal"), WATCHED_DIRECTORY, Want::Calendars),
                (root.join("cal/work"), WATCHED_DIRECTORY, Want::Calendars),
                (
                    root.clone(),
                    WATCHED_DIRECTORY,
                    Want::Named("one.ics".into())
                ),
                (root.join("one.ics"), WATCHED_FILE, Want::Any),
                (
                    root.clone(),
                    WATCHED_DIRECTORY,
                    Want::Named("missing".into())
                ),
            ]
        );

        fs::remove_dir_all(&root).unwrap();
    }

    // an event may be changed from the Surface only where Kanade wrote it, however its UID reads
    #[test]
    fn only_a_file_kanade_wrote_is_its_own() {
        let events = Path::new("/data/kanade/events");
        let event = |uid: &str| {
            calendar(&format!(
                "BEGIN:VEVENT\r\nUID:{uid}\r\nDTSTART:20261013T100000\r\nSUMMARY:x\r\nEND:VEVENT\r\n"
            ))
        };
        let own = event("ab-1@kanade");

        assert!(kept_here(&events.join("ab-1.ics"), &own, Some(events)));

        // a copy in a vdir, a file of another name, another UID in it, none, or no events directory
        assert!(!kept_here(Path::new("/vdir/ab-1.ics"), &own, Some(events)));
        assert!(!kept_here(&events.join("copy.ics"), &own, Some(events)));
        assert!(!kept_here(
            &events.join("ab-1.ics"),
            &event("cd-2@kanade"),
            Some(events)
        ));
        assert!(!kept_here(
            &events.join("ab-1.ics"),
            &event("ab-1@example.com"),
            Some(events)
        ));
        assert!(!kept_here(&events.join("ab-1.ics"), &[], Some(events)));
        assert!(!kept_here(&events.join("ab-1.ics"), &own, None));
    }

    #[test]
    fn only_calendar_entries_matter_in_a_calendar_directory() {
        let wants = [Want::Calendars];

        assert!(wanted(
            &wants,
            EventMask::CLOSE_WRITE,
            Some(OsStr::new("a.ics"))
        ));
        assert!(wanted(
            &wants,
            EventMask::MOVED_TO,
            Some(OsStr::new("b.ICS"))
        ));
        assert!(wanted(
            &wants,
            EventMask::CREATE | EventMask::ISDIR,
            Some(OsStr::new("work"))
        ));
        assert!(!wanted(
            &wants,
            EventMask::CLOSE_WRITE,
            Some(OsStr::new("a.ics.tmp"))
        ));
        assert!(!wanted(
            &wants,
            EventMask::CLOSE_WRITE,
            Some(OsStr::new("displayname"))
        ));
        assert!(wanted(&wants, EventMask::DELETE_SELF, None));

        let named = [Want::Named(OsString::from("one.ics"))];
        assert!(wanted(
            &named,
            EventMask::MOVED_TO,
            Some(OsStr::new("one.ics"))
        ));
        assert!(!wanted(
            &named,
            EventMask::MOVED_TO,
            Some(OsStr::new("two.ics"))
        ));
    }

    #[test]
    fn a_moment_on_a_day_boundary_is_on_its_own_day() {
        let midnight = Occurrence {
            title: String::new(),
            location: None,
            start: at(day(2026, 10, 9), 0, 0),
            end: at(day(2026, 10, 9), 0, 0),
            span: (0, 0),
            all_day: false,
            added: None,
        };

        assert!(midnight.on(day(2026, 10, 9)));
        assert!(!midnight.on(day(2026, 10, 8)));
        assert!(midnight.moment());
    }

    // the alarms that show, of plain and recurring events alike, as their triggers say (ADR 0043)
    #[test]
    fn an_event_keeps_the_alarms_that_show() {
        let calendars = calendar(
            "BEGIN:VEVENT\r\nUID:once\r\nSUMMARY:Review\r\n\
             DTSTART:20261012T100000Z\r\nDTEND:20261012T110000Z\r\n\
             BEGIN:VALARM\r\nACTION:DISPLAY\r\nDESCRIPTION:x\r\nTRIGGER:-PT15M\r\nEND:VALARM\r\n\
             BEGIN:VALARM\r\nACTION:AUDIO\r\nTRIGGER;RELATED=END:-PT5M\r\nEND:VALARM\r\n\
             BEGIN:VALARM\r\nACTION:EMAIL\r\nTRIGGER:-PT1H\r\nEND:VALARM\r\n\
             BEGIN:VALARM\r\nACTION:DISPLAY\r\nDESCRIPTION:x\r\n\
             TRIGGER;VALUE=DATE-TIME:20261012T080000Z\r\nEND:VALARM\r\n\
             END:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:daily\r\nSUMMARY:Standup\r\n\
             DTSTART:20261011T090000Z\r\nDTEND:20261011T091500Z\r\nRRULE:FREQ=DAILY\r\n\
             BEGIN:VALARM\r\nACTION:DISPLAY\r\nDESCRIPTION:x\r\nTRIGGER:-PT10M\r\nEND:VALARM\r\n\
             END:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:bare\r\nSUMMARY:Lunch\r\n\
             DTSTART:20261012T120000Z\r\nDTEND:20261012T130000Z\r\nEND:VEVENT\r\n",
        );
        let from = instant(at(day(2026, 10, 12), 0, 0), &plus_two).unwrap();
        let mut found = reminded(&calendars, (from, from + 24 * 3600), plus_two);
        found.sort_by_key(|reminded| reminded.occurrence.span.0);

        let read: Vec<(&str, i64, &[Trigger])> = found
            .iter()
            .map(|reminded| {
                (
                    reminded.uid.as_str(),
                    reminded.occurrence.span.0,
                    reminded.triggers.as_slice(),
                )
            })
            .collect();
        let eight = DateTime::parse_from_rfc3339("2026-10-12T08:00:00Z")
            .unwrap()
            .timestamp();

        assert_eq!(
            read,
            [
                ("daily", eight + 3600, &[Trigger::Start(-600)][..]),
                (
                    "once",
                    eight + 2 * 3600,
                    &[Trigger::Start(-900), Trigger::End(-300), Trigger::At(eight)][..]
                ),
                ("bare", eight + 4 * 3600, &[][..]),
            ]
        );
    }

    // a meeting link comes from the URL, LOCATION or DESCRIPTION, and only an allowed one
    #[test]
    fn an_event_links_to_the_meeting_its_fields_name() {
        let calendars = calendar(
            "BEGIN:VEVENT\r\nUID:url\r\nDTSTART:20261012T100000Z\r\n\
             URL:https://meet.google.com/abc-defg-hij\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:place\r\nDTSTART:20261012T110000Z\r\n\
             LOCATION:https://example.zoom.us/j/1\\, Room 4\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:notes\r\nDTSTART:20261012T120000Z\r\n\
             DESCRIPTION:Agenda\\nJoin https://teams.microsoft.com/l/x\\n\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:other\r\nDTSTART:20261012T130000Z\r\n\
             DESCRIPTION:https://example.com/j/1\r\nEND:VEVENT\r\n",
        );
        let from = instant(at(day(2026, 10, 12), 0, 0), &plus_two).unwrap();
        let mut found = reminded(&calendars, (from, from + 24 * 3600), plus_two);
        found.sort_by_key(|reminded| reminded.occurrence.span.0);

        let links: Vec<Option<&str>> = found.iter().map(|found| found.link.as_deref()).collect();

        assert_eq!(
            links,
            [
                Some("https://meet.google.com/abc-defg-hij"),
                Some("https://example.zoom.us/j/1"),
                Some("https://teams.microsoft.com/l/x"),
                None
            ]
        );
    }

    // calcard expands a recurring event written in UTC as though it had no zone
    #[test]
    fn a_recurring_event_in_utc_keeps_its_zone() {
        let calendars = calendar(&event(&[
            "UID:daily",
            "SUMMARY:Standup",
            "DTSTART:20261011T090000Z",
            "DTEND:20261011T091500Z",
            "RRULE:FREQ=DAILY",
        ]));

        let found = complete(&calendars, day(2026, 10, 12), day(2026, 10, 13), plus_two);
        let starts: Vec<NaiveDateTime> = found.iter().map(|found| found.start).collect();
        assert_eq!(starts, [at(day(2026, 10, 12), 11, 0)]);
    }

    #[test]
    fn reread_config_skips_parsing_when_places_are_unchanged_and_reloads_when_paths_change() {
        use std::process::Command;

        const CHILD: &str = "sources::calendar::tests::reread_config_skips_parsing_when_places_are_unchanged_and_reloads_when_paths_change_child";
        let root = std::env::temp_dir().join(format!("kanade-cal-reread-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let data = root.join("data");
        fs::create_dir_all(&data).unwrap();

        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CHILD, "--nocapture"])
            .env("KANADE_TEST_CAL_REREAD", root.to_str().unwrap())
            .env("HOME", &root)
            .env("XDG_DATA_HOME", &data)
            .status()
            .unwrap();

        fs::remove_dir_all(&root).unwrap();
        assert!(status.success());
    }

    #[test]
    fn reread_config_skips_parsing_when_places_are_unchanged_and_reloads_when_paths_change_child() {
        let Some(root) = std::env::var_os("KANADE_TEST_CAL_REREAD").map(PathBuf::from) else {
            return;
        };

        let dir_a = root.join("cal-a");
        let dir_b = root.join("cal-b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let sample = |uid: &str, summary: &str| {
            format!(
                "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nDTSTART:20261012T100000\r\nSUMMARY:{summary}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
            )
        };
        fs::write(dir_a.join("a1.ics"), sample("a1", "AlphaOne")).unwrap();
        fs::write(dir_b.join("b1.ics"), sample("b1", "BetaOne")).unwrap();

        let mut cfg = config::Config {
            calendars: vec![dir_a.to_string_lossy().into_owned()],
            ..config::Config::default()
        };
        config::install(cfg.clone());

        reread();
        let initial_gen = Calendars::read().generation;
        assert_eq!(Calendars::read().files, 1);

        // Adding a file on disk without changing `calendar.paths` does not re-parse on `reread_config()`.
        fs::write(dir_a.join("a2.ics"), sample("a2", "AlphaTwo")).unwrap();
        reread_config();
        assert_eq!(Calendars::read().generation, initial_gen);
        assert_eq!(Calendars::read().files, 1);

        // Direct `reread()` (used by inotify/google/subscriptions) still reads everything.
        reread();
        let after_full = Calendars::read().generation;
        assert_eq!(after_full, initial_gen + 1);
        assert_eq!(Calendars::read().files, 2);

        // Changing `calendar.paths` triggers a full reload in `reread_config()`.
        cfg.calendars = vec![dir_b.to_string_lossy().into_owned()];
        config::install(cfg);
        reread_config();
        let after_path_change = Calendars::read().generation;
        assert_eq!(after_path_change, after_full + 1);
        assert_eq!(Calendars::read().files, 1);
        let events = Calendars::read()
            .occurrences(day(2026, 10, 12), day(2026, 10, 13))
            .occurrences;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "BetaOne");

        // Subsequent `reread_config()` with the same new `calendar.paths` skips parsing again.
        fs::write(dir_b.join("b2.ics"), sample("b2", "BetaTwo")).unwrap();
        reread_config();
        assert_eq!(Calendars::read().generation, after_path_change);
        assert_eq!(Calendars::read().files, 1);
    }

    #[test]
    fn series_keeps_only_referenced_vtimezones_and_preserves_occurrences() {
        let vtimezone = |tzid: &str, location: &str| {
            format!(
                "BEGIN:VTIMEZONE\r\n\
                 TZID:{tzid}\r\n\
                 X-LIC-LOCATION:{location}\r\n\
                 BEGIN:STANDARD\r\n\
                 TZOFFSETFROM:+0000\r\n\
                 TZOFFSETTO:+0000\r\n\
                 TZNAME:STD\r\n\
                 DTSTART:19700101T000000\r\n\
                 END:STANDARD\r\n\
                 END:VTIMEZONE\r\n"
            )
        };

        let ics = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//EN\r\n{}{}{}{}{}{}{}END:VCALENDAR\r\n",
            vtimezone("Custom/NewYork", "America/New_York"),
            vtimezone("Custom/Tokyo", "Asia/Tokyo"),
            vtimezone("Custom/London", "Europe/London"),
            vtimezone("Custom/Unused", "Europe/Paris"),
            event(&[
                "UID:ny",
                "SUMMARY:NY Daily",
                "DTSTART;TZID=Custom/NewYork:20261001T090000",
                "DURATION:PT1H",
                "RRULE:FREQ=DAILY",
            ]),
            event(&[
                "UID:tokyo",
                "SUMMARY:Tokyo Daily",
                "DTSTART;TZID=Custom/Tokyo:20261001T090000",
                "DURATION:PT1H",
                "RRULE:FREQ=DAILY",
            ]),
            event(&[
                "UID:london",
                "SUMMARY:London Once",
                "DTSTART;TZID=Custom/London:20261005T120000",
                "DURATION:PT1H",
            ]),
        );

        let raw = parse(&ics).expect("a calendar");
        assert_eq!(raw.len(), 1);

        let split: Vec<ICalendar> = raw.clone().into_iter().flat_map(series).collect();
        assert_eq!(split.len(), 3);

        let tzids = |cal: &ICalendar| -> Vec<String> {
            cal.timezones()
                .filter_map(|tz| text(tz, &ICalendarProperty::Tzid))
                .collect()
        };
        assert_eq!(tzids(&split[0]), ["Custom/NewYork"]);
        assert_eq!(tzids(&split[1]), ["Custom/Tokyo"]);
        assert_eq!(tzids(&split[2]), ["Custom/London"]);

        let from = day(2026, 10, 5);
        let to = day(2026, 10, 7);
        assert_eq!(
            complete(&split, from, to, plus_two),
            complete(&raw, from, to, plus_two)
        );
    }

    #[test]
    fn series_prunes_vevent_bloat_properties_while_preserving_scheduling_and_display_data() {
        let ics = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//EN\r\n\
             BEGIN:VTIMEZONE\r\n\
             TZID:Custom/Zone\r\n\
             X-LIC-LOCATION:UTC\r\n\
             BEGIN:STANDARD\r\n\
             TZOFFSETFROM:+0000\r\n\
             TZOFFSETTO:+0000\r\n\
             TZNAME:UTC\r\n\
             DTSTART:19700101T000000\r\n\
             END:STANDARD\r\n\
             END:VTIMEZONE\r\n\
             {}\
             END:VCALENDAR\r\n",
            event(&[
                "UID:standup",
                "SUMMARY:Team Standup",
                "DESCRIPTION:Daily sync",
                "URL:https://meet.example.com/standup",
                "LOCATION:Room 1",
                "STATUS:CONFIRMED",
                "SEQUENCE:2",
                "DTSTART;TZID=Custom/Zone:20261001T090000",
                "DURATION:PT30M",
                "RRULE:FREQ=DAILY",
                "ATTENDEE;CN=Alice:mailto:alice@example.com",
                "ORGANIZER;CN=Bob:mailto:bob@example.com",
                "ATTACH:https://example.com/agenda.pdf",
                "COMMENT:Optional",
                "CATEGORIES:Work,Sync",
                "CONTACT:Bob",
                "RESOURCES:Projector",
                "RELATED-TO:parent-uid",
                "REQUEST-STATUS:2.0;Success",
                "CREATED:20260901T000000Z",
                "DTSTAMP:20260901T000000Z",
                "LAST-MODIFIED:20260902T000000Z",
                "X-ALT-DESC;FMTTYPE=text/html:<p>Daily sync</p>",
                "BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT10M\r\nDESCRIPTION:Reminder\r\nEND:VALARM",
            ]),
        );

        let raw = parse(&ics).expect("a calendar");
        let split: Vec<ICalendar> = raw.clone().into_iter().flat_map(series).collect();
        assert_eq!(split.len(), 1);

        let vevent = split[0]
            .components
            .iter()
            .find(|c| c.component_type == ICalendarComponentType::VEvent)
            .expect("vevent");

        for dropped in [
            ICalendarProperty::Attendee,
            ICalendarProperty::Organizer,
            ICalendarProperty::Attach,
            ICalendarProperty::Comment,
            ICalendarProperty::Categories,
            ICalendarProperty::Contact,
            ICalendarProperty::Resources,
            ICalendarProperty::RelatedTo,
            ICalendarProperty::RequestStatus,
            ICalendarProperty::Created,
            ICalendarProperty::Dtstamp,
            ICalendarProperty::LastModified,
        ] {
            assert!(
                vevent.property(&dropped).is_none(),
                "{dropped:?} not pruned"
            );
        }
        assert!(
            !vevent
                .entries
                .iter()
                .any(|entry| matches!(entry.name, ICalendarProperty::Other(_))),
            "Other/X- properties not pruned"
        );

        assert_eq!(
            text(vevent, &ICalendarProperty::Summary).as_deref(),
            Some("Team Standup")
        );
        assert_eq!(
            text(vevent, &ICalendarProperty::Description).as_deref(),
            Some("Daily sync")
        );
        assert_eq!(
            text(vevent, &ICalendarProperty::Url).as_deref(),
            Some("https://meet.example.com/standup")
        );
        assert_eq!(
            text(vevent, &ICalendarProperty::Location).as_deref(),
            Some("Room 1")
        );
        assert!(vevent.property(&ICalendarProperty::Rrule).is_some());

        // VTimezone X-LIC-LOCATION and VAlarm remain intact.
        let vtz = split[0]
            .components
            .iter()
            .find(|c| c.component_type == ICalendarComponentType::VTimezone)
            .expect("vtimezone");
        assert!(
            vtz.entries
                .iter()
                .any(|entry| matches!(entry.name, ICalendarProperty::Other(_)))
        );
        let valarm = split[0]
            .components
            .iter()
            .find(|c| c.component_type == ICalendarComponentType::VAlarm)
            .expect("valarm");
        assert!(valarm.property(&ICalendarProperty::Trigger).is_some());

        let from = day(2026, 10, 5);
        let to = day(2026, 10, 7);
        assert_eq!(
            complete(&split, from, to, plus_two),
            complete(&raw, from, to, plus_two)
        );
        let span = (
            instant(at(from, 0, 0), &plus_two).unwrap(),
            instant(at(to, 0, 0), &plus_two).unwrap(),
        );
        assert_eq!(
            reminded(&split, span, plus_two),
            reminded(&raw, span, plus_two)
        );
    }
}
