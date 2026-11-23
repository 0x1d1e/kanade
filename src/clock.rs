#![allow(unsafe_code)]

//! The local time Rest shows. A window that draws it subscribes to `WallClock` and arms one
//! timer for the next minute; when it fires, only the windows that drew the time draw again, and
//! they arm it for the minute after. A window that stops drawing it stops arming it, so with no
//! island at Rest nothing wakes.
//!
//! std has no local time, so this asks libc, which std links
//! anyway: `localtime_r` for the time zone and its daylight saving, and a `CLOCK_REALTIME` timerfd
//! for the minute. A monotonic deadline would fall behind across a suspend or a clock step; the
//! timerfd fires at the wall minute after a resume, and a step cancels it, which redraws at once.
//!
//! This is Kanade's platform boundary: the only `unsafe`, and the only hand-kept ABI, Linux-PAM's
//! and the evdev event's. Everything else asks `rustix` (timerfd, signals, the terminal's mode,
//! ioctl opcodes) or the `libc` crate (what rustix leaves out: local time and signal dispositions; only `tzset` is declared here).
//! It also holds `interrupt`, which std lacks, for a child that must end cleanly, the one place a
//! UTC moment becomes local time, which the calendar's events need too, `authenticate`, Linux-PAM's
//! password check, which the lock screen runs itself so it can drop a result sleep made stale, and
//! the kernel's input and rfkill ABI the OSD reads keys, lock lights and radios through (ADR 0021),
//! and `WallTimer`, a wall-clock moment for a thread to wait for, like a calendar reminder.

use std::ffi::{CString, c_char, c_int, c_void};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use kanade_runtime::{MutexExt, service::Service};
use rustix::io::Errno;
use rustix::ioctl::{self, IntegerSetter, Setter, opcode};
use rustix::process::{Pid, Signal, kill_process};
use rustix::time::{
    Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec, timerfd_create,
    timerfd_settime,
};
use zeroize::{Zeroize, Zeroizing};

use crate::supervise;

unsafe extern "C" {
    // re-reads the time zone, which the libc crate does not declare
    fn tzset();
}

// USER_HZ, the clock ticks /proc counts a process's start time in
pub const USER_HZ: u64 = 100;

// <security/_pam_types.h>, as Linux-PAM has it on every target
const PAM_SUCCESS: c_int = 0;
const PAM_CONV_ERR: c_int = 19;
const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_PROMPT_ECHO_ON: c_int = 2;
const PAM_ERROR_MSG: c_int = 3;
const PAM_TEXT_INFO: c_int = 4;

#[repr(C)]
struct PamMessage {
    style: c_int,
    text: *const c_char,
}

#[repr(C)]
struct PamResponse {
    text: *mut c_char,
    code: c_int,
}

type Converse =
    extern "C" fn(c_int, *mut *const PamMessage, *mut *mut PamResponse, *mut c_void) -> c_int;

#[repr(C)]
struct PamConv {
    converse: Converse,
    data: *mut c_void,
}

// libpam, for the lock screen's password check
#[link(name = "pam")]
unsafe extern "C" {
    fn pam_start(
        service: *const c_char,
        user: *const c_char,
        conversation: *const PamConv,
        handle: *mut *mut c_void,
    ) -> c_int;
    fn pam_authenticate(handle: *mut c_void, flags: c_int) -> c_int;

    // refuses an expired or locked account too, which the password alone does not
    fn pam_acct_mgmt(handle: *mut c_void, flags: c_int) -> c_int;
    fn pam_end(handle: *mut c_void, status: c_int) -> c_int;
}

// <linux/input.h> and <linux/input-event-codes.h>, as on every 64-bit target
pub const EV_KEY: u16 = 0x01;
pub const EV_LED: u16 = 0x11;
pub const KEY_VOLUMEDOWN: u16 = 114;
pub const KEY_VOLUMEUP: u16 = 115;
pub const KEY_BRIGHTNESSDOWN: u16 = 224;
pub const KEY_BRIGHTNESSUP: u16 = 225;
pub const LED_NUML: u16 = 0;
pub const LED_CAPSL: u16 = 1;

// EVIOCSMASK and EVIOCSCLOCKID, _IOW('E', 0x93, struct input_mask) and _IOW('E', 0xa0, int)
const EVIOCSMASK: ioctl::Opcode = opcode::write::<InputMask>(b'E', 0x93);
const EVIOCSCLOCKID: ioctl::Opcode = opcode::write::<c_int>(b'E', 0xa0);

// the mask of event types is the one EV_SYN's slot holds; EV_SYN itself is never masked
const EV_TYPES: u32 = 0;

// a struct input_event: a timeval of two longs, then type, code, value
pub const INPUT_EVENT: usize = 24;

#[repr(C)]
struct InputMask {
    kind: u32,

    // in bytes
    codes_size: u32,
    codes_ptr: u64,
}

/*
 * the layouts here are 64-bit Linux's: a 32-bit target's timeval, and so its input_event, is
 * smaller
 */
#[cfg(not(target_pointer_width = "64"))]
compile_error!("clock.rs keeps the evdev ABI of 64-bit Linux");

const _: () = assert!(size_of::<InputMask>() == 16);

