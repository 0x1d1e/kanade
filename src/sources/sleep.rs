//! Lock before sleep (docs/archived/design.md Idle/suspend): logind says `PrepareForSleep(true)` as the
//! machine is about to suspend or hibernate, and waits on delay inhibitors, up to its
//! `InhibitDelayMaxUSec`, before it sleeps. While awake Kanade holds one, asks for a lock as sleep
//! comes, and lets go once a lock screen confirms it (`lock::hold`), so the session wakes locked
//! and shows nothing of it on the way. Until it wakes, `PrepareForSleep(false)`, no password
//! unlocks (`lock::sleeping`); then it takes one again.
//!
//! A hold that ends without the lock leaves the session unlocked as it sleeps, and two causes end
//! differently. niri being too slow to confirm is put right: the lock is owed, and asked again as
//! the machine wakes (`Relock`), at once and then with a backoff, until it holds or the session
//! locks some other way. A lock that cannot be asked at all is never asked, then or later: with no
//! PAM service file (`lock::pam`) nothing could unlock the session, so the machine sleeps and
//! wakes unlocked, deliberately, as a lock nothing can open is worse than none. `kanade doctor`
//! names the missing service.
//!
//! logind's `Inhibit` hands back an fd held directly (`OwnedFd`): closing it lets go of the delay
//! inhibitor at once, and `FD_CLOEXEC` ensures spawned children never inherit it. A failed ask is
//! retried with backoff, `systemd-logind` restarts (`NameOwnerChanged`) drop any stale fd and
//! re-acquire at once, and `kanade status` says how it stands. Caffeine is about idle, not sleep:
//! an asked-for suspend locks with it on too.
//!
//! Over the shared system bus (`Bus::system()`), which reconnects with backoff when lost; each
//! connection asks logind whether it is on its way to sleep, as a signal may have been missed in
//! between. Only logind saying it is not opens the gate: a bus lost, or a logind that does not
//! answer, keeps it as it was.
//!
//! An idle lock is the idle Module's (`crate::idle`, ADR 0047), or an idle daemon's, like hypridle
//! running `kanade lock`; both honor caffeine's idle inhibitor.

use std::os::fd::OwnedFd;
use std::sync::Mutex;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use kanade_runtime::MutexExt;

use zbus::{MatchRule, message::Type};

use crate::backoff::Backoff;
use crate::bus::{Argument, Bus, SignalEvent, Value};
use crate::{hooks, lock, supervise};

const LOGIND: &str = "org.freedesktop.login1";
const PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const DBUS_NAME: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";

// logind's own default for `InhibitDelayMaxUSec`, for when it does not say
const DELAY: Duration = Duration::from_secs(5);

// the wait before taking an inhibitor again, doubled at each failure up to `LONGEST`
const FIRST: Duration = Duration::from_secs(1);
const LONGEST: Duration = Duration::from_secs(300);

// what the sleep thread hears, from logind and the system bus
enum Event {
    Sleep(bool),

    // logind gained a new unique bus name (restarted while D-Bus stayed up)
    LogindRestarted,

    // the shared system bus disconnected or reconnected
    Disconnected,
    Reconnected,
}

// where the inhibitor stands, for `kanade status`
enum Health {
    Starting,
    Held,

    // let go of, as the machine sleeps
    Sleeping,

    // none, why, and when it is tried again
    Missing(String, Instant),

    // the system bus was lost, why, and when it is connected to again
    Lost(String, Instant),
}

static HEALTH: Mutex<Health> = Mutex::new(Health::Starting);

// a delay inhibitor, held until dropped; closing the fd lets go of it immediately
struct Delay {
    _fd: OwnedFd,
}

/*
 * the lock a sleep began without, asked again as the machine wakes: at once, then each failure
 * waits twice as long, as the inhibitor's own retry does
 */
struct Relock {
    backoff: Backoff,

    // None while no lock is owed, or once one holds
    at: Option<Instant>,
}

impl Relock {
    fn new() -> Self {
        Self {
            backoff: Backoff::new(FIRST, LONGEST),
            at: None,
        }
    }

