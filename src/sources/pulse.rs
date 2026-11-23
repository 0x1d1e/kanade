//! The default speaker's and microphone's volume and mute (ADR 0027 step 1), from the sound server
//! over libpulse, which PipeWire also speaks. Event-driven: the sound server announces every
//! volume change. `audio`'s Mixer has every device and stream; this is the one level each the
//! sliders and the OSD need, kept when `wpctl` is missing (ADR 0011).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Mutex;
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

use kanade_runtime::MutexExt;
use kanade_runtime::service::Service;
use kanade_runtime::worker::{self, Key};
use libpulse_binding::callbacks::ListResult;
use libpulse_binding::context::subscribe::InterestMaskSet;
use libpulse_binding::context::{Context, FlagSet, State};
use libpulse_binding::mainloop::standard::{IterateResult, Mainloop};
use libpulse_binding::operation::{self, Operation};
use libpulse_binding::volume::{ChannelVolumes, Volume};

use super::wake::Message;

#[derive(Default)]
pub struct Audio {
    // 0 to 100, for the default output
    volume: u8,

    muted: bool,

    // 0 to 100, for the default microphone
    microphone_volume: u8,

    microphone_muted: bool,
}

impl Service for Audio {
    fn new() -> Self {
        let mut audio = Self::default();

        audio.update();

        audio
    }

    fn update(&mut self) -> bool {
        match Connection::open() {
            Some(mut connection) => self.update_from(&mut connection),
            None => self.apply(Level::default(), Level::default()),
        }
    }

    const LISTENS: bool = true;

    // the sound server also announces changes to devices nothing shows
    fn listen() {
        watch(|connection| {
            let mut audio = Self::write();

            if !audio.update_from(connection) {
                audio.quiet();
            }
        });
    }
}

impl Audio {
    fn update_from(&mut self, connection: &mut Connection) -> bool {
        let output = read_on(connection, Device::Output);
        let input = read_on(connection, Device::Input);
        self.apply(output, input)
    }

    fn apply(&mut self, output: Level, input: Level) -> bool {
        let before = (
            self.volume,
            self.muted,
            self.microphone_volume,
            self.microphone_muted,
        );

        self.volume = output.volume;
        self.muted = output.muted;

        self.microphone_volume = input.volume;
        self.microphone_muted = input.muted;

        (
            self.volume,
            self.muted,
            self.microphone_volume,
            self.microphone_muted,
        ) != before
    }
}

impl Audio {
    pub fn volume(&self) -> u8 {
        self.volume
    }

    pub fn muted(&self) -> bool {
        self.muted
    }

    pub fn microphone_volume(&self) -> u8 {
        self.microphone_volume
    }

    pub fn microphone_muted(&self) -> bool {
        self.microphone_muted
    }

    // anything above 100 is treated as 100
    pub fn set_volume(volume: u8) {
        worker::run_latest(SPEAKER, move || set(Device::Output, volume.min(100)));
    }

    pub fn step_volume(up: bool, step: u8) -> u8 {
        let current = Audio::read().volume;
        let want = if up {
            current.saturating_add(step).min(100)
        } else {
            current.saturating_sub(step)
        };
        Self::set_volume(want);
        want
    }

    pub fn set_muted(muted: bool) {
        worker::run(move || set_muted(Device::Output, muted));
    }

    pub fn toggle_muted() {
        worker::run(|| toggle(Device::Output));
    }

    pub fn toggle_mute() {
        Self::toggle_muted();
    }

    // anything above 100 is treated as 100
    pub fn set_microphone_volume(volume: u8) {
        worker::run_latest(MICROPHONE, move || set(Device::Input, volume.min(100)));
    }

    pub fn set_microphone_muted(muted: bool) {
        worker::run(move || set_muted(Device::Input, muted));
    }

    pub fn toggle_microphone_muted() {
        worker::run(|| toggle(Device::Input));
    }

    pub fn toggle_microphone_mute() {
        Self::toggle_microphone_muted();
    }

