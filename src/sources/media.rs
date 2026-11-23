//! The Media Activity: one Persistent Activity for the active MPRIS player, Media
//! Priority, so it never interrupts.
//!
//! Follows MPRIS signals rather than polling, which would wake Kanade every second to learn
//! nothing: a player announces every change the island shows, only the position
//! goes unannounced. So nothing here runs until a player changes, or a pause runs out.
//!
//! While the Media Surface is open it also feeds its `Playback`: every player, the one it shows,
//! and that one's position, asked once a second. Its controls come back here as
//! `Control`s, so the bus is only ever called from this thread.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use zbus::{MatchRule, message::Type};

use super::lyrics;
use super::palette::Palette;
use crate::bus::{Argument, Bus, SignalEvent, SignalGuard, Value};
use kanade_runtime::service::Service;
use kanade_runtime::{Color, MutexExt};

use super::playback::{self, Deck, Keys, Playback, Remote, Timeline, Tint};
use crate::config;
use crate::island::activity::{
    Activity, Detail, Id, Interrupt, Kind, Lifetime, Priority, Scope, Track,
};
use crate::island::fade::Dissolve;
use crate::island::presentation::Surface;
use crate::island::service::{IslandService, Timings};
use crate::later::Later;
use crate::look::LyricsSource;
use crate::supervise;

// how long a paused player keeps its Activity, so a pause to answer the door does not empty the island
const PAUSED: Duration = Duration::from_secs(30);

const PATH: &str = "/org/mpris/MediaPlayer2";

const PLAYER: &str = "org.mpris.MediaPlayer2.Player";

// where a player keeps its own name, like "Spotify"
const ROOT: &str = "org.mpris.MediaPlayer2";

// every player owns a bus name starting with this
const PREFIX: &str = "org.mpris.MediaPlayer2.";

// not a player, it mirrors the active one, so it would show that player twice
const PROXY: &str = "org.mpris.MediaPlayer2.playerctld";

const DBUS: &str = "org.freedesktop.DBus";

const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

// the shown player's position is asked this often at least while the Surface is open
const POLL: Duration = Duration::from_secs(1);

/*
 * a tick asks just after the shown second should change, so the player has moved past it too, and
 * never sooner than this after the last, so a player that lags behind is not asked in a burst
 */
const PAST: Duration = Duration::from_millis(20);
const GAP: Duration = Duration::from_millis(200);

// colors read from the artwork, enough for its most vivid to be among them
const COLORS: usize = 8;

// set by the Media Surface when it draws, cleared here once it closed
static WATCHED: AtomicBool = AtomicBool::new(false);

/*
 * where the Surface's watch and controls, and the bus watches, reach the follower, once it runs.
 * Made once, so a follower run again after its setup panicked goes on with them: the Surface still
 * reaches it, and no bus watch is doubled
 */
struct Feed {
    send: Sender<Event>,
    events: Mutex<Receiver<Event>>,
    _guards: Vec<SignalGuard>,
}

static FEED: OnceLock<Feed> = OnceLock::new();

impl Feed {
    // the follower's end; one follower runs at a time, and one that panicked left it whole
    fn events(&self) -> MutexGuard<'_, Receiver<Event>> {
        self.events.locked()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Status {
    Playing,
    Paused,

    // no track loaded, or none it means to go on with
    Stopped,
}

// one open player as MPRIS last told it
#[derive(Debug, Clone, PartialEq)]
struct Player {
    // the unique name like :1.42 its signals come from
    owner: String,

    // like "Spotify", read once, as a player keeps it
    identity: String,

    title: String,
    artist: String,
    album: String,

    // `xesam:url`, where a local track's lyrics file lies beside it
    url: String,
    art_url: String,
    status: Status,

    timeline: Timeline,
    can_play: bool,
    can_pause: bool,
    can_previous: bool,
    can_next: bool,