// an event read off an evdev device, what follows its time
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputEvent {
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

impl InputEvent {
    pub fn of(bytes: &[u8; INPUT_EVENT]) -> InputEvent {
        let [.., k0, k1, c0, c1, v0, v1, v2, v3] = *bytes;

        InputEvent {
            kind: u16::from_ne_bytes([k0, k1]),
            code: u16::from_ne_bytes([c0, c1]),
            value: i32::from_ne_bytes([v0, v1, v2, v3]),
        }
    }
}

/*
 * has the kernel give `device` only these events: of `codes`' types, each only its codes, every
 * other type none. What the device queued before, unmasked, is thrown away unread: the kernel
 * flushes a reader's queue as its events' clock changes, from the realtime one it opens with to the
 * monotonic one
 */
pub fn mask_input(device: &File, codes: &[(u16, &[u16])]) -> io::Result<()> {
    let bitmap = |set: &mut dyn Iterator<Item = u16>| {
        let mut words = Vec::new();

        for code in set {
            let word = usize::from(code / 64);

            if words.len() <= word {
                words.resize(word + 1, 0_u64);
            }

            words[word] |= 1 << (code % 64);
        }

        words
    };

    let set = |kind: u32, words: &[u64]| {
        let mask = InputMask {
            kind,
            codes_size: u32::try_from(words.len() * 8).map_err(io::Error::other)?,
            codes_ptr: words.as_ptr() as u64,
        };

        // SAFETY: EVIOCSMASK takes a `struct input_mask`, and the words it points at outlive the
        // call, which only reads them
        unsafe { ioctl::ioctl(device, Setter::<EVIOCSMASK, InputMask>::new(mask)) }
            .map_err(io::Error::from)
    };

    // the codes first: until the types are masked, every other type still comes through
    for &(kind, kind_codes) in codes {
        set(u32::from(kind), &bitmap(&mut kind_codes.iter().copied()))?;
    }

    set(EV_TYPES, &bitmap(&mut codes.iter().map(|&(kind, _)| kind)))?;

    // SAFETY: EVIOCSCLOCKID takes an `int`
    unsafe {
        ioctl::ioctl(
            device,
            Setter::<EVIOCSCLOCKID, c_int>::new(libc::CLOCK_MONOTONIC),
        )
    }
    .map_err(io::Error::from)
}

// I2C_SLAVE, <linux/i2c-dev.h>: the address the next reads and writes on the bus go to
const I2C_SLAVE: ioctl::Opcode = opcode::none(0x07, 0x03);

/*
 * an i2c-dev bus opened for reads and writes to the device at `address`, for DDC/CI (ADR 0082).
 * The caller names a bus its own discovery found; nothing here probes
 */
pub fn open_i2c(path: &std::path::Path, address: u16) -> io::Result<File> {
    let bus = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;

    // SAFETY: I2C_SLAVE takes the address as its integer argument
    unsafe {
        ioctl::ioctl(
            &bus,
            IntegerSetter::<I2C_SLAVE>::new_usize(usize::from(address)),
        )
    }
    .map_err(io::Error::from)?;

    Ok(bus)
}

/*
 * atomically swaps two existing paths: after the call `a` holds what `b` held and vice versa,
 * with no instant where either is missing. The two may be of different types (a directory and a
 * symlink, for instance). Uses `renameat2(2)` with `RENAME_EXCHANGE`; returns `Err` when the
 * kernel or filesystem does not support it, or the two paths are on different filesystems
 */
pub fn exchange(a: &std::path::Path, b: &std::path::Path) -> io::Result<()> {
    let a = CString::new(a.as_os_str().as_encoded_bytes()).map_err(io::Error::other)?;
    let b = CString::new(b.as_os_str().as_encoded_bytes()).map_err(io::Error::other)?;

    // SAFETY: both CStrings outlive the call; AT_FDCWD makes the paths relative to cwd, but they
    // are absolute in every caller. renameat2 with RENAME_EXCHANGE atomically swaps the two
    let ret = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };

    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

// <linux/rfkill.h>, a struct rfkill_event as read in its first, fixed size
pub const RFKILL_EVENT: usize = 8;
pub const RFKILL_OP_ADD: u8 = 0;
pub const RFKILL_OP_DEL: u8 = 1;
pub const RFKILL_OP_CHANGE: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RfkillEvent {
    pub index: u32,

    // the radio's type
    pub kind: u8,
    pub op: u8,

    // blocked by software, like airplane mode, or by a hardware switch
    pub soft: bool,
    pub hard: bool,
}

impl RfkillEvent {
    pub fn of(bytes: &[u8; RFKILL_EVENT]) -> RfkillEvent {
        let [i0, i1, i2, i3, kind, op, soft, hard] = *bytes;

        RfkillEvent {
            index: u32::from_ne_bytes([i0, i1, i2, i3]),
            kind,
            op,
            soft: soft != 0,
            hard: hard != 0,
        }
    }
}

// the timer the thread waits on, made before any window draws
static TIMER: OnceLock<OwnedFd> = OnceLock::new();

// the minute the timer is armed for, so a window drawing every frame of a morph arms it once
static ARMED: Mutex<Option<i64>> = Mutex::new(None);

// how the time reads, `clock` in the config
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Hours {
    // 14:05
    #[default]
    TwentyFour,

    // 2:05 PM
    Twelve,
}

/*
 * written when the minute turns, so only the windows that drew the time draw again; it holds
 * nothing, since the time follows from when a window draws
 */
pub struct WallClock;

impl Service for WallClock {
    fn new() -> Self {
        WallClock
    }

    fn listen() {}
}

// called before the windows draw; without a timer the time shows but never turns
pub fn spawn() {
    let fd = match wall_timer() {
        Ok(fd) => fd,
        Err(error) => {
            unturned(&format!("no clock timer ({error})"));
            return;
        }
    };

    let timer = TIMER.get_or_init(|| fd);

    match timer.try_clone() {
        Ok(timer) => {
            let mut timer = File::from(timer);
            supervise::spawn("clock", move || follow(&mut timer));
        }
        Err(error) => unturned(&format!("no clock timer ({error})")),
    }
}

fn wall_timer() -> io::Result<OwnedFd> {
    Ok(timerfd_create(
        TimerfdClockId::Realtime,
        TimerfdFlags::CLOEXEC,
    )?)
}

/*
 * a wall-clock moment one thread waits for, like a calendar reminder's (ADR 0043): it fires at the
 * moment set, at once after a resume that passed it, and early when the clock is set, so the
 * waiter works out again what is due. `set` and `wait` may be on different threads
 */
pub struct WallTimer(File);

impl WallTimer {
    pub fn new() -> io::Result<WallTimer> {
        wall_timer().map(|fd| WallTimer(File::from(fd)))
    }

    // fires at `at` seconds since the epoch, at once for one past; replaces the moment set before
    pub fn set(&self, at: i64) -> io::Result<()> {
        // 0 would disarm it, and any moment before now fires at once
        arm(&self.0, at.max(1))
    }

    // asleep until the moment set passes or the clock is set
    pub fn wait(&self) -> io::Result<()> {
        let mut expirations = [0; 8];

        loop {
            match (&self.0).read_exact(&mut expirations) {
                Ok(()) => return Ok(()),
                Err(error) if canceled(&error) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}

// the timer's wait was cancelled because the clock was set
fn canceled(error: &io::Error) -> bool {
    error.raw_os_error() == Some(Errno::CANCELED.raw_os_error())
}

// the time shows but never turns again, which stderr and `kanade status` say
fn unturned(problem: &str) {
    let why = format!("{problem}, the time will not turn");

    eprintln!("kanade: {why}");
    supervise::stopped("clock", why);
}

// asleep until the armed minute, or until the clock is set
fn follow(timer: &mut File) {
    let mut expirations = [0; 8];

    supervise::run("clock", || {
        loop {
            match timer.read_exact(&mut expirations) {
                Ok(()) => {}
                Err(error) if canceled(&error) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    unturned(&format!("lost the clock timer ({error})"));
                    return;
                }
            }

            *ARMED.locked() = None;
            drop(WallClock::write());
        }
    });
}

// the local time now, asking for a redraw when the minute turns
pub fn now(hours: Hours) -> String {
    match minute() {
        Some(local) => read(local.tm_hour, local.tm_min, hours),
        None => String::new(),
    }
}

// the seconds since the epoch
pub fn unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

// the local date now, asking for a redraw when the minute turns, so a new day shows
pub fn today() -> NaiveDate {
    minute().and_then(|local| date(&local)).unwrap_or_default()
}

// the local time of `seconds` since the epoch, in the time zone the clock last read
pub fn local_time(seconds: i64) -> Option<NaiveDateTime> {
    let local = local(seconds)?;
    let time = NaiveTime::from_hms_opt(
        u32::try_from(local.tm_hour).ok()?,
        u32::try_from(local.tm_min).ok()?,
        // a leap second reads as the one before it
        u32::try_from(local.tm_sec.min(59)).ok()?,
    )?;

    Some(date(&local)?.and_time(time))
}

// a time of day as `clock` reads it
pub fn time(at: NaiveTime, hours: Hours) -> String {
    use chrono::Timelike;

    // both under 60 and 24, so they fit
    read(at.hour() as c_int, at.minute() as c_int, hours)
}

// the local time now, the timer armed for the next minute and a redraw asked for then
fn minute() -> Option<libc::tm> {
    drop(WallClock::read());

    let seconds = unix_seconds();

    let mut armed = ARMED.locked();

    // a new minute reads the time zone again, so a change to it shows by the next one
    if armed.is_none_or(|minute| minute <= seconds) {
        // SAFETY: plain call
        unsafe { tzset() };
    }

    let local = local(seconds)?;
    let next = seconds - i64::from(local.tm_sec) + 60;

    if *armed != Some(next)
        && let Some(timer) = TIMER.get()
        && arm(timer, next).is_ok()
    {
        *armed = Some(next);
    }

    Some(local)
}

fn date(local: &libc::tm) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(
        local.tm_year + 1900,
        u32::try_from(local.tm_mon + 1).ok()?,
        u32::try_from(local.tm_mday).ok()?,
    )
}

// the local date and time now, like "2026-10-07 15-36-38", for a file name
pub fn stamp() -> String {
    let seconds = unix_seconds();

    // SAFETY: plain call
    unsafe { tzset() };

    match local(seconds) {
        Some(local) => format!(
            "{:04}-{:02}-{:02} {:02}-{:02}-{:02}",
            local.tm_year + 1900,
            local.tm_mon + 1,
            local.tm_mday,
            local.tm_hour,
            local.tm_min,
            local.tm_sec
        ),
        None => seconds.to_string(),
    }
}

/*
 * sends `child` SIGINT, as Ctrl+C would, so it can finish what it writes; std only kills. A
 * reaped child's pid may be another process's by now, so the caller makes sure it is not reaped
 */
pub fn interrupt(child: &Child) -> io::Result<()> {
    signal_process(child.id(), Signal::INT)
}

/*
 * sends the process `pid` SIGTERM, for a child another thread waits on and so owns: the caller makes
 * sure it is not reaped, as `interrupt` says. SIGTERM, not SIGINT: a child started without
 * `default_sigint` inherits Kanade's ignored SIGINT, which this ends all the same
 */
#[allow(dead_code)]
pub fn terminate_pid(pid: u32) -> io::Result<()> {
    signal_process(pid, Signal::TERM)
}

// sends `pid` SIGUSR1, which a terminal like kitty takes as reloading its config
pub fn user_signal(pid: u32) -> io::Result<()> {
    signal_process(pid, Signal::USR1)
}

/*
 * kills the process `pid` outright, for a child that does not end when told to and that another
 * thread waits on, so the caller makes sure it is not reaped, as `interrupt` says
 */
#[allow(dead_code)]
pub fn kill_pid(pid: u32) -> io::Result<()> {
    signal_process(pid, Signal::KILL)
}

fn signal_process(pid: u32, signal: Signal) -> io::Result<()> {
    let pid = i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .ok_or_else(|| io::Error::other("not a process id"))?;

    Ok(kill_process(pid, signal)?)
}

/*
 * this process ignores SIGINT, so Ctrl+C ends only the child it waits on, which `default_sigint`
 * gives back the default, and it can still say how the child ended (`kanade activity run`)
 */
pub fn ignore_sigint() {
    // SAFETY: plain call, setting a disposition, no handler
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
    }
}

/*
 * `command` starts with SIGINT at its default and unblocked, so `interrupt` ends it even when Kanade
 * was started with SIGINT ignored or blocked, as a job run in the background of a script is, which
 * children inherit: a blocked SIGINT is held pending, and the encoder never sees it
 */
pub fn default_sigint(command: &mut Command) -> &mut Command {
    // SAFETY: `signal` and `pthread_sigmask` are async-signal-safe, and the only calls between fork
    // and exec
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);

            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGINT);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());

            Ok(())
        })
    }
}