    pub fn status_query() -> (u8, bool, u8, bool) {
        let audio = Audio::read();
        (
            audio.volume,
            audio.muted,
            audio.microphone_volume,
            audio.microphone_muted,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchAction {
    Toggle,
    On,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    Up(Option<u8>),
    Down(Option<u8>),
    Set(u8),
    Mute(Option<SwitchAction>),
    MicMute(Option<SwitchAction>),
    Status,
}

impl Request {
    pub fn parse(arguments: &[&str]) -> Option<Request> {
        match arguments {
            ["up"] => Some(Request::Up(None)),
            ["up", step] => step.parse().ok().map(|s| Request::Up(Some(s))),
            ["down"] => Some(Request::Down(None)),
            ["down", step] => step.parse().ok().map(|s| Request::Down(Some(s))),
            ["set", percent] => percent.parse().ok().filter(|&p| p <= 100).map(Request::Set),
            ["mute"] => Some(Request::Mute(None)),
            ["mute", "toggle"] => Some(Request::Mute(Some(SwitchAction::Toggle))),
            ["mute", "on"] => Some(Request::Mute(Some(SwitchAction::On))),
            ["mute", "off"] => Some(Request::Mute(Some(SwitchAction::Off))),
            ["mic-mute"] => Some(Request::MicMute(None)),
            ["mic-mute", "toggle"] => Some(Request::MicMute(Some(SwitchAction::Toggle))),
            ["mic-mute", "on"] => Some(Request::MicMute(Some(SwitchAction::On))),
            ["mic-mute", "off"] => Some(Request::MicMute(Some(SwitchAction::Off))),
            ["status"] => Some(Request::Status),
            _ => None,
        }
    }
}

pub fn request(request: Request) -> Result<String, String> {
    match request {
        Request::Status => {
            let (vol, muted, mic_vol, mic_muted) = Audio::status_query();
            let mute_str = if muted { "muted" } else { "unmuted" };
            let mic_mute_str = if mic_muted { "muted" } else { "unmuted" };
            Ok(format!(
                "speaker: {vol}% [{mute_str}]\nmicrophone: {mic_vol}% [{mic_mute_str}]"
            ))
        }
        Request::Up(step) => {
            let step = step.unwrap_or(5);
            let want = Audio::step_volume(true, step);
            let _ = crate::sources::osd::ask_volume();
            Ok(format!("{want}%"))
        }
        Request::Down(step) => {
            let step = step.unwrap_or(5);
            let want = Audio::step_volume(false, step);
            let _ = crate::sources::osd::ask_volume();
            Ok(format!("{want}%"))
        }
        Request::Set(percent) => {
            Audio::set_volume(percent);
            let _ = crate::sources::osd::ask_volume();
            Ok(format!("{percent}%"))
        }
        Request::Mute(action) => {
            let current = Audio::read().muted();
            let new_state = match action {
                None | Some(SwitchAction::Toggle) => !current,
                Some(SwitchAction::On) => true,
                Some(SwitchAction::Off) => false,
            };
            Audio::set_muted(new_state);
            let _ = crate::sources::osd::ask_volume();
            Ok(String::from(if new_state { "muted" } else { "unmuted" }))
        }
        Request::MicMute(action) => {
            let current = Audio::read().microphone_muted();
            let new_state = match action {
                None | Some(SwitchAction::Toggle) => !current,
                Some(SwitchAction::On) => true,
                Some(SwitchAction::Off) => false,
            };
            Audio::set_microphone_muted(new_state);
            Ok(String::from(if new_state { "muted" } else { "unmuted" }))
        }
    }
}

const SPEAKER: Key = Key("pulse-speaker");
const MICROPHONE: Key = Key("pulse-microphone");

fn toggle(device: Device) {
    let level = read(device);

    set_muted(device, !level.muted);
}
#[derive(Clone, Copy)]
enum Device {
    // speakers or headphones
    Output,

    // the microphone
    Input,
}

impl Device {
    // pulse resolves these to whatever device is the default right now
    fn name(self) -> &'static str {
        match self {
            Device::Output => "@DEFAULT_SINK@",
            Device::Input => "@DEFAULT_SOURCE@",
        }
    }
}

#[derive(Default, Clone, Copy)]
struct Level {
    // 0 to 100
    volume: u8,

    muted: bool,
}

// what pulse reports for a default device, before converting to percent
#[derive(Clone, Copy)]
struct Levels {
    volumes: ChannelVolumes,
    muted: bool,
}

// how long to wait before trying the sound server again while it is down
const RETRY: Duration = Duration::from_secs(5);

thread_local! {
    // pulse objects can't move between threads, so each thread opens its own
    static CONNECTION: RefCell<Option<Connection>> = const { RefCell::new(None) };
}

/*
 * runs work on this thread's connection, opened again when the sound server
 * went away, like when it restarts; with no sound server work gets the default
 */
fn with_connection<T: Default>(work: impl FnOnce(&mut Connection) -> T) -> T {
    CONNECTION.with_borrow_mut(|slot| {
        let alive = slot.as_ref().is_some_and(Connection::ready);

        if !alive {
            *slot = Connection::open();
        }

        let Some(connection) = slot else {
            return T::default();
        };

        work(connection)
    })
}

fn read(device: Device) -> Level {
    with_connection(|connection| read_on(connection, device))
}

fn read_on(connection: &mut Connection, device: Device) -> Level {
    let Some(levels) = connection.levels(device) else {
        return Level::default();
    };

    Level {
        volume: percent(levels.volumes.avg()),
        muted: levels.muted,
    }
}

fn set(device: Device, volume: u8) {
    with_connection(|connection| {
        let Some(levels) = connection.levels(device) else {
            return;
        };

        // every channel gets the same level, like a single volume slider does
        let mut volumes = levels.volumes;
        let channels = volumes.len();

        volumes.set(channels, level(volume));

        let mut introspect = connection.context.introspect();

        let operation = match device {
            Device::Output => introspect.set_sink_volume_by_name(device.name(), &volumes, None),
            Device::Input => introspect.set_source_volume_by_name(device.name(), &volumes, None),
        };

        connection.wait(operation);
    });
}

fn set_muted(device: Device, muted: bool) {
    with_connection(|connection| {
        let mut introspect = connection.context.introspect();

        let operation = match device {
            Device::Output => introspect.set_sink_mute_by_name(device.name(), muted, None),
            Device::Input => introspect.set_source_mute_by_name(device.name(), muted, None),
        };

        connection.wait(operation);
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ServerStatus {
    Down,
    Up,
}

struct Subscriber {
    id: u64,
    send: Sender<Message>,
}

struct Subscribers {
    status: ServerStatus,
    next_id: u64,
    list: Vec<Subscriber>,
}

impl Subscribers {
    const fn new() -> Self {
        Self {
            status: ServerStatus::Down,
            next_id: 1,
            list: Vec::new(),
        }
    }

    fn subscribe(&mut self, send: Sender<Message>) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);

        if self.status == ServerStatus::Up {
            let _ = send.send(Message::Up);
        }

        self.list.push(Subscriber { id, send });
        id
    }

    fn unsubscribe(&mut self, id: u64) {
        self.list.retain(|subscriber| subscriber.id != id);
    }

    fn up(&mut self) {
        if self.status != ServerStatus::Up {
            self.status = ServerStatus::Up;
            for subscriber in &self.list {
                let _ = subscriber.send.send(Message::Up);
            }
        }
    }

    fn down(&mut self) {
        if self.status == ServerStatus::Up {
            self.status = ServerStatus::Down;
            for subscriber in &self.list {
                let _ = subscriber.send.send(Message::Down);
            }
        }
    }

    fn announced(&self) {
        for subscriber in &self.list {
            let _ = subscriber.send.send(Message::Announced);
        }
    }
}

static SUBSCRIBERS: Mutex<Subscribers> = Mutex::new(Subscribers::new());

/// Unsubscribes a PulseAudio wake listener on drop.
pub(super) struct Subscription {
    id: u64,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        SUBSCRIBERS.locked().unsubscribe(self.id);
    }
}

/// Subscribes `send` to PulseAudio server connection and device-change announcements.
pub(super) fn subscribe(send: Sender<Message>) -> Subscription {
    let id = SUBSCRIBERS.locked().subscribe(send);
    Subscription { id }
}

struct UpGuard;

impl UpGuard {
    fn enter() -> Self {
        SUBSCRIBERS.locked().up();
        Self
    }
}

impl Drop for UpGuard {
    fn drop(&mut self) {
        SUBSCRIBERS.locked().down();
    }
}

/*
 * calls changed after every change to an output, an input or the
 * default choice, and never returns; it passes its own connection
 * so changed reads on it without opening a second TLS connection
 */
fn watch(mut changed: impl FnMut(&mut Connection)) {
    loop {
        if let Some(connection) = Connection::open() {
            follow(connection, &mut changed);
        }

        // the sound server is down or restarting, so it is tried again after a pause
        thread::sleep(RETRY);
    }
}

// returns once the connection breaks
fn follow(mut connection: Connection, changed: &mut impl FnMut(&mut Connection)) {
    let dirty = Rc::new(Cell::new(false));
    let marked = Rc::clone(&dirty);

    /*
     * pulse can't answer questions from inside its own callback,
     * so the callback only marks the change and the loop reacts
     */
    connection
        .context
        .set_subscribe_callback(Some(Box::new(move |_, _, _| marked.set(true))));

    let interests = InterestMaskSet::SINK | InterestMaskSet::SOURCE | InterestMaskSet::SERVER;

    connection.context.subscribe(interests, |_| {});

    // a new connection may come after a restart that changed the levels
    changed(&mut connection);
    let _up = UpGuard::enter();

    while connection.iterate() {
        while dirty.replace(false) {
            changed(&mut connection);
            SUBSCRIBERS.locked().announced();
        }
    }
}

struct Connection {
    // Drop `context` before `mainloop`: libpulse's `pa_context_unref` calls into `pa_mainloop_api`.
    context: Context,
    mainloop: Mainloop,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.context.set_subscribe_callback(None);
        if matches!(
            self.context.get_state(),
            State::Connecting | State::Authorizing | State::SettingName | State::Ready
        ) {
            self.context.disconnect();
        }
    }
}

impl Connection {
    // none when the sound server can't be reached
    fn open() -> Option<Self> {
        let mainloop = Mainloop::new()?;

        let mut context = Context::new(&mainloop, "kanade")?;

        context.connect(None, FlagSet::NOFLAGS, None).ok()?;

        let mut connection = Self { context, mainloop };

        loop {
            if !connection.iterate() {
                return None;
            }

            match connection.context.get_state() {
                State::Ready => return Some(connection),
                State::Failed | State::Terminated => return None,
                _ => {}
            }
        }
    }