    // what SetPosition names the track by, when it is a path D-Bus takes
    track_id: Option<String>,
    can_seek: bool,
}

impl Player {
    /*
     * from the Player interface's properties, read `at`; anything missing reads as empty, stopped,
     * or unable. MPRIS gives times in microseconds
     */
    fn of(owner: &str, identity: &str, properties: &Value, at: Instant) -> Player {
        let metadata = properties.get("Metadata");
        let micros = |value: &Value| Duration::from_micros(value.number().max(0.0) as u64);
        let able = |property| properties.get(property).bool();

        let status = match properties.get("PlaybackStatus").text() {
            "Playing" => Status::Playing,
            "Paused" => Status::Paused,
            _ => Status::Stopped,
        };

        let length = micros(metadata.get("mpris:length"));
        let track_id = object_path(metadata.get("mpris:trackid").text());

        Player {
            owner: owner.to_owned(),
            identity: identity.to_owned(),
            title: metadata.get("xesam:title").text().to_owned(),

            // MPRIS lists every artist, the island has room for one
            artist: metadata
                .get("xesam:artist")
                .list()
                .first()
                .map_or_else(String::new, |artist| artist.text().to_owned()),

            album: metadata.get("xesam:album").text().to_owned(),
            url: metadata.get("xesam:url").text().to_owned(),
            art_url: metadata.get("mpris:artUrl").text().to_owned(),
            status,

            timeline: Timeline {
                position: micros(properties.get("Position")),
                at,
                length,

                // a player without Rate plays at normal speed
                rate: match (status, properties.get("Rate")) {
                    (Status::Playing, Value::Number(rate)) => *rate,
                    (Status::Playing, _) => 1.0,
                    _ => 0.0,
                },
            },

            // CanControl false means none of the others hold, whatever they say
            can_play: able("CanControl") && able("CanPlay"),
            can_pause: able("CanControl") && able("CanPause"),
            can_previous: able("CanControl") && able("CanGoPrevious"),
            can_next: able("CanControl") && able("CanGoNext"),

            // a stream of unknown length has no place to seek to
            can_seek: able("CanControl")
                && able("CanSeek")
                && !length.is_zero()
                && track_id.is_some(),
            track_id,
        }
    }
}

// every open player by bus name, sorted so the choice among them is stable
#[derive(Debug, Default)]
struct Players {
    open: BTreeMap<String, Player>,

    // the bus name shown last
    active: Option<String>,
}

impl Players {
    // the names a signal's sender owns; usually one
    fn owned_by(&self, owner: &str) -> Vec<String> {
        self.open
            .iter()
            .filter(|(_, player)| player.owner == owner)
            .map(|(name, _)| name.clone())
            .collect()
    }

    /*
     * the one playing, or the one shown last, or the first, so a paused
     * player stays active and the island does not jump to another one
     */
    fn choose(&mut self) -> Option<Seen> {
        let playing = self
            .open
            .iter()
            .find(|(_, player)| player.status == Status::Playing);

        let kept = || {
            let active = self.active.as_deref()?;
            self.open.get_key_value(active)
        };

        let (name, player) = playing
            .or_else(kept)
            .or_else(|| self.open.first_key_value())?;

        let seen = Seen::of(name, player);
        self.active = Some(name.clone());

        Some(seen)
    }
}

// the active player as the island shows it
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    // the player's bus name, stable while it stays open
    key: String,

    status: Status,
    track: Track,
}

impl Seen {
    fn of(name: &str, player: &Player) -> Seen {
        // a player with nothing to say about the track still names itself
        let title = match player.title.as_str() {
            "" => &player.identity,
            title => title,
        };

        let art = file_path(&player.art_url);

        Seen {
            key: name.to_owned(),
            status: player.status,
            track: Track {
                title: title.to_owned(),
                artist: player.artist.clone(),
                accent: art.as_deref().and_then(accent),
                art,
                playing: player.status == Status::Playing,
            },
        }
    }

    fn activity(&self) -> Activity {
        Activity::new(
            Id::new(Kind::Media, &self.key),
            Priority::Media,
            Lifetime::Persistent,
            Scope::Global,
            Interrupt::None,
        )
        .expect("a Persistent that does not auto-expand is valid")
        .with_detail(Detail::Media(self.track.clone()))
    }
}

// what the bus says, as far as the island cares
enum Event {
    // a player opened, or closed when it has no owner
    Owner { name: String, owner: Option<String> },

    // the session bus came back, with players opened or closed while it was away
    Reconnected,

    // some owner's properties changed, which ones is read back in full
    Changed { owner: String },

    // the Media Surface opened, so what it shows is wanted now
    Watch,

    // pressed on the Media Surface
    Control(Control),

    // `kanade media`, answered once the player has been asked
    Transport(Transport, Later),