// the write end of the pipe `on_terminate` reads, for the handler, which may only call
// async-signal-safe functions (`write` is one)
static TERMINATION: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn terminated(signal: c_int) {
    use std::sync::atomic::Ordering;

    let fd = TERMINATION.load(Ordering::Relaxed);
    let byte = signal as u8;

    // SAFETY: `write` is async-signal-safe; a full pipe or a closed one loses a byte, which only
    // means an earlier one is still waiting. errno is put back, as the interrupted code may be
    // reading it
    unsafe {
        let errno = libc::__errno_location();
        let saved = *errno;

        libc::write(fd, (&raw const byte).cast(), 1);
        *errno = saved;
    }
}

// SIGTERM and SIGINT now write their number to the returned pipe instead of ending the process
pub fn catch_termination() -> io::Result<std::os::unix::net::UnixStream> {
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::Ordering;

    let (reader, writer) = UnixStream::pair()?;
    writer.set_nonblocking(true)?;

    // kept open for the process's life: the handler writes to it
    TERMINATION.store(writer.into_raw_fd(), Ordering::Relaxed);

    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: `terminated` is async-signal-safe
        unsafe {
            libc::signal(signal, terminated as *const () as libc::sighandler_t);
        }
    }

    Ok(reader)
}

/*
 * runs `action` on a thread when this process gets SIGTERM or SIGINT, read from a pipe so `action`
 * is no signal handler's code, then ends it as the signal would have; `LIMIT` bounds the cleanup and
 * a second signal ends it at once. this lets the shell put back a trial monitor change before exit
 */