    /*
     * the pre-sleep hold ended without the lock. One that `askable` says may be asked is owed at
     * once, as the machine wakes; one that cannot be asked at all, as with no PAM service, is not:
     * asking it would lock the session with nothing to unlock it
     */
    fn owed(&mut self, askable: bool, now: Instant) {
        if askable {
            self.backoff.reset();
            self.at = Some(now);
        }
    }

    fn due(&self, now: Instant) -> bool {
        self.at.is_some_and(|at| at <= now)
    }

    // the machine woke: a lock still owed is asked at once, as waking is a fresh chance
    fn woke(&mut self, now: Instant) {
        if self.at.is_some() {
            self.backoff.reset();
            self.at = Some(now);
        }
    }

    // it holds: nothing more is owed
    fn held(&mut self) {
        self.at = None;
    }

    // asking it failed at `now`: when to try again
    fn failed(&mut self, now: Instant) -> Instant {
        let at = now + self.backoff.failed();
        self.at = Some(at);
        at
    }
}

// when to take an inhibitor again: soon at first, then each failure waits twice as long
struct Retry {
    backoff: Backoff,

    // None while one is held, or while the machine sleeps
    at: Option<Instant>,
}

impl Retry {
    fn now(now: Instant) -> Self {
        Self {
            backoff: Backoff::new(FIRST, LONGEST),
            at: Some(now),
        }
    }

    fn due(&self, now: Instant) -> bool {
        self.at.is_some_and(|at| at <= now)
    }

    fn held(&mut self) {
        self.at = None;
    }

    // taking one failed at `now`: when to try again
    fn failed(&mut self, now: Instant) -> Instant {
        let at = now + self.backoff.failed();
        self.at = Some(at);
        at
    }
}

pub fn spawn() {
    supervise::spawn("sleep", follow);
}

// for `kanade status`
pub fn status() -> String {
    let line = match &*HEALTH.locked() {
        Health::Starting => String::from("taking a delay inhibitor"),
        Health::Held => String::from("delay inhibitor held"),
        Health::Sleeping => String::from("delay inhibitor let go of, for sleep"),
        Health::Missing(why, again) => format!(
            "no delay inhibitor, so sleep may come before the lock: {why}; trying again in {}s",
            again.saturating_duration_since(Instant::now()).as_secs()
        ),
        Health::Lost(why, again) => format!(
            "no system bus, so sleep may come before the lock: {why}; connecting again in {}s",
            again.saturating_duration_since(Instant::now()).as_secs()
        ),
    };

    format!("sleep: {line}")
}

fn health(health: Health) {
    *HEALTH.locked() = health;
}

/*
 * runs for good on its own thread over the shared system bus. The gate stays shut while the
 * machine may be on its way to sleep, until logind says it is not.
 */