    // a place on the timeline asked for, left in `SEEK`
    Seek,
}

// what `kanade media` asks of the player the island follows
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    PlayPause,
    Next,
    Previous,
}

impl Transport {
    pub fn parse(arguments: &[&str]) -> Option<Transport> {
        match arguments {
            ["play-pause"] => Some(Transport::PlayPause),
            ["next"] => Some(Transport::Next),
            ["previous"] => Some(Transport::Previous),
            _ => None,
        }
    }
}

// what the Media Surface asks of a player, by its bus name
#[derive(Debug, Clone, PartialEq)]
pub enum Control {
    Play(String),
    Pause(String),
    Previous(String),
    Next(String),

    // show this player until the Surface closes; the Activity keeps following the playing one
    Select(String),

    // turn the player chips to this page until the Surface closes, the shown player unchanged
    Page(usize),

    // move the player this many seconds, back when negative, as the timeline's keys ask
    SeekBy(String, i64),
}

impl Event {
    // NameOwnerChanged: name, old owner, new owner, empty for none
    fn owner(arguments: &[Value]) -> Option<Event> {
        let [name, _, owner] = arguments else {
            return None;
        };

        let name = name.text();
        let owner = owner.text();

        is_player(name).then(|| Event::Owner {
            name: name.to_owned(),
            owner: (!owner.is_empty()).then(|| owner.to_owned()),
        })
    }

    /*
     * PropertiesChanged: interface, changed, invalidated. Only the Player interface on the MPRIS
     * path counts; the rest of the session bus says nothing about media
     */
    fn changed(sender: &str, path: &str, arguments: &[Value]) -> Option<Event> {
        let interface = arguments.first().map(Value::text);

        (path == PATH && interface == Some(PLAYER)).then(|| Event::Changed {
            owner: sender.to_owned(),
        })
    }

    // Seeked: the one jump in position a player announces, read back like any change
    fn seeked(sender: &str, path: &str) -> Option<Event> {
        (path == PATH).then(|| Event::Changed {
            owner: sender.to_owned(),
        })
    }
}

fn is_player(name: &str) -> bool {
    name.starts_with(PREFIX) && name != PROXY
}

#[derive(Debug, PartialEq)]
enum Change {
    Post(Activity),
    Withdraw(Id),
}

// what was posted, remembered so an event that changes nothing shown posts nothing
#[derive(Debug, Clone, Default)]
struct Follower {
    posted: Option<Seen>,

    // when the posted player paused
    paused: Option<Instant>,
}

impl Follower {
    /*
     * a player shows from its first play; paused, it stays for PAUSED, then goes until it plays
     * again. A player that stops, closes, or that another one playing replaces, goes at once
     */
    fn step(&mut self, seen: Option<Seen>, now: Instant) -> Vec<Change> {
        let mut changes = Vec::new();

        let same = |posted: &Seen| seen.as_ref().is_some_and(|seen| seen.key == posted.key);

        if let Some(posted) = self.posted.take_if(|posted| !same(posted)) {
            changes.push(Change::Withdraw(posted.activity().id().clone()));
            self.paused = None;
        }

        let Some(seen) = seen else {
            return changes;
        };

        match seen.status {
            Status::Playing => self.paused = None,

            // a player first seen paused never played here, so it does not show
            Status::Paused if self.posted.is_none() => return changes,

            Status::Paused => {
                let since = *self.paused.get_or_insert(now);

                if now.duration_since(since) >= PAUSED {
                    return self.withdraw(changes);
                }
            }

            Status::Stopped => return self.withdraw(changes),
        }

        if self.posted.as_ref() != Some(&seen) {
            changes.push(Change::Post(seen.activity()));
            self.posted = Some(seen);
        }

        changes
    }

    /*
     * steps and posts what changed, noting the step only once posted, so a step a panic interrupts
     * is posted again after the restart
     */
    fn advance(&mut self, seen: Option<Seen>, now: Instant, post: impl FnOnce(Vec<Change>)) {
        let mut next = self.clone();

        post(next.step(seen, now));
        *self = next;
    }

    // when a paused Activity runs out, the one moment step() has to run without an event
    fn deadline(&self) -> Option<Instant> {
        self.paused.map(|since| since + PAUSED)
    }