pub fn on_terminate(action: impl FnOnce() + Send + 'static) -> io::Result<()> {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    const LIMIT: Duration = Duration::from_secs(5);

    let mut reader = catch_termination()?;

    let spawned = thread::Builder::new()
        .name(String::from("kanade-terminate"))
        .spawn(move || {
            let mut byte = [0u8; 1];
            let signal = match reader.read(&mut byte) {
                Ok(1) => c_int::from(byte[0]),
                _ => libc::SIGTERM,
            };

            // the next one is the default: the user insisting
            default_termination();

            let (done, finished) = mpsc::channel();

            if thread::Builder::new()
                .name(String::from("kanade-terminate-action"))
                .spawn(move || {
                    action();
                    let _ = done.send(());
                })
                .is_ok()
            {
                let _ = finished.recv_timeout(LIMIT);
            }

            let _ = kill_process(
                rustix::process::getpid(),
                Signal::from_named_raw(signal).unwrap_or(Signal::TERM),
            );

            // the signal ends this; if it somehow does not, so does this
            thread::sleep(Duration::from_secs(1));
            std::process::exit(128 + signal);
        });

    // nobody reads the pipe: the signals must not be swallowed
    if let Err(error) = spawned {
        default_termination();

        return Err(error);
    }

    Ok(())
}

// SIGTERM and SIGINT end the process again
fn default_termination() {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: plain call, setting a disposition, no handler
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
        }
    }
}

// The recovery child must not survive an abruptly dead parent. Installed before exec; the
// comparison closes the race where the parent died before PR_SET_PDEATHSIG was armed.
pub fn die_with_parent(command: &mut Command) {
    let parent = rustix::process::getpid();
    // SAFETY: only async-signal-safe prctl/getppid run between fork and exec.
    unsafe {
        command.pre_exec(move || {
            rustix::process::set_parent_process_death_signal(Some(Signal::KILL))?;
            if rustix::process::getppid() != Some(parent) {
                return Err(io::Error::other("recovery parent ended before child exec"));
            }
            Ok(())
        });
    }
}

// Recovery's kernel operations stay at this platform boundary; lifecycle policy is recovery.rs.
pub fn recovery_child_channel() -> io::Result<(std::os::unix::net::UnixStream, u32)> {
    let fd = rustix::io::fcntl_dupfd_cloexec(rustix::stdio::stdin(), 3)?;
    rustix::stdio::dup2_stdin(File::open("/dev/null")?)?;
    let channel = std::os::unix::net::UnixStream::from(fd);
    let peer = rustix::net::sockopt::socket_peercred(&channel)?;
    if Some(peer.pid) != rustix::process::getppid() || peer.uid != rustix::process::getuid() {
        return Err(io::Error::other(
            "private shell entry needs its recovery parent",
        ));
    }
    Ok((channel, peer.pid.as_raw_pid() as u32))
}

pub fn recovery_owner(path: &std::path::Path) -> io::Result<File> {
    use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
    // Never unlink: doing so could split ownership between two inodes. No lock state is stored.
    let fd = open(
        path,
        OFlags::CREATE | OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::RUSR | Mode::WUSR,
    )?;
    flock(&fd, FlockOperation::NonBlockingLockExclusive)
        .map_err(|error| io::Error::other(format!("recovery owner already running: {error}")))?;
    Ok(File::from(fd))
}