fn follow() {
    health(Health::Starting);
    let (tell, events) = mpsc::channel();

    // `sender(LOGIND)` ensures `Bus` tracks `org.freedesktop.login1` ownership synchronously before
    // delivering any `PrepareForSleep` signal or `Reconnected` event.
    let sleep_rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(LOGIND)
        .expect("valid logind bus name")
        .path(PATH)
        .expect("valid logind path")
        .interface(MANAGER)
        .expect("valid logind manager interface")
        .member("PrepareForSleep")
        .expect("valid member")
        .build();
    let sleep_tell = tell.clone();
    let _sleep_guard = Bus::system().watch_signals(sleep_rule, true, move |event| match event {
        SignalEvent::Disconnected => sleep_tell.send(Event::Disconnected).is_ok(),
        SignalEvent::Reconnected => sleep_tell.send(Event::Reconnected).is_ok(),
        SignalEvent::Signal(signal) => {
            let Some(Value::Bool(sleeping)) = signal.arguments().first() else {
                return true;
            };

            // Update the lock gate immediately before inhibitor / hook handling runs.
            if *sleeping {
                lock::sleeping();
            } else {
                lock::woke();
            }

            sleep_tell.send(Event::Sleep(*sleeping)).is_ok()
        }
    });

    let owner_rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(DBUS_NAME)
        .expect("valid DBus bus name")
        .path(DBUS_PATH)
        .expect("valid DBus path")
        .interface(DBUS_NAME)
        .expect("valid DBus interface")
        .member("NameOwnerChanged")
        .expect("valid member")
        .add_arg(LOGIND)
        .expect("valid arg0")
        .build();
    let owner_tell = tell.clone();
    let _owner_guard = Bus::system().watch_signals(owner_rule, false, move |event| {
        if let SignalEvent::Signal(signal) = event
            && let [Value::Text(name), Value::Text(_old), Value::Text(new)] = signal.arguments()
            && name == LOGIND
            && !new.is_empty()
        {
            return owner_tell.send(Event::LogindRestarted).is_ok();
        }
        true
    });

    /*
     * a sleep begun or ended while no run was heard, as after a restart or a lost bus; before any
     * signal is, so one after it is not undone. Not knowing is no wake
     */
    match preparing() {
        Some(true) => {
            lock::sleeping();
            let _ = tell.send(Event::Sleep(true));
        }
        Some(false) => lock::woke(),
        None => eprintln!("kanade: logind does not say whether the machine is on its way to sleep"),
    }

    let mut delay: Option<Delay> = None;
    let mut asleep = false;
    let mut retry = Retry::now(Instant::now());
    let mut relock = Relock::new();
    let mut said = String::new();
    let mut unheld = String::new();
    let mut patience = read_patience();

    loop {
        if !asleep && retry.due(Instant::now()) {
            match take() {
                Ok(held) => {
                    delay = Some(held);
                    retry.held();
                    said.clear();
                    health(Health::Held);
                }
                Err(why) => {
                    // said once, not at every try
                    if why != said {
                        eprintln!(
                            "kanade: no delay inhibitor, so sleep may come before the lock: {why}"
                        );
                    }

                    let at = retry.failed(Instant::now());
                    health(Health::Missing(why.clone(), at));
                    said = why;
                }
            }
        }

        // a sleep that began without the lock owes one: asked again, now that the machine is awake
        if !asleep && relock.due(Instant::now()) {
            match hold_again(patience) {
                Ok(()) => {
                    eprintln!("kanade: locked on waking, as sleep began without it");
                    relock.held();
                    unheld.clear();
                }
                Err(why) => {
                    let now = Instant::now();
                    let at = relock.failed(now);

                    // said once, not at every try
                    if why != unheld {
                        eprintln!(
                            "kanade: no lock on waking, asking again in {:?}: {why}",
                            at - now
                        );
                    }

                    unheld = why;
                }
            }
        }

        // the sooner of the inhibitor's next try and the owed lock's
        let due = if asleep {
            None
        } else {
            match (retry.at, relock.at) {
                (Some(at), Some(owed)) => Some(at.min(owed)),
                (at, owed) => at.or(owed),
            }
        };

        // never disconnected: `tell` is kept
        let event = match due {
            Some(at) => match events.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(event) => event,
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => continue,
            },
            None => match events.recv() {
                Ok(event) => event,
                Err(_) => continue,
            },
        };

        match event {
            // heard twice, as when it began before this run did, it locks once more
            Event::Sleep(true) => {
                asleep = true;

                if delay.is_none() {
                    eprintln!("kanade: no delay inhibitor, so sleep may come before the lock");
                }

                // started before the lock is asked, which it never waits on
                let hook = hooks::fire(hooks::Event::Suspend);
                let asked = Instant::now();

                match lock::hold(patience) {
                    Ok(()) => {
                        eprintln!("kanade: locked before sleep");
                        unheld.clear();
                    }
                    Err(why) => {
                        eprintln!("kanade: did not lock before sleep: {why}");

                        /*
                         * niri too slow is put right as the machine wakes; a lock that cannot be
                         * asked (no PAM service) is not owed one, as asking it would lock the
                         * session with nothing to unlock it
                         */
                        relock.owed(lock::pam().is_some(), Instant::now());
                    }
                }

                // sleep waits for the hook only as long as logind's delay allows
                if let Some(hook) = hook
                    && !hook.wait(patience.saturating_sub(asked.elapsed()))
                {
                    eprintln!("kanade: the suspend hook still runs as the machine sleeps");
                }

                delay = None;
                health(Health::Sleeping);
            }
            // also said when a sleep failed, or never began here
            Event::Sleep(false) => {
                if std::mem::replace(&mut asleep, false) {
                    hooks::fire(hooks::Event::Resume);
                }

                // a lock the sleep began without is asked as the machine wakes, not later
                relock.woke(Instant::now());

                if delay.is_none() {
                    retry = Retry::now(Instant::now());
                }
            }
            Event::LogindRestarted => {
                delay = None;
                patience = read_patience();

                match preparing() {
                    Some(true) => {
                        lock::sleeping();
                        let _ = tell.send(Event::Sleep(true));
                    }
                    Some(false) => {
                        lock::woke();
                        if asleep {
                            let _ = tell.send(Event::Sleep(false));
                        }
                    }
                    None => eprintln!(
                        "kanade: logind does not say whether the machine is on its way to sleep"
                    ),
                }

                if !asleep {
                    health(Health::Starting);
                    retry = Retry::now(Instant::now());
                }
            }
            Event::Disconnected => {
                health(Health::Lost(
                    String::from("the system bus closed"),
                    Instant::now(),
                ));
            }
            Event::Reconnected => {
                patience = read_patience();

                match preparing() {
                    Some(true) => {
                        lock::sleeping();
                        let _ = tell.send(Event::Sleep(true));
                    }
                    Some(false) => {
                        lock::woke();
                        if asleep {
                            let _ = tell.send(Event::Sleep(false));
                        }
                    }
                    None => eprintln!(
                        "kanade: logind does not say whether the machine is on its way to sleep"
                    ),
                }

                if delay.is_some() {
                    health(Health::Held);
                } else if !asleep {
                    health(Health::Starting);
                    retry = Retry::now(Instant::now());
                }
            }
        }
    }
}

