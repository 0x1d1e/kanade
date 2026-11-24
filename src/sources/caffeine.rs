//! Caffeine (docs/archived/design.md Caffeine, ADR 0011): `kanade caffeine on [duration]` keeps the
//! session from going idle, so nothing that waits on idle, like the idle Module or hypridle, locks
//! or suspends it;
//! `off` lets it go idle again and `toggle` does whichever it is not. While on, a Persistent Ongoing
//! Caffeine Activity says so and offers Turn off.
//!
//! logind holds the inhibitor for as long as the returned file descriptor (`OwnedFd`) stays open:
//! dropping `Holding` on `turn_off()`, duration expiration, replacement, or exit closes the fd and
//! releases the inhibitor immediately without spawning `systemd-inhibit` or `setpriv`.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::os::fd::OwnedFd;
use std::sync::{Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use kanade_runtime::{MutexExt, service::Service};

use super::capture::SHOWN;
use super::timer;
use crate::bus::{Argument, Bus};
use crate::island::activity::{
    Action, Activity, Awake, Detail, Id, Interrupt, Kind, Lifetime, Priority, Scope,
};
use crate::island::service::IslandService;
use crate::later::Later;

const LOGIND: &str = "org.freedesktop.login1";
const PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";

// the Activity's action that turns caffeine off
pub const OFF: &str = "off";

// the last lines a process printed before closing stderr (shared by night_light and dictation)
const SAID: usize = 4;

static CAFFEINE: Mutex<Caffeine> = Mutex::new(Caffeine {
    holding: None,
    issued: 0,
    timer_running: false,
});

static CHANGED: Condvar = Condvar::new();

#[derive(Default)]
struct Caffeine {
    // the inhibitor's holder, none while caffeine is off
    holding: Option<Holding>,

    /*
     * the serials given out since Kanade started, never given again, so a serial names one
     * holder: a stale Turn off or end never mistakes a newer one
     */
    issued: u64,

    // whether the duration timeout watcher thread is currently running
    timer_running: bool,
}

struct Holding {
    serial: u64,
    length: Option<Duration>,
    expires_at: Option<Instant>,

    // closed immediately on drop, releasing logind's idle inhibitor
    _fd: OwnedFd,
}

// what `kanade caffeine` asks; a duration ends it on its own, none holds it until turned off
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    On(Option<Duration>),
    Off,
    Toggle(Option<Duration>),
    Status,
}

impl Request {
    pub fn parse(arguments: &[&str]) -> Option<Request> {
        let lasting = |text| timer::duration(text).map(Some);

        match arguments {
            ["on"] => Some(Request::On(None)),
            ["on", text] => lasting(text).map(Request::On),
            ["off"] => Some(Request::Off),
            ["toggle"] => Some(Request::Toggle(None)),
            ["toggle", text] => lasting(text).map(Request::Toggle),
            ["status"] => Some(Request::Status),
            _ => None,
        }
    }
}

// the length caffeine holds for, as `kanade` prints it
fn held_for(length: Option<Duration>) -> String {
    match length {
        Some(length) => format!("on for {}", self::length(length)),
        None => String::from("on until turned off"),
    }
}

// whether caffeine holds its inhibitor now
pub fn holding() -> bool {
    CAFFEINE.locked().holding.is_some()
}

/*
 * the serial of the newest holder; none while caffeine is off. A serial is never given again, so
 * it names one `on`, and another `on` or an end changes it
 */
pub fn newest() -> Option<u64> {
    CAFFEINE
        .locked()
        .holding
        .as_ref()
        .map(|holder| holder.serial)
}

/*
 * does what `request` asks and answers `later` with how caffeine is left. `on` acquires the idle
 * inhibitor fd from logind directly and holds it until turned off, replaced, expired, or exit
 */
pub fn request(request: Request, later: Later) {
    let mut caffeine = CAFFEINE.locked();

    match request {
        Request::Status => later.done(caffeine.status()),
        Request::Off => {
            caffeine.turn_off();
            later.done("off");
        }
        Request::Toggle(_) if caffeine.holding.is_some() => {
            caffeine.turn_off();
            later.done("off");
        }
        Request::On(length) | Request::Toggle(length) => match caffeine.turn_on(length) {
            Ok(_) => later.done(held_for(length)),
            Err(why) => later.refused(why),
        },
    }
}

// turns off the caffeine that `serial` names, as its Activity's Turn off does
pub fn act(key: &str, serial: &str) {
    let mut caffeine = CAFFEINE.locked();

    if key == OFF
        && let Ok(serial) = serial.parse::<u64>()
        && caffeine
            .holding
            .as_ref()
            .is_some_and(|holding| holding.serial == serial)
    {
        caffeine.turn_off();
    }
}