pub fn process_fd(pid: u32) -> io::Result<OwnedFd> {
    let pid = i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .ok_or_else(|| io::Error::other("invalid process id"))?;
    Ok(rustix::process::pidfd_open(
        pid,
        rustix::process::PidfdFlags::empty(),
    )?)
}

pub fn ipc_process(socket: &std::path::Path) -> io::Result<OwnedFd> {
    use std::os::unix::net::UnixStream;
    let stream = UnixStream::connect(socket)?;
    let peer = rustix::net::sockopt::socket_peercred(&stream)?;
    if peer.uid != rustix::process::getuid() {
        return Err(io::Error::other("Umbriel IPC belongs to another user"));
    }
    let process = process_fd(peer.pid.as_raw_pid() as u32)?;
    // Reconnect after pidfd_open so an exit/reused PID cannot bind an unrelated process. A lost
    // listener or changed peer aborts startup; afterwards the pidfd pins this process's lifetime.
    let again = UnixStream::connect(socket)?;
    if rustix::net::sockopt::socket_peercred(&again)?.pid != peer.pid {
        return Err(io::Error::other("Umbriel IPC owner changed during startup"));
    }
    Ok(process)
}

pub fn name_recovery_parent() -> io::Result<()> {
    // Name the process leader even when called from a test harness's worker thread. PR_SET_NAME
    // only changes the calling thread, whereas pgrep reads the leader's /proc/<pid>/comm.
    std::fs::write("/proc/self/comm", b"kanade-recover")
}

pub fn wait_readable(
    fds: &[std::os::fd::BorrowedFd<'_>],
    timeout: Option<std::time::Duration>,
) -> io::Result<Vec<bool>> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let deadline = timeout.map(|wait| std::time::Instant::now() + wait);
    let mut fds: Vec<_> = fds
        .iter()
        .map(|fd| PollFd::from_borrowed_fd(*fd, PollFlags::IN))
        .collect();
    loop {
        let left = deadline.map(|end| {
            Timespec::try_from(end.saturating_duration_since(std::time::Instant::now())).unwrap()
        });
        match poll(&mut fds, left.as_ref()) {
            Ok(_) => return Ok(fds.iter().map(|fd| !fd.revents().is_empty()).collect()),
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

// what PAM says to the user meanwhile, as the lock screen shows it (ADR 0065)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    // PAM_TEXT_INFO, like "Place your finger on the reader"
    Info(String),

    // PAM_ERROR_MSG
    Error(String),
}

// the longest note kept, in characters: the lock screen draws one line
const NOTE: usize = 64;

// whether `letter` is an invisible format character (Unicode Cf): zero-width, joiners, direction
// marks and the like, which could reorder or hide what a line says
fn is_format(letter: char) -> bool {
    matches!(
        letter,
        '\u{ad}'
            | '\u{600}'..='\u{605}'
            | '\u{61c}'
            | '\u{6dd}'
            | '\u{70f}'
            | '\u{890}'..='\u{891}'
            | '\u{8e2}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0001}'
            | '\u{e0020}'..='\u{e007f}'
    )
}

// a note's text as one line of printable characters, none if nothing is left
fn clean(text: &str) -> Option<String> {
    let line: String = text
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !c.is_control() && !is_format(*c))
        .collect();
    let line = line.trim();

    if line.is_empty() {
        return None;
    }

    if line.chars().count() <= NOTE {
        return Some(line.to_owned());
    }

    let cut: String = line.chars().take(NOTE - 1).collect();

    Some(format!("{}\u{2026}", cut.trim_end()))
}

// what one message of PAM's conversation gets
#[derive(Debug, PartialEq, Eq)]
enum Turn {
    // the password, the one hidden prompt of a check
    Answer,

    // shown to the user, answered with nothing
    Tell(Note),

    // nothing to show or answer
    Skip,
}

/*
 * the password answers the first hidden prompt only: not an echoed name or code, not a second
 * secret, not an unknown prompt style, and any of those fails the conversation (`PAM_CONV_ERR`).
 * `answered` records whether the password was already given
 */
fn decide(messages: &[(c_int, String)], answered: &mut bool) -> Option<Vec<Turn>> {
    let mut given = *answered;
    let mut turns = Vec::with_capacity(messages.len());

    for (style, text) in messages {
        turns.push(match *style {
            PAM_PROMPT_ECHO_OFF if !given => {
                given = true;
                Turn::Answer
            }
            PAM_TEXT_INFO => clean(text).map_or(Turn::Skip, |text| Turn::Tell(Note::Info(text))),
            PAM_ERROR_MSG => clean(text).map_or(Turn::Skip, |text| Turn::Tell(Note::Error(text))),
            // an echoed prompt, or a second hidden one
            PAM_PROMPT_ECHO_OFF | PAM_PROMPT_ECHO_ON => return None,
            _ => return None,
        });
    }

    *answered = given;

    Some(turns)
}

// what a conversation has to answer with and tell to
struct Talk<'a> {
    password: &'a CString,
    answered: bool,
    tell: &'a mut dyn FnMut(Note),
}

/*
 * whether PAM's `service` accepts `password` for `user`; blocks for as long as PAM takes, seconds
 * for a wrong one. What PAM says meanwhile goes to `tell`, on this thread. The copy it makes is
 * zeroed before it returns; the caller zeroes its own
 */
pub fn authenticate(service: &str, user: &str, password: &str, tell: &mut dyn FnMut(Note)) -> bool {
    let (Ok(service), Ok(user)) = (CString::new(service), CString::new(user)) else {
        return false;
    };
    // zeroed as it drops, a panic in PAM too
    let password = match CString::new(password) {
        Ok(password) => Zeroizing::new(password),
        Err(error) => {
            error.into_vec().zeroize();
            return false;
        }
    };

    pam(&service, &user, &password, tell)
}