    fn withdraw(&mut self, mut changes: Vec<Change>) -> Vec<Change> {
        if let Some(posted) = self.posted.take() {
            changes.push(Change::Withdraw(posted.activity().id().clone()));
        }

        self.paused = None;
        changes
    }
}

// the Media Surface's side of the follower, idle while the Surface is closed
#[derive(Debug, Default)]
struct Watcher {
    // the player chosen on the Surface, until it closes
    selected: Option<String>,

    // the chip page turned to, until it closes
    page: Option<usize>,

    // what Playback holds, so a tick that changes nothing does not write
    published: Option<Playback>,

    // when to ask the shown player where it is next
    tick: Option<Instant>,

    // the island's, for the Surface's dissolve and tint
    timings: Timings,
}

impl Watcher {
    // the player chosen on the Surface while it is open, else the one the Activity follows
    fn shown<'a>(&self, players: &'a Players) -> Option<(&'a String, &'a Player)> {
        let open = |name: &Option<String>| players.open.get_key_value(name.as_deref()?);

        open(&self.selected)
            .or_else(|| open(&players.active))
            .or_else(|| players.open.first_key_value())
    }

    // writes what the open Surface shows when it changed, and times the next tick
    fn show(&mut self, players: &Players, watching: bool, now: Instant) {
        if !watching {
            self.close();
            return;
        }

        self.timings = IslandService::read().timings();
        let last = self
            .published
            .as_ref()
            .and_then(|published| published.shown.clone());

        // when the shown lyric line changes, if it will
        let mut line_in = None;

        let deck = self.shown(players).map(|(name, player)| {
            let seen = Seen::of(name, player);
            let accent = seen.track.accent.map(|(r, g, b)| Color::rgb(r, g, b));

            // a track shown before dissolves to this one, a Surface just opened shows it at once
            let (track, tint) = match last {
                Some(last) => {
                    let (mut track, mut tint) = (last.track, last.accent);

                    let response = self.timings.for_motion(self.timings.track_change());
                    track.to(seen.track, response, now);
                    tint.to(accent, response, now);

                    (track, tint)
                }
                None => (
                    Dissolve::new(seen.track, self.timings.motion),
                    Tint::new(accent, self.timings.motion),
                ),
            };

            let (lyric, next_line) = lyric(player, now);

            line_in = next_line;

            Deck {
                name: name.clone(),
                track,
                timeline: player.timeline,
                lyric,
                accent: tint,
                can_play: player.can_play,
                can_pause: player.can_pause,
                can_previous: player.can_previous,
                can_next: player.can_next,
                can_seek: player.can_seek,
            }
        });

        if deck.is_none() {
            lyrics::stop();
        }

        // a paused player is still asked, it may be moved without playing
        self.tick = deck.as_ref().map(|deck| {
            let second = deck.timeline.next_second(now).map_or(now + POLL, |next| {
                (next + PAST).clamp(now + GAP, now + POLL)
            });

            // a lyric line changes between seconds, so the frame waits for it, never sooner than GAP
            line_in.map_or(second, |line| second.min((line + PAST).max(now + GAP)))
        });

        let playback = Playback {
            players: playback::choices(
                players
                    .open
                    .iter()
                    .map(|(name, player)| (name.clone(), player.identity.clone())),
            ),
            shown: deck,
            page: self.page,
        };

        if self.published.as_ref() != Some(&playback) {
            *Playback::write() = playback.clone();
            self.published = Some(playback);
        }
    }

    /*
     * the player to ask where it is, once its tick is due; none once the Surface closed, even with
     * a tick still set, since only a Surface on screen polls
     */
    fn poll(&mut self, players: &Players, watching: bool, now: Instant) -> Option<String> {
        if !watching {
            self.close();
            return None;
        }

        if !self.tick.is_some_and(|tick| tick <= now) {
            return None;
        }

        self.shown(players).map(|(name, _)| name.clone())
    }

    // what a press asks of the shown player's bus name; choosing and paging stay on the Surface
    fn take(&mut self, control: Control) -> Option<(&'static str, String)> {
        match control {
            Control::Play(name) => Some(("Play", name)),
            Control::Pause(name) => Some(("Pause", name)),
            Control::Previous(name) => Some(("Previous", name)),
            Control::Next(name) => Some(("Next", name)),
            Control::Select(name) => {
                self.selected = Some(name);
                None
            }
            Control::Page(page) => {
                self.page = Some(page);
                None
            }

            // asked of the bus by the follower, which knows where the player is
            Control::SeekBy(..) => None,
        }
    }

    // what it shows next time starts over, with nothing to dissolve from
    fn close(&mut self) {
        lyrics::stop();
        self.selected = None;
        self.page = None;
        self.tick = None;
        self.published = None;
    }
}