    // none when there is no such device at all
    fn levels(&mut self, device: Device) -> Option<Levels> {
        let found = Rc::new(Cell::new(None));
        let slot = Rc::clone(&found);

        let introspect = self.context.introspect();

        // outputs and inputs come back as different types, so each gets its own callback
        match device {
            Device::Output => {
                let operation = introspect.get_sink_info_by_name(device.name(), move |result| {
                    let ListResult::Item(sink) = result else {
                        return;
                    };

                    slot.set(Some(Levels {
                        volumes: sink.volume,
                        muted: sink.mute,
                    }));
                });

                self.wait(operation);
            }

            Device::Input => {
                let operation = introspect.get_source_info_by_name(device.name(), move |result| {
                    let ListResult::Item(source) = result else {
                        return;
                    };

                    slot.set(Some(Levels {
                        volumes: source.volume,
                        muted: source.mute,
                    }));
                });

                self.wait(operation);
            }
        }

        found.take()
    }

    // blocks until pulse has answered
    fn wait<F: ?Sized>(&mut self, operation: Operation<F>) {
        while operation.get_state() == operation::State::Running {
            if !self.iterate() {
                return;
            }
        }
    }

    fn ready(&self) -> bool {
        self.context.get_state() == State::Ready
    }

    // false once the connection to the sound server is broken
    fn iterate(&mut self) -> bool {
        let result = self.mainloop.iterate(true);

        matches!(result, IterateResult::Success(_))
    }
}

// pulse counts volume with 100% at Volume::NORMAL
fn percent(volume: Volume) -> u8 {
    let level = u64::from(volume.0);
    let normal = u64::from(Volume::NORMAL.0);

    let rounded = (level * 100 + normal / 2) / normal;

    rounded.min(100) as u8
}

fn level(percent: u8) -> Volume {
    let normal = Volume::NORMAL.0;

    Volume(u32::from(percent) * normal / 100)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn subscribers_track_up_announced_down_and_unsubscribe() {
        let mut subscribers = Subscribers::new();
        let (tx1, rx1) = mpsc::channel();
        let id1 = subscribers.subscribe(tx1);
        assert!(rx1.try_recv().is_err());

        subscribers.up();
        assert!(matches!(rx1.try_recv(), Ok(Message::Up)));

        // Late subscriber receives Up immediately when already Up.
        let (tx2, rx2) = mpsc::channel();
        let id2 = subscribers.subscribe(tx2);
        assert!(matches!(rx2.try_recv(), Ok(Message::Up)));

        subscribers.announced();
        assert!(matches!(rx1.try_recv(), Ok(Message::Announced)));
        assert!(matches!(rx2.try_recv(), Ok(Message::Announced)));

        subscribers.unsubscribe(id2);
        subscribers.down();
        assert!(matches!(rx1.try_recv(), Ok(Message::Down)));
        assert!(rx2.try_recv().is_err());

        subscribers.unsubscribe(id1);
    }

    #[test]
    fn connection_drop_orders_context_before_mainloop() {
        let mainloop = Mainloop::new().expect("mainloop");
        let mut context = Context::new(&mainloop, "kanade-test").expect("context");
        context.set_subscribe_callback(Some(Box::new(|_, _, _| {})));
        drop(Connection { context, mainloop });
    }
}