// one PAM transaction answering with `password`, as `authenticate` says
fn pam(service: &CString, user: &CString, password: &CString, tell: &mut dyn FnMut(Note)) -> bool {
    let mut talk = Talk {
        password,
        answered: false,
        tell,
    };
    let conversation = PamConv {
        converse,
        data: (&raw mut talk).cast(),
    };
    let mut handle = std::ptr::null_mut();

    // SAFETY: every pointer outlives the handle, which `pam_end` lets go of before this returns
    unsafe {
        if pam_start(
            service.as_ptr(),
            user.as_ptr(),
            &raw const conversation,
            &raw mut handle,
        ) != PAM_SUCCESS
        {
            return false;
        }

        let mut status = pam_authenticate(handle, 0);
        if status == PAM_SUCCESS {
            status = pam_acct_mgmt(handle, 0);
        }

        pam_end(handle, status);
        status == PAM_SUCCESS
    }
}

// answers the first hidden prompt of the check with the password, shows PAM's notes, fails the rest
extern "C" fn converse(
    count: c_int,
    messages: *mut *const PamMessage,
    responses: *mut *mut PamResponse,
    data: *mut c_void,
) -> c_int {
    if data.is_null() || responses.is_null() || messages.is_null() || !(1..=32).contains(&count) {
        return PAM_CONV_ERR;
    }

    let count = count as usize;

    // SAFETY: `data` is the `Talk` `pam` made, which outlives the transaction and is used by this
    // thread alone
    let talk = unsafe { &mut *data.cast::<Talk<'_>>() };

    // SAFETY: Linux-PAM hands `count` messages, an array of pointers, each to a style and a text
    let mut texts = Vec::with_capacity(count);
    for index in 0..count {
        let ptr = unsafe { *messages.add(index) };
        if ptr.is_null() {
            return PAM_CONV_ERR;
        }

        let message = unsafe { &*ptr };
        let text = if message.text.is_null() {
            String::new()
        } else {
            unsafe { std::ffi::CStr::from_ptr(message.text) }
                .to_string_lossy()
                .into_owned()
        };

        texts.push((message.style, text));
    }

    // all decided before anything is allocated, so a refusal leaves nothing for PAM to free
    let Some(turns) = decide(&texts, &mut talk.answered) else {
        return PAM_CONV_ERR;
    };

    // SAFETY: Linux-PAM takes the answers, an array it frees, each text with it
    unsafe {
        let answers = libc::calloc(count, size_of::<PamResponse>()).cast::<PamResponse>();
        if answers.is_null() {
            return PAM_CONV_ERR;
        }

        for (index, turn) in turns.into_iter().enumerate() {
            match turn {
                Turn::Answer => {
                    let text = libc::strdup(talk.password.as_ptr());

                    if text.is_null() {
                        for done in 0..index {
                            libc::free((*answers.add(done)).text.cast());
                        }
                        libc::free(answers.cast());

                        return PAM_CONV_ERR;
                    }

                    (*answers.add(index)).text = text;
                }
                Turn::Tell(note) => (talk.tell)(note),
                Turn::Skip => {}
            }
        }

        *responses = answers;
    }

    PAM_SUCCESS
}

fn local(seconds: i64) -> Option<libc::tm> {
    // SAFETY: `tm` is plain integers and a zone pointer, which zero makes null
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };

    // SAFETY: both pointers are to live locals; tm_zone is never read
    let done = unsafe { libc::localtime_r(&raw const seconds, &raw mut tm) };

    (!done.is_null()).then_some(tm)
}

// once, at `at` seconds since the epoch; cancelled if the clock is set
fn arm(timer: impl AsFd, at: i64) -> io::Result<()> {
    let when = Itimerspec {
        it_interval: Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value: Timespec {
            tv_sec: at,
            tv_nsec: 0,
        },
    };

    timerfd_settime(
        timer,
        TimerfdTimerFlags::ABSTIME | TimerfdTimerFlags::CANCEL_ON_SET,
        &when,
    )?;

    Ok(())
}

fn read(hour: c_int, minute: c_int, hours: Hours) -> String {
    match hours {
        Hours::TwentyFour => format!("{hour:02}:{minute:02}"),
        Hours::Twelve => {
            let half = if hour < 12 { "AM" } else { "PM" };
            let hour = (hour + 11) % 12 + 1;

            format!("{hour}:{minute:02} {half}")
        }
    }
}

const SOFTWARE_VK_ICDS: &str = "*lvp*,*lavapipe*,*llvmpipe*,*swrast*,*swiftshader*";
const HYBRID_NVIDIA_VK_ICDS: &str = "*nvidia*,*lvp*,*lavapipe*,*llvmpipe*,*swrast*,*swiftshader*";

/// Excludes software Vulkan ICDs (and the secondary NVIDIA ICD on hybrid Intel/AMD-primary systems)
/// unless the caller already configured Vulkan loader driver selection.
pub fn disable_unused_vulkan_icds() {
    if [
        "VK_DRIVER_FILES",
        "VK_ICD_FILENAMES",
        "VK_LOADER_DRIVERS_SELECT",
        "VK_LOADER_DRIVERS_DISABLE",
    ]
    .iter()
    .any(|var| std::env::var_os(var).is_some())
    {
        return;
    }

    let devices = drm_devices();
    let value = select_disabled_vulkan_drivers(&devices);

    // SAFETY: called single-threaded from main() before limit_allocator() spawns any threads.
    unsafe { std::env::set_var("VK_LOADER_DRIVERS_DISABLE", value) };
}