/*
 * the lock a sleep began without, asked as the machine wakes. One that holds already needs no
 * second ask, which would drop a password typed on the lock screen meanwhile (`Requests::request`)
 */
fn hold_again(patience: Duration) -> Result<(), String> {
    if lock::confirmed() {
        return Ok(());
    }

    lock::hold(patience)
}

/*
 * whether logind is on its way to sleep, as for a password typed while the gate is shut;
 * None when it does not answer
 */
pub fn preparing() -> Option<bool> {
    match Bus::system().property(LOGIND, PATH, MANAGER, "PreparingForSleep") {
        Value::Bool(preparing) => Some(preparing),
        _ => None,
    }
}

// a delay inhibitor on sleep, held as an OwnedFd from logind until dropped
fn take() -> Result<Delay, String> {
    let fd = Bus::system().call_fd(
        LOGIND,
        PATH,
        MANAGER,
        "Inhibit",
        &[
            Argument::from("sleep"),
            Argument::from("Kanade"),
            Argument::from("Locking the session before sleep"),
            Argument::from("delay"),
        ],
    )?;

    Ok(Delay { _fd: fd })
}

// how long logind waits on a delay inhibitor before it sleeps anyway, asked once a run
fn read_patience() -> Duration {
    match Bus::system().property(LOGIND, PATH, MANAGER, "InhibitDelayMaxUSec") {
        Value::Number(micros) if micros > 0.0 => Duration::from_micros(micros as u64),
        _ => DELAY,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /*
     * a sleep that began without the lock owes one asked again as the machine wakes: at once when
     * niri was too slow, never when no PAM service means no lock may be asked at all
     */
    #[test]
    fn a_sleep_that_began_without_the_lock_asks_it_again_as_the_machine_wakes() {
        let now = Instant::now();
        let mut relock = Relock::new();
        assert!(!relock.due(now));

        // niri did not hold it in time: the wake's first turn asks it
        relock.owed(true, now);
        assert!(relock.due(now));

        // held this time: nothing more is owed
        relock.held();
        assert!(!relock.due(now));

        // still not held: each ask waits twice as long as the one before
        let at = relock.failed(now);
        assert!(!relock.due(now));
        assert!(relock.due(at));
        let later = relock.failed(at);
        assert_eq!(later - at, 2 * FIRST);

        // the next sleep's wake asks it at once, not when that backoff would have
        let woke = at + Duration::from_secs(1);
        relock.woke(woke);
        assert!(relock.due(woke));
        assert_eq!(relock.at, Some(woke));

        // nothing owed wakes nothing
        let mut idle = Relock::new();
        idle.woke(now);
        assert!(!idle.due(now));

        // no PAM service: no lock may be asked, before sleep or after, so none is owed
        let mut relock = Relock::new();
        relock.owed(false, now);
        assert!(!relock.due(now));
        assert!(!relock.due(now + LONGEST));
    }
}