/*
 * the lyric line of the shown player's track, and when the next one starts. Lyrics are asked for
 * only here, while the Surface that shows them is open, and looked up only while the track plays
 */
fn lyric(player: &Player, now: Instant) -> (Option<String>, Option<Instant>) {
    let mode = config::get().lyrics;

    if mode == LyricsSource::Off {
        lyrics::stop();
        return (None, None);
    }

    let wanted = lyrics::Wanted::new(
        mode,
        &player.url,
        &player.title,
        &player.artist,
        &player.album,
        player.timeline.length,
    );
    lyrics::want(&wanted, player.status == Status::Playing);

    let shown = lyrics::line(&wanted, player.timeline.position(now));

    // no new line comes while paused or stopped, and a moving timeline gets there at its rate;
    // a rate near zero would overflow the moment, so no line waits that far
    let next = shown
        .until
        .and_then(|until| playback::until(now, until, player.timeline.rate));

    (shown.text, next)
}

// the lyrics worker found (or gave up on) the shown track: the Surface shows what it found
pub(super) fn lyrics_ready() {
    send(Event::Watch);
}

/*
 * the Media Surface calls this as it draws, so the follower feeds it from then until it closes;
 * only the first call after a close wakes the follower
 */
pub fn watch() {
    if !WATCHED.swap(true, Ordering::Relaxed) {
        send(Event::Watch);
    }
}

// a press on the Media Surface; the bus call happens on the follower, never in the view
pub fn control(control: Control) {
    send(Event::Control(control));
}

// `kanade media play-pause|next|previous`; the follower asks the player and answers `later`
pub fn request(transport: Transport, later: Later) {
    later.unsettled("the player got the call; it may still have acted");

    match FEED.get() {
        Some(feed)
            if feed
                .send
                .send(Event::Transport(transport, later.clone()))
                .is_ok() => {}
        _ => later.refused("no session bus, so no media player to ask"),
    }
}

/*
 * the place a press or drag along the timeline asked for, and whose player. A drag asks on every
 * move, so only the newest waits here and the follower seeks once per look
 */
static SEEK: Mutex<Option<(String, Duration)>> = Mutex::new(None);

// seeks `name` to `to`; as `control`, the bus is called on the follower
pub fn seek(name: String, to: Duration) {
    *SEEK.locked() = Some((name, to));
    send(Event::Seek);
}

fn send(event: Event) {
    if let Some(feed) = FEED.get() {
        drop(feed.send.send(event));
    }
}

// watched, and still open; a closed Surface stops being watched until it draws again
fn watching() -> bool {
    if !WATCHED.load(Ordering::Relaxed) {
        return false;
    }

    let open = IslandService::read().surface() == Some(Surface::Media);

    if !open {
        WATCHED.store(false, Ordering::Relaxed);
    }

    open
}

/*
 * runs on its own thread for good, blocked until the bus has news or a pause runs out. Without a
 * session bus it ends at once, and Media never shows
 */
pub fn follow() {
    let bus = Bus::session();
    let events = feed(bus).events();

    // kept across a restart, so what Media shows is replaced or withdrawn, never left behind
    let mut follower = Follower::default();
    let mut watcher = Watcher {
        timings: IslandService::read().timings(),
        ..Watcher::default()
    };

    supervise::run("media", || {
        let mut players = Players::default();

        for name in names(bus) {
            if let Some(owner) = owner(bus, &name) {
                players.open.insert(name.clone(), read(bus, &name, &owner));
            }
        }

        follow_players(bus, &events, &mut players, &mut follower, &mut watcher);
    });
}