fn inhibit() -> Result<OwnedFd, String> {
    Bus::system().call_fd(
        LOGIND,
        PATH,
        MANAGER,
        "Inhibit",
        &[
            Argument::from("idle"),
            Argument::from("Kanade"),
            Argument::from("Caffeine is on"),
            Argument::from("block"),
        ],
    )
}

impl Caffeine {
    // like "on for 1h" or "off"
    fn status(&self) -> String {
        match &self.holding {
            Some(holding) => held_for(holding.length),
            None => String::from("off"),
        }
    }

    fn turn_on(&mut self, length: Option<Duration>) -> Result<u64, String> {
        let fd = match inhibit() {
            Ok(fd) => fd,
            Err(why) => {
                eprintln!("caffeine: did not turn on: {why}");
                self.refused(&why);
                return Err(why);
            }
        };

        let expires_at = length.map(|duration| Instant::now() + duration);
        if expires_at.is_some() && !self.timer_running {
            if let Err(error) = thread::Builder::new()
                .name(String::from("caffeine"))
                .spawn(watch_timeout)
            {
                let why = format!("cannot start caffeine timer: {error}");
                eprintln!("caffeine: did not turn on: {why}");
                self.refused(&why);
                return Err(why);
            }
            self.timer_running = true;
        }

        self.issued += 1;
        let serial = self.issued;

        // Replace after acquiring the new fd so an active inhibitor never lapses on renewal
        self.holding = Some(Holding {
            serial,
            length,
            expires_at,
            _fd: fd,
        });
        CHANGED.notify_all();
        crate::idle::look();

        // Under the lock, so a later turn_off or expiry withdraws after
        IslandService::write().post(on(serial, length), Instant::now());

        Ok(serial)
    }

    // an `on` that failed shows why, as a keybind has no reply to read; one already on stays on
    fn refused(&self, why: &str) {
        if self.holding.is_none() {
            IslandService::write().post(failed(why.to_owned()), Instant::now());
        }
    }

    fn turn_off(&mut self) {
        if self.holding.take().is_some() {
            CHANGED.notify_all();
            crate::idle::look();
            IslandService::write().withdraw(&id(), Instant::now());
        }
    }

    fn expire(&mut self) {
        if self.holding.take().is_some() {
            crate::idle::look();
            IslandService::write().withdraw(&id(), Instant::now());
        }
    }
}

fn watch_timeout() {
    let mut caffeine = CAFFEINE.locked();

    loop {
        let Some(deadline) = caffeine.holding.as_ref().and_then(|h| h.expires_at) else {
            caffeine.timer_running = false;
            return;
        };

        let now = Instant::now();
        if now >= deadline {
            caffeine.expire();
            caffeine.timer_running = false;
            return;
        }

        let (guard, _) = CHANGED
            .wait_timeout(caffeine, deadline.saturating_duration_since(now))
            .unwrap_or_else(PoisonError::into_inner);
        caffeine = guard;
    }
}

// the last `SAID` lines `said` prints until it closes
pub fn last_lines(said: Option<impl Read>) -> VecDeque<String> {
    let mut last = VecDeque::with_capacity(SAID);

    for line in said
        .into_iter()
        .flat_map(|said| BufReader::new(said).lines().map_while(Result::ok))
    {
        if last.len() == SAID {
            last.pop_front();
        }

        last.push_back(line);
    }

    last
}

// like 1h30m, 25m or 90s as 1m30s, as `timer start` takes it
pub fn length(length: Duration) -> String {
    let seconds = length.as_secs();
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);

    [(hours, "h"), (minutes, "m"), (seconds, "s")]
        .iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, unit)| format!("{count}{unit}"))
        .collect()
}

// one caffeine at a time, a failure replacing it
fn id() -> Id {
    Id::new(Kind::Caffeine, "caffeine")
}

// Ongoing like a timer: over Media, a Satellite beside a higher primary, on every island
fn on(serial: u64, length: Option<Duration>) -> Activity {
    Activity::new(
        id(),
        Priority::Ongoing,
        Lifetime::Persistent,
        Scope::Global,
        Interrupt::None,
    )
    .expect("a Persistent that does not auto-expand is valid")
    .with_actions(vec![Action {
        key: String::from(OFF),
        label: String::from("Turn off"),
    }])
    .with_detail(Detail::Caffeine(Awake::On {
        serial: serial.to_string(),
        length,
    }))
}

// as a failed recording shows, on the output the user is looking at
fn failed(why: String) -> Activity {
    Activity::new(
        id(),
        Priority::Actionable,
        Lifetime::Transient(SHOWN),
        Scope::FocusedOutput,
        Interrupt::None,
    )
    .expect("a Transient that does not auto-expand is valid")
    .with_detail(Detail::Caffeine(Awake::Failed { why }))
}