fn select_disabled_vulkan_drivers(devices: &[(u32, Option<u8>)]) -> &'static str {
    let has_igpu_boot = devices
        .iter()
        .any(|&(vendor, boot_vga)| (vendor == 0x8086 || vendor == 0x1002) && boot_vga == Some(1));
    let has_secondary_nvidia = devices
        .iter()
        .any(|&(vendor, boot_vga)| vendor == 0x10de && boot_vga != Some(1));

    if has_igpu_boot && has_secondary_nvidia {
        HYBRID_NVIDIA_VK_ICDS
    } else {
        SOFTWARE_VK_ICDS
    }
}

fn drm_devices() -> Vec<(u32, Option<u8>)> {
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return Vec::new();
    };

    entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_name().to_str().is_some_and(|name| {
                name.strip_prefix("card").is_some_and(|rest| {
                    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
                })
            })
        })
        .filter_map(|entry| {
            let device = entry.path().join("device");
            let vendor_raw = std::fs::read_to_string(device.join("vendor")).ok()?;
            let vendor_trimmed = vendor_raw.trim();
            let vendor_hex = vendor_trimmed
                .strip_prefix("0x")
                .or_else(|| vendor_trimmed.strip_prefix("0X"))?;
            let vendor = u32::from_str_radix(vendor_hex, 16).ok()?;
            let boot_vga = std::fs::read_to_string(device.join("boot_vga"))
                .ok()
                .and_then(|value| value.trim().parse::<u8>().ok());
            Some((vendor, boot_vga))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // a Caps Lock press as a 64-bit kernel writes it: a timeval of two longs, type, code, value
    #[test]
    fn an_input_event_reads_past_its_time() {
        let mut bytes = [0xaa; INPUT_EVENT];
        bytes[16..18].copy_from_slice(&EV_KEY.to_ne_bytes());
        bytes[18..20].copy_from_slice(&58_u16.to_ne_bytes());
        bytes[20..].copy_from_slice(&1_i32.to_ne_bytes());

        assert_eq!(
            InputEvent::of(&bytes),
            InputEvent {
                kind: EV_KEY,
                code: 58,
                value: 1
            }
        );
    }

    fn said(styles: &[c_int]) -> Vec<(c_int, String)> {
        styles
            .iter()
            .map(|&style| (style, String::from("a message")))
            .collect()
    }

    // the password goes to one hidden prompt of a check, and never to any other
    #[test]
    fn the_password_answers_only_the_first_hidden_prompt() {
        let mut answered = false;
        let turns = decide(&said(&[PAM_TEXT_INFO, PAM_PROMPT_ECHO_OFF]), &mut answered).unwrap();

        assert_eq!(
            turns.iter().filter(|turn| **turn == Turn::Answer).count(),
            1
        );
        assert!(answered);

        // a second hidden prompt, in this conversation or a later one, is a code or a PIN
        assert_eq!(decide(&said(&[PAM_PROMPT_ECHO_OFF]), &mut answered), None);
        assert_eq!(
            decide(
                &said(&[PAM_PROMPT_ECHO_OFF, PAM_PROMPT_ECHO_OFF]),
                &mut false
            ),
            None
        );

        // an echoed prompt asks for a name or a code; styles unknown are not guessed at
        assert_eq!(decide(&said(&[PAM_PROMPT_ECHO_ON]), &mut false), None);
        assert_eq!(decide(&said(&[5]), &mut false), None);

        // notes alone give the password to nobody
        let mut answered = false;
        let turns = decide(&said(&[PAM_TEXT_INFO, PAM_ERROR_MSG]), &mut answered).unwrap();
        assert!(!answered);
        assert!(turns.iter().all(|turn| matches!(turn, Turn::Tell(_))));
    }

    #[test]
    fn a_note_is_one_short_printable_line() {
        assert_eq!(
            clean("  Place your\tfinger \n"),
            Some(String::from("Place your finger"))
        );
        assert_eq!(clean("a\u{1b}[31mb"), Some(String::from("a[31mb")));
        assert_eq!(clean(" \n\t "), None);

        let line = clean(&"x".repeat(200)).unwrap();
        assert_eq!(line.chars().count(), NOTE);
        assert!(line.ends_with('\u{2026}'));
    }

    #[test]
    fn a_note_strips_unicode_format_characters() {
        assert_eq!(
            clean("Place\u{200b} your\u{202e} finger\u{feff}"),
            Some(String::from("Place your finger"))
        );
        assert_eq!(clean("\u{200b}\u{202e}\u{feff}"), None);
    }

    // radio 3, Bluetooth, soft-blocked
    #[test]
    fn an_rfkill_event_reads_as_the_kernel_writes_it() {
        let mut bytes = [0; RFKILL_EVENT];
        bytes[..4].copy_from_slice(&3_u32.to_ne_bytes());
        bytes[4..].copy_from_slice(&[2, RFKILL_OP_CHANGE, 1, 0]);

        assert_eq!(
            RfkillEvent::of(&bytes),
            RfkillEvent {
                index: 3,
                kind: 2,
                op: RFKILL_OP_CHANGE,
                soft: true,
                hard: false
            }
        );
    }

    #[test]
    fn an_interrupted_child_ends_by_sigint() {
        use std::os::unix::process::ExitStatusExt;

        let mut child = default_sigint(Command::new("sleep").arg("30"))
            .spawn()
            .expect("sleep runs");

        interrupt(&child).expect("signalled");

        assert_eq!(child.wait().expect("reaped").signal(), Some(libc::SIGINT));
    }

    #[test]
    fn sigterm_is_read_from_the_pipe_not_taken_as_death() {
        let mut reader = catch_termination().expect("handlers installed");

        terminate_pid(std::process::id()).expect("signalled");

        let mut byte = [0u8; 1];

        reader.read_exact(&mut byte).expect("the handler wrote");
        assert_eq!(c_int::from(byte[0]), libc::SIGTERM);

        // SAFETY: plain call, setting a disposition, no handler
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            libc::signal(libc::SIGINT, libc::SIG_DFL);
        }
    }

    #[test]
    fn twenty_four_hours_pad_both() {
        assert_eq!(read(0, 0, Hours::TwentyFour), "00:00");
        assert_eq!(read(9, 5, Hours::TwentyFour), "09:05");
        assert_eq!(read(23, 59, Hours::TwentyFour), "23:59");
    }

    #[test]
    fn twelve_hours_go_from_twelve_to_eleven() {
        assert_eq!(read(0, 0, Hours::Twelve), "12:00 AM");
        assert_eq!(read(9, 5, Hours::Twelve), "9:05 AM");
        assert_eq!(read(12, 30, Hours::Twelve), "12:30 PM");
        assert_eq!(read(23, 59, Hours::Twelve), "11:59 PM");
    }

    // the zone is the process's, so this checks only what holds in every zone
    #[test]
    fn local_time_is_a_whole_minute_offset_from_utc() {
        let seconds = 1_700_000_000;
        let tm = local(seconds).expect("libc reads local time");

        assert_eq!(i64::from(tm.tm_sec), seconds % 60);
        assert_eq!(tm.tm_gmtoff % 60, 0);
        assert!((0..24).contains(&tm.tm_hour));
    }

    // the zone is the process's, so this checks the date and time against libc's own fields
    #[test]
    fn a_moment_reads_as_its_local_date_and_time() {
        use chrono::Timelike;

        let seconds = 1_700_000_000;
        let tm = local(seconds).expect("libc reads local time");
        let at = local_time(seconds).expect("a local time");

        assert_eq!(Some(at.date()), date(&tm));
        assert_eq!(
            (at.hour(), at.minute(), at.second()),
            (tm.tm_hour as u32, tm.tm_min as u32, 20)
        );
        assert_eq!(
            time(NaiveTime::from_hms_opt(14, 5, 0).unwrap(), Hours::Twelve),
            "2:05 PM"
        );
    }

    #[test]
    fn a_stamp_is_a_date_and_a_time() {
        let stamp = stamp();
        let shape: String = stamp
            .chars()
            .map(|char| if char.is_ascii_digit() { '0' } else { char })
            .collect();

        assert_eq!(shape, "0000-00-00 00-00-00", "{stamp}");
    }

    #[test]
    fn an_armed_timer_fires_at_its_minute() {
        let mut timer = File::from(wall_timer().unwrap());

        // a moment already past fires at once
        let past = unix_seconds() - 1;

        arm(&timer, past).unwrap();

        let mut expirations = [0; 8];
        timer.read_exact(&mut expirations).unwrap();
        assert_eq!(u64::from_ne_bytes(expirations), 1);
    }

    #[test]
    fn converse_rejects_null_pointers_and_out_of_range_counts() {
        let password = CString::new("secret").unwrap();
        let mut tell = |_: Note| {};
        let mut talk = Talk {
            password: &password,
            answered: false,
            tell: &mut tell,
        };
        let prompt = CString::new("Password: ").unwrap();
        let message = PamMessage {
            style: PAM_PROMPT_ECHO_OFF,
            text: prompt.as_ptr(),
        };
        let mut msg_ptr: *const PamMessage = &raw const message;
        let mut response: *mut PamResponse = std::ptr::null_mut();
        let data = (&raw mut talk).cast::<c_void>();

        assert_eq!(
            converse(1, &raw mut msg_ptr, &raw mut response, std::ptr::null_mut()),
            PAM_CONV_ERR
        );
        assert_eq!(
            converse(1, &raw mut msg_ptr, std::ptr::null_mut(), data),
            PAM_CONV_ERR
        );
        assert_eq!(
            converse(1, std::ptr::null_mut(), &raw mut response, data),
            PAM_CONV_ERR
        );
        assert_eq!(
            converse(0, &raw mut msg_ptr, &raw mut response, data),
            PAM_CONV_ERR
        );
        assert_eq!(
            converse(-1, &raw mut msg_ptr, &raw mut response, data),
            PAM_CONV_ERR
        );
        assert_eq!(
            converse(33, &raw mut msg_ptr, &raw mut response, data),
            PAM_CONV_ERR
        );

        let mut null_msg: *const PamMessage = std::ptr::null();
        assert_eq!(
            converse(1, &raw mut null_msg, &raw mut response, data),
            PAM_CONV_ERR
        );
        assert!(response.is_null());
    }

    #[test]
    fn vulkan_icd_filter_excludes_nvidia_only_on_hybrid_igpu_primary_systems() {
        assert_eq!(
            select_disabled_vulkan_drivers(&[(0x8086, Some(1)), (0x10de, Some(0))]),
            HYBRID_NVIDIA_VK_ICDS
        );
        assert_eq!(
            select_disabled_vulkan_drivers(&[(0x1002, Some(1)), (0x10de, None)]),
            HYBRID_NVIDIA_VK_ICDS
        );
        assert_eq!(
            select_disabled_vulkan_drivers(&[(0x10de, Some(0))]),
            SOFTWARE_VK_ICDS
        );
        assert_eq!(
            select_disabled_vulkan_drivers(&[(0x10de, Some(1))]),
            SOFTWARE_VK_ICDS
        );
        assert_eq!(
            select_disabled_vulkan_drivers(&[(0x10de, Some(1)), (0x8086, Some(0))]),
            SOFTWARE_VK_ICDS
        );
        assert_eq!(
            select_disabled_vulkan_drivers(&[(0x8086, Some(1))]),
            SOFTWARE_VK_ICDS
        );
        assert_eq!(select_disabled_vulkan_drivers(&[]), SOFTWARE_VK_ICDS);
    }
}