// follows the players until the session bus goes away
fn follow_players(
    bus: Bus,
    events: &Receiver<Event>,
    players: &mut Players,
    follower: &mut Follower,
    watcher: &mut Watcher,
) {
    loop {
        let now = Instant::now();

        let chosen = players.choose();

        publish(players, chosen.as_ref());
        follower.advance(chosen, now, |changes| post(changes, now));
        watcher.show(players, watching(), now);

        let deadline = [follower.deadline(), watcher.tick]
            .into_iter()
            .flatten()
            .min();

        let event = match deadline {
            Some(deadline) => events.recv_timeout(deadline.saturating_duration_since(now)),
            None => events.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };

        match event {
            Ok(Event::Reconnected) => {
                let mut open = BTreeMap::new();
                for name in names(bus) {
                    if let Some(owner) = owner(bus, &name) {
                        open.insert(name.clone(), read(bus, &name, &owner));
                    }
                }
                players.open = open;
                if players
                    .active
                    .as_ref()
                    .is_some_and(|active| !players.open.contains_key(active))
                {
                    players.active = None;
                }
                if watcher
                    .selected
                    .as_ref()
                    .is_some_and(|selected| !players.open.contains_key(selected))
                {
                    watcher.selected = None;
                }
            }
            Ok(Event::Owner { name, owner: None }) => {
                players.open.remove(&name);
            }
            Ok(Event::Owner {
                name,
                owner: Some(owner),
            }) => {
                let player = read(bus, &name, &owner);
                players.open.insert(name, player);
            }
            Ok(Event::Changed { owner }) => {
                for name in players.owned_by(&owner) {
                    refresh(bus, players, &name);
                }
            }
            Ok(Event::Watch) => {}
            Ok(Event::Control(control)) => {
                if let Control::SeekBy(name, seconds) = &control {
                    let by = |player: &Player| player.timeline.shifted(*seconds, Instant::now());

                    if let Some(to) = players.open.get(name).map(by) {
                        set_position(bus, players, name, to);
                        refresh(bus, players, name);
                    }

                    continue;
                }

                let Some((method, name)) = watcher.take(control) else {
                    continue;
                };

                // the player announces what changed, read back here too for an answer this frame
                bus.call(&name, PATH, PLAYER, method, &[]);
                refresh(bus, players, &name);
            }
            Ok(Event::Transport(transport, later)) => {
                later.result(transport_call(bus, players, transport));
            }
            Ok(Event::Seek) => {
                // only the latest place asked for: a drag asks far faster than a player can seek
                let asked = SEEK.locked().take();

                if let Some((name, to)) = asked {
                    set_position(bus, players, &name, to);
                    refresh(bus, players, &name);
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(name) = watcher.poll(players, watching(), Instant::now()) {
                    refresh(bus, players, &name);
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                eprintln!("kanade: session bus unreachable, no Media Activity");
                publish(players, None);
                follower.advance(None, now, |changes| post(changes, now));
                return;
            }
        }
    }
}

// what the Desk's buttons may ask: of the player `request` would ask, written when it changes
fn publish(players: &Players, chosen: Option<&Seen>) {
    let keys = chosen.and_then(|seen| {
        let player = players.open.get(&seen.key)?;

        Some(Keys {
            playing: player.status == Status::Playing,
            can_play_pause: player.can_play || player.can_pause,
            can_previous: player.can_previous,
            can_next: player.can_next,
        })
    });

    if Remote::read().keys != keys {
        Remote::write().keys = keys;
    }

    // title and artist, not the player's own name; the Desk reads this only with its switch on
    let caption = chosen
        .and_then(|seen| players.open.get(&seen.key))
        .map(|player| playback::Caption {
            title: player.title.clone(),
            artist: player.artist.clone(),
        })
        .unwrap_or_default();

    if *playback::Caption::read() != caption {
        *playback::Caption::write() = caption;
    }
}

/*
 * asks the player the island follows, the one playing or else the last shown, to play or pause, or
 * to skip; refused when none is open or it says it cannot
 */
fn transport_call(bus: Bus, players: &mut Players, transport: Transport) -> Result<String, String> {
    let Some(Seen { key: name, .. }) = players.choose() else {
        return Err(String::from("no media player is open"));
    };

    let player = &players.open[&name];

    let (method, able) = match transport {
        Transport::PlayPause => ("PlayPause", player.can_play || player.can_pause),
        Transport::Next => ("Next", player.can_next),
        Transport::Previous => ("Previous", player.can_previous),
    };

    if !able {
        return Err(format!("{} cannot do that now", player.identity));
    }

    bus.call(&name, PATH, PLAYER, method, &[]);
    refresh(bus, players, &name);

    Ok(String::new())
}

// watched before the first look, so a player opening in between is not missed
fn feed(bus: Bus) -> &'static Feed {
    FEED.get_or_init(|| {
        let (send, events) = mpsc::channel();

        let owner_rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .path("/org/freedesktop/DBus")
            .expect("valid DBus path")
            .interface(DBUS)
            .expect("valid DBus interface")
            .member("NameOwnerChanged")
            .expect("valid NameOwnerChanged member")
            .build();
        let owner_send = send.clone();
        let owner_guard = bus.watch_signals(owner_rule, true, move |event| match event {
            SignalEvent::Disconnected => true,
            SignalEvent::Reconnected => owner_send.send(Event::Reconnected).is_ok(),
            SignalEvent::Signal(signal) => match Event::owner(signal.arguments()) {
                Some(ev) => owner_send.send(ev).is_ok(),
                None => true,
            },
        });

        let changed_rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .path(PATH)
            .expect("valid MPRIS path")
            .interface(PROPERTIES)
            .expect("valid Properties interface")
            .member("PropertiesChanged")
            .expect("valid PropertiesChanged member")
            .build();
        let changed_send = send.clone();
        let changed_guard = bus.watch_signals(changed_rule, false, move |event| match event {
            SignalEvent::Signal(signal) => {
                match Event::changed(signal.sender(), signal.path(), signal.arguments()) {
                    Some(ev) => changed_send.send(ev).is_ok(),
                    None => true,
                }
            }
            SignalEvent::Disconnected | SignalEvent::Reconnected => true,
        });

        let seeked_rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .path(PATH)
            .expect("valid MPRIS path")
            .interface(PLAYER)
            .expect("valid Player interface")
            .member("Seeked")
            .expect("valid Seeked member")
            .build();
        let seeked_send = send.clone();
        let seeked_guard = bus.watch_signals(seeked_rule, false, move |event| match event {
            SignalEvent::Signal(signal) => match Event::seeked(signal.sender(), signal.path()) {
                Some(ev) => seeked_send.send(ev).is_ok(),
                None => true,
            },
            SignalEvent::Disconnected | SignalEvent::Reconnected => true,
        });

        Feed {
            send,
            events: Mutex::new(events),
            _guards: vec![owner_guard, changed_guard, seeked_guard],
        }
    })
}

fn post(changes: Vec<Change>, now: Instant) {
    if changes.is_empty() {
        return;
    }

    let mut island = IslandService::write();

    for change in changes {
        match change {
            Change::Post(activity) => island.post(activity, now),
            Change::Withdraw(id) => island.withdraw(&id, now),
        }
    }
}

// every player open now
fn names(bus: Bus) -> Vec<String> {
    let names = bus.call(DBUS, "/org/freedesktop/DBus", DBUS, "ListNames", &[]);

    names
        .list()
        .iter()
        .map(Value::text)
        .filter(|name| is_player(name))
        .map(String::from)
        .collect()
}

// none when the player closed before it was asked
fn owner(bus: Bus, name: &str) -> Option<String> {
    let owner = bus.call(
        DBUS,
        "/org/freedesktop/DBus",
        DBUS,
        "GetNameOwner",
        &[Argument::from(name)],
    );

    Some(owner.text().to_owned()).filter(|owner| !owner.is_empty())
}

fn read(bus: Bus, name: &str, owner: &str) -> Player {
    let identity = get_all(bus, name, ROOT);

    Player::of(
        owner,
        identity.get("Identity").text(),
        &get_all(bus, name, PLAYER),
        Instant::now(),
    )
}

// an open player read again, keeping who it is
fn refresh(bus: Bus, players: &mut Players, name: &str) {
    let Some(player) = players.open.get(name) else {
        return;
    };

    let properties = get_all(bus, name, PLAYER);
    let player = Player::of(&player.owner, &player.identity, &properties, Instant::now());

    players.open.insert(name.to_owned(), player);
}

/*
 * moves a player that can seek to `to`, kept within its track: past the end a player does nothing,
 * or skips on. The track is named by the player's own id, so a seek meant for a track since
 * replaced is ignored by it
 */
fn set_position(bus: Bus, players: &Players, name: &str, to: Duration) {
    let Some(player) = players.open.get(name).filter(|player| player.can_seek) else {
        return;
    };
    let Some(track) = player.track_id.clone() else {
        return;
    };

    let to = to.min(player.timeline.length);
    let micros = i64::try_from(to.as_micros()).unwrap_or(i64::MAX);

    bus.call(
        name,
        PATH,
        PLAYER,
        "SetPosition",
        &[Argument::Path(track), Argument::Long(micros)],
    );
}

/*
 * a player's track id when it is an object path D-Bus takes: `/`, or `/` and elements of letters,
 * digits and `_` between slashes. A player may say any text, and an argument that is not one would
 * panic the bus layer
 */
fn object_path(text: &str) -> Option<String> {
    let valid = text == "/"
        || text.strip_prefix('/').is_some_and(|rest| {
            rest.split('/').all(|element| {
                !element.is_empty()
                    && element
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            })
        });

    valid.then(|| text.to_owned())
}

// every property of an interface in one call, as a map
fn get_all(bus: Bus, name: &str, interface: &str) -> Value {
    bus.call(
        name,
        PATH,
        PROPERTIES,
        "GetAll",
        &[Argument::from(interface)],
    )
}

// only a local file can be drawn or read; a web link, like Spotify's, falls back to none
pub(super) fn file_path(url: &str) -> Option<String> {
    let path = url.strip_prefix("file://")?;

    // a file:// link may carry a host, which can only be this machine
    let path = path.strip_prefix("localhost").unwrap_or(path);

    path.starts_with('/').then(|| unescape(path))?
}

/*
 * the accent of an artwork, read once per file: the island's visualizer wears it from the first
 * play, not only once the Media Surface has been open. A file not there yet is read again next time
 */
fn accent(art: &str) -> Option<(u8, u8, u8)> {
    type Read = Option<(String, Option<(u8, u8, u8)>)>;
    static READ: Mutex<Read> = Mutex::new(None);

    let mut read = READ.locked();

    if let Some((path, accent)) = read.as_ref()
        && path == art
    {
        return *accent;
    }

    let mut palette = Palette::default();
    palette.open(art, COLORS);

    let accent = playback::accent(palette.colors()).map(|c| (c.red(), c.green(), c.blue()));

    if !palette.colors().is_empty() {
        *read = Some((art.to_owned(), accent));
    }

    accent
}

// a link escapes bytes as %XX; one that does not decode to UTF-8 is not a path the runtime can open
pub(super) fn unescape(path: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(path.len());
    let mut rest = path.as_bytes();

    while let Some((&byte, after)) = rest.split_first() {
        let hex = after
            .get(..2)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());

        match (byte, hex) {
            (b'%', Some(decoded)) => {
                bytes.push(decoded);
                rest = &after[2..];
            }
            _ => {
                bytes.push(byte);
                rest = after;
            }
        }
    }

    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player(properties: &[(&str, Value)], metadata: &[(&str, Value)]) -> Player {
        let map = |pairs: &[(&str, Value)]| -> BTreeMap<String, Value> {
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone()))
                .collect()
        };

        let mut properties = map(properties);
        properties.insert(String::from("Metadata"), Value::Map(map(metadata)));

        Player::of(":1.2", "mpv", &Value::Map(properties), Instant::now())
    }

    // a player may say any text for a track id, and the bus layer panics on a bad path
    #[test]
    fn a_track_id_that_is_no_object_path_is_never_sent() {
        assert!(object_path("/org/mpris/MediaPlayer2/Track/7").is_some());
        assert!(object_path("/").is_some());

        for bad in ["", "no-slash", "/a/", "//", "/a b", "/a-b", "/é"] {
            assert_eq!(object_path(bad), None, "{bad:?}");
        }
    }

    // CanSeek alone is not enough: SetPosition names the track and wants a length to seek within
    #[test]
    fn seeking_needs_the_player_to_say_so_a_track_and_a_length() {
        let control = [
            ("CanControl", Value::Bool(true)),
            ("CanSeek", Value::Bool(true)),
        ];
        let track = |length: f64, id: &str| {
            [
                ("mpris:length", Value::Number(length)),
                ("mpris:trackid", Value::Text(id.to_owned())),
            ]
        };

        assert!(player(&control, &track(60e6, "/t/1")).can_seek);
        assert!(!player(&control, &track(0.0, "/t/1")).can_seek);
        assert!(!player(&control, &track(60e6, "")).can_seek);
        assert!(!player(&[("CanSeek", Value::Bool(true))], &track(60e6, "/t/1")).can_seek);
    }
}
