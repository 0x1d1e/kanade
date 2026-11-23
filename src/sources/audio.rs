//! The audio devices and app streams (ADR 0011): what `pulse`'s `Audio` lacks, since it has the
//! default speaker and microphone only. Read from PipeWire's graph through `pw-dump --monitor`, run
//! apart from `privacy`'s, so this wakes only when the graph does; changed through `wpctl`, one
//! action each, run in turn off the draw thread. What capture is in use is `privacy`'s, not this.
//!
//! Volumes are percents on the scale `wpctl` and `pulse`'s `Audio` show: PipeWire keeps the cube of
//! it per channel. A `Node` names one device or stream for as long as it lives: PipeWire hands its
//! id out again, never its serial, so an action runs only once the graph still shows that serial
//! at that id.

use std::collections::HashMap;
#[cfg(test)]
use std::io::{self, BufRead};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use kanade_runtime::{MutexExt, service::Service};

use super::json::{self, Json};
use super::pipewire::{self, DUMP, METADATA, NODE, Object};
use super::wake;
use crate::supervise;

// the devices sound plays on or comes from, and the apps playing or recording it
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mixer {
    // speakers and headphones, by name
    pub outputs: Vec<Device>,

    // microphones, by name; a device that does both, like an audio interface, shows in each with
    // the same Node
    pub inputs: Vec<Device>,

    // by app, those playing first
    pub streams: Vec<Stream>,
}

impl Service for Mixer {
    fn new() -> Self {
        Mixer::default()
    }

    fn listen() {}
}

// one device or stream to act on: the id wpctl takes, and the serial that tells it from another
// given the same id later
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Node {
    id: u64,
    serial: u64,
}

#[cfg(test)]
impl Node {
    // the node at `id`, its serial apart from its id as PipeWire's are
    pub fn of(id: u64) -> Node {
        Node {
            id,
            serial: id + 1000,
        }
    }

    // another node PipeWire gave the same id
    pub fn again(self) -> Node {
        Node {
            serial: self.serial + 1,
            ..self
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub node: Node,

    // as the system describes it, like "Built-in Audio Analog Stereo"
    pub name: String,

    // where sound goes, or comes from, unless an app picks another; one per direction at most
    pub default: bool,

    pub level: Level,

    // how `command` makes it the default of the list it is in
    choice: Choice,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Choice {
    // a sink or source, whose direction wpctl knows
    Node,

    // a device that does both, which wpctl turns down: set by name as the configured default of
    // one direction, as wpctl would
    Configured { key: &'static str, name: String },
}

// an app playing or recording sound
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream {
    pub node: Node,

    // by the name it gives, or its node's own name when it gives none
    pub app: String,

    // what it plays, like a tab's title, when it says
    pub title: Option<String>,

    // plays, rather than records
    pub plays: bool,

    pub level: Level,

    // the output it was moved to, none while it follows the default or the one it names is gone
    pub target: Option<Node>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Level {
    // 0 to 100, past 100 when amplified, the loudest channel's
    pub volume: u8,

    pub muted: bool,
}

// changes the devices and streams, one action each; never restarted
pub const WPCTL: &str = "wpctl";

// the metadata PipeWire's session manager keeps the default devices in, by node name
const DEFAULTS: &str = "default";
const DEFAULT_OUTPUT: &str = "default.audio.sink";
const DEFAULT_INPUT: &str = "default.audio.source";

// the defaults asked for, which the session manager follows while those devices are there
const CONFIGURED_OUTPUT: &str = "default.configured.audio.sink";
const CONFIGURED_INPUT: &str = "default.configured.audio.source";

// the key a stream is moved to an output by: the output's serial, which the session manager obeys
const TARGET: &str = "target.object";

// how long a wpctl or pw-dump action may run before it is killed, so one that hangs holds up
// neither the follower nor the asks after it
const LIMIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Output,
    Input,
    Duplex,
    Playback,
    Recording,
}

impl Role {
    fn of(class: &str) -> Option<Role> {
        match class {
            "Audio/Sink" => Some(Role::Output),
            "Audio/Source" | "Audio/Source/Virtual" => Some(Role::Input),
            "Audio/Duplex" => Some(Role::Duplex),
            "Stream/Output/Audio" => Some(Role::Playback),
            "Stream/Input/Audio" => Some(Role::Recording),
            _ => None,
        }
    }
}

// a node as far as the Mixer goes
#[derive(Debug)]
struct Entry {
    role: Role,
    serial: u64,

    // what the default devices name it by
    name: String,

    // what the Mixer shows it as
    label: String,
    title: Option<String>,

    level: Level,
}

// PipeWire's graph, as far as audio nodes and the default devices go
#[derive(Debug, Default)]
struct Graph {
    nodes: HashMap<u64, Entry>,

    // the default devices' metadata, once known; its first print has every key, later ones only
    // the keys set, a removed key not at all, so after those it is read again whole
    defaults: Option<u64>,
    output: Option<String>,
    input: Option<String>,
    reread: bool,

    // the output each stream was moved to, by stream id: the serial or node name the metadata names
    targets: HashMap<u64, String>,
}

impl Graph {
    fn apply(&mut self, object: &Json) {
        let object = Object(object);

        let Some(id) = object.id() else {
            return;
        };

        if object.removed() {
            self.nodes.remove(&id);

            if self.defaults == Some(id) {
                self.defaults = None;
                self.output = None;
                self.input = None;
                self.targets.clear();
            }

            return;
        }

        match object.kind() {
            Some(NODE) => match entry(&object) {
                Some(entry) => drop(self.nodes.insert(id, entry)),
                None => drop(self.nodes.remove(&id)),
            },
            Some(METADATA) if metadata_name(object.0) == Some(DEFAULTS) => {
                let whole = self.defaults != Some(id);

                self.defaults = Some(id);
                self.reread |= !whole;
                self.set_defaults(object.0, whole);
            }
            _ => {}
        }
    }

    // the defaults' metadata as a one-off pw-dump of it prints it, whole; none once it is gone,
    // whose removal is still to come
    fn reread_defaults(&mut self, text: &str) {
        pipewire::prints(text.as_bytes(), |objects| {
            for object in objects {
                let metadata = Object(object);

                if metadata.id().is_some() && metadata.id() == self.defaults {
                    self.set_defaults(object, true);
                }
            }
        });
    }

    fn set_defaults(&mut self, metadata: &Json, whole: bool) {
        if whole {
            self.output = None;
            self.input = None;
            self.targets.clear();
        }

        for (stream, target) in targets(metadata) {
            match target {
                Some(target) => drop(self.targets.insert(stream, target)),
                None => drop(self.targets.remove(&stream)),
            }
        }

        for (key, name) in defaults(metadata) {
            let slot = match key {
                DEFAULT_OUTPUT => &mut self.output,
                DEFAULT_INPUT => &mut self.input,
                _ => continue,
            };

            *slot = name;
        }
    }

    fn mixer(&self) -> Mixer {
        let devices = |role, default: &Option<String>, configured| {
            let mut devices: Vec<_> = self
                .nodes
                .iter()
                .filter(|(_, entry)| entry.role == role || entry.role == Role::Duplex)
                .map(|(&id, entry)| Device {
                    node: Node {
                        id,
                        serial: entry.serial,
                    },
                    name: entry.label.clone(),
                    default: default.as_ref() == Some(&entry.name),
                    level: entry.level,
                    choice: match entry.role {
                        Role::Duplex => Choice::Configured {
                            key: configured,
                            name: entry.name.clone(),
                        },
                        _ => Choice::Node,
                    },
                })
                .collect();

            devices.sort_by(|a, b| (&a.name, a.node.id).cmp(&(&b.name, b.node.id)));
            devices
        };

        let mut streams: Vec<_> = self
            .nodes
            .iter()
            .filter(|(_, entry)| matches!(entry.role, Role::Playback | Role::Recording))
            .map(|(&id, entry)| Stream {
                node: Node {
                    id,
                    serial: entry.serial,
                },
                app: entry.label.clone(),
                title: entry.title.clone(),
                plays: entry.role == Role::Playback,
                level: entry.level,
                target: self.targets.get(&id).and_then(|target| {
                    self.nodes
                        .iter()
                        .find(|(_, output)| {
                            output.role == Role::Output
                                && (output.name == *target || output.serial.to_string() == *target)
                        })
                        .map(|(&id, output)| Node {
                            id,
                            serial: output.serial,
                        })
                }),
            })
            .collect();

        streams.sort_by(|a, b| (!a.plays, &a.app, a.node.id).cmp(&(!b.plays, &b.app, b.node.id)));

        Mixer {
            outputs: devices(Role::Output, &self.output, CONFIGURED_OUTPUT),
            inputs: devices(Role::Input, &self.input, CONFIGURED_INPUT),
            streams,
        }
    }
}

/*
 * a node the Mixer shows; none for the rest, like video, MIDI, a level meter or a stream inside
 * a device, or one without a serial, which could not be told from another given its id
 */
fn entry(object: &Object) -> Option<Entry> {
    let role = Role::of(object.prop("media.class")?)?;
    let serial = object.serial()?;

    if object.flag("stream.monitor") {
        return None;
    }

    let name = object.prop("node.name").unwrap_or_default().to_string();
    let label = match role {
        Role::Output | Role::Input | Role::Duplex => object.prop("node.description"),
        Role::Playback | Role::Recording => object.prop("application.name"),
    };
    let label = label.filter(|label| !label.is_empty()).unwrap_or(&name);
    let title = object
        .prop("media.name")
        .filter(|title| !title.is_empty() && title != &label);

    Some(Entry {
        role,
        serial,
        label: label.to_string(),
        title: title.map(String::from),
        name,
        level: level(object.info()?),
    })
}

/*
 * a node's volume and mute, from the Props param that has its channel volumes; a stream not yet
 * running has none, and plays at full volume
 */
fn level(info: &Json) -> Level {
    let props = info.get("params").and_then(|params| params.get("Props"));
    let props = props.and_then(json::array).unwrap_or_default();

    let Some(props) = props
        .iter()
        .find(|props| props.get("channelVolumes").is_some())
    else {
        return Level {
            volume: 100,
            muted: false,
        };
    };

    let channels = props.get("channelVolumes").and_then(json::array);
    let loudest = channels
        .unwrap_or_default()
        .iter()
        .filter_map(Json::as_f64)
        .fold(None, |loudest: Option<f64>, channel| {
            Some(loudest.map_or(channel, |loudest| loudest.max(channel)))
        })
        .unwrap_or(1.0);

    Level {
        volume: percent(loudest),
        muted: props.get("mute").and_then(Json::as_bool) == Some(true),
    }
}

// a channel volume, the cube of what wpctl shows, to its percent
fn percent(cubed: f64) -> u8 {
    (cubed.max(0.0).cbrt() * 100.0)
        .round()
        .min(f64::from(u8::MAX)) as u8
}

// the keys of the defaults' metadata with the device each names, none for a removed one
fn defaults(metadata: &Json) -> impl Iterator<Item = (&str, Option<String>)> {
    let entries = metadata.get("metadata").and_then(json::array);

    entries
        .unwrap_or_default()
        .iter()
        .filter(|entry| entry.get("subject").and_then(Json::as_u64) == Some(0))
        .filter_map(|entry| {
            let key = entry.get("key")?.as_str()?;

            Some((key, entry.get("value").and_then(default_name)))
        })
}

// the streams the defaults' metadata moved, each with the output it names, a serial or a node name,
// none once removed. `-1` is no target
fn targets(metadata: &Json) -> impl Iterator<Item = (u64, Option<String>)> {
    let entries = metadata.get("metadata").and_then(json::array);

    entries
        .unwrap_or_default()
        .iter()
        .filter(|entry| entry.get("key").and_then(Json::as_str) == Some(TARGET))
        .filter_map(|entry| {
            let stream = entry
                .get("subject")?
                .as_u64()
                .filter(|&stream| stream != 0)?;
            let target = match entry.get("value") {
                Some(Json::Number(number)) => number.as_u64().map(|number| number.to_string()),
                Some(Json::String(text)) => Some(text.clone()).filter(|text| !text.is_empty()),
                _ => None,
            };

            Some((stream, target))
        })
}

fn metadata_name(object: &Json) -> Option<&str> {
    object.get("props")?.get("metadata.name")?.as_str()
}

// a default device's value, `{"name": ...}`, which older pw-dump prints as text; none once removed
fn default_name(value: &Json) -> Option<String> {
    let name = |value: &Json| value.get("name")?.as_str().map(String::from);

    match value {
        Json::String(text) => json::parse(text).as_ref().and_then(name),
        value => name(value),
    }
}

// runs on its own thread for good; without pw-dump there are no devices or streams
pub fn follow() {
    // kept across a run that panicked, so the next one clears what is gone
    let mut shown = Mixer::default();
    let mut graph = Graph::default();

    let error = pipewire::follow(|batch| match batch {
        Some(objects) => apply_batch(&mut graph, objects, &mut reread, &mut shown, &mut show),
        None => {
            graph = Graph::default();

            // nobody can say any more what plays
            if shown != Mixer::default() {
                shown = Mixer::default();
                show(&shown);
            }
        }
    });

    // nothing stops it
    let Some(error) = error else { return };

    let why = format!("cannot run pw-dump ({error}), no audio devices or app streams");

    eprintln!("kanade: {why}");
    supervise::stopped("audio", why);
}

/*
 * follows pw-dump until its output ends, writing the Mixer when it changes, so the graph changing
 * otherwise, like a link or a client, writes nothing; returns why it ended. `reread` prints one
 * object of the graph whole
 */
#[cfg(test)]
fn watch(
    lines: impl BufRead,
    reread: &mut impl FnMut(u64) -> Result<String, String>,
    shown: &mut Mixer,
    show: &mut impl FnMut(&Mixer),
) -> io::Error {
    let mut graph = Graph::default();

    pipewire::prints(lines, |objects| {
        apply_batch(&mut graph, objects, reread, shown, show);
    })
}

fn apply_batch(
    graph: &mut Graph,
    objects: &[Json],
    reread: &mut impl FnMut(u64) -> Result<String, String>,
    shown: &mut Mixer,
    show: &mut impl FnMut(&Mixer),
) {
    for object in objects {
        graph.apply(object);
    }

    if std::mem::take(&mut graph.reread)
        && let Some(defaults) = graph.defaults
    {
        match reread(defaults) {
            Ok(text) => graph.reread_defaults(&text),
            Err(why) => eprintln!("kanade: default devices may be stale: {why}"),
        }
    }

    let mixer = graph.mixer();

    if mixer != *shown {
        show(&mixer);
        *shown = mixer;
    }
}

// the defaults' metadata whole, which waits for pw-dump on the follower's thread
fn reread(id: u64) -> Result<String, String> {
    query(DUMP, &["--no-colors", &id.to_string()], LIMIT)
}

// an action as `wake::query_within` runs it, saying why it failed
fn query(program: &str, args: &[&str], limit: Duration) -> Result<String, String> {
    wake::query_within(program, args, limit).map_err(|failed| match failed {
        wake::Failed::Overran(limit) => {
            format!(
                "`{program} {}` hung, killed after {limit:?}",
                args.join(" ")
            )
        }
        wake::Failed::Said(why) => why,
    })
}

fn show(mixer: &Mixer) {
    *Mixer::write() = mixer.clone();
}

/*
 * asks for a device's or stream's volume, 0 to 100, as `ask` says. The Mixer shows the change once
 * PipeWire has it
 */
pub fn ask_volume(node: Node, volume: u8) {
    ask(Ask::Volume(node, volume));
}

// asks for a device or stream muted or unmuted, as `ask_volume`
pub fn ask_muted(node: Node, muted: bool) {
    ask(Ask::Muted(node, muted));
}

/*
 * asks for `device` the default of `direction`, the list it is in, unless one is being switched to
 * already; `Switching` says how it goes
 */
pub fn ask_default(device: &Device, direction: Direction) {
    {
        let mut switching = Switching::write();

        if matches!(*switching, Switching::Doing(..)) {
            return;
        }

        *switching = Switching::Doing(device.node, direction);
    }

    ask(Ask::Default(device.clone(), direction));
}

/*
 * asks for a playing `stream` moved to `output`, or back to following the default for none. The
 * Mixer shows it once the session manager has relinked it
 */
pub fn ask_route(stream: Node, output: Option<Node>) {
    ask(Ask::Route(stream, output));
}

// which list a device is in; a duplex device is in both
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Output,
    Input,
}

// a default device being switched to, or the last that failed to be
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Switching {
    #[default]
    Idle,
    Doing(Node, Direction),
    Failed(Node, Direction),
}

impl Service for Switching {
    fn new() -> Self {
        Switching::default()
    }

    fn listen() {}
}

impl Switching {
    pub fn doing(self, node: Node, direction: Direction) -> bool {
        self == Switching::Doing(node, direction)
    }

    pub fn failed(self, node: Node, direction: Direction) -> bool {
        self == Switching::Failed(node, direction)
    }

    pub fn busy(self) -> bool {
        matches!(self, Switching::Doing(..))
    }
}

// one change through wpctl
#[derive(Debug, Clone, PartialEq)]
enum Ask {
    Volume(Node, u8),
    Muted(Node, bool),
    Default(Device, Direction),
    Route(Node, Option<Node>),
}

impl Ask {
    // asks for the same thing of the same device or stream, so only the later one need run
    fn replaces(&self, other: &Ask) -> bool {
        match (self, other) {
            (Ask::Volume(node, _), Ask::Volume(other, _))
            | (Ask::Muted(node, _), Ask::Muted(other, _)) => node == other,
            (Ask::Default(_, direction), Ask::Default(_, other)) => direction == other,
            (Ask::Route(stream, _), Ask::Route(other, _)) => stream == other,
            _ => false,
        }
    }

    // waits for pw-dump and wpctl
    fn run(self) {
        let done = perform(
            &self,
            |program, args| query(program, args, LIMIT).map(drop),
            |id| match id {
                Some(id) => reread(id),
                None => query(DUMP, &["--no-colors"], LIMIT),
            },
        );

        match self {
            Ask::Volume(..) | Ask::Muted(..) => {
                if let Err(why) = done {
                    eprintln!("kanade: cannot set a level: {why}");
                }
            }
            Ask::Route(..) => {
                if let Err(why) = done {
                    eprintln!("kanade: cannot move an app: {why}");
                }
            }
            Ask::Default(device, direction) => {
                let outcome = match done {
                    Ok(()) => Switching::Idle,
                    Err(why) => {
                        eprintln!("kanade: cannot switch to {}: {why}", device.name);
                        Switching::Failed(device.node, direction)
                    }
                };

                let mut switching = Switching::write();

                if switching.doing(device.node, direction) {
                    *switching = outcome;
                }
            }
        }
    }
}

// the asks waiting their turn, oldest first, and whether a thread is running them
#[derive(Debug, Default)]
struct Asks {
    waiting: Vec<Ask>,
    running: bool,
}

impl Asks {
    // `ask` in its turn, in place of one it replaces, so a slider dragged runs only its last level
    fn push(&mut self, ask: Ask) {
        match self
            .waiting
            .iter_mut()
            .find(|waiting| ask.replaces(waiting))
        {
            Some(waiting) => *waiting = ask,
            None => self.waiting.push(ask),
        }
    }
}

static ASKS: Mutex<Asks> = Mutex::new(Asks {
    waiting: Vec::new(),
    running: false,
});

/*
 * runs `ask` after those asked before it, one at a time on a thread of their own, so the draw
 * thread never waits for wpctl and two never race
 */
fn ask(ask: Ask) {
    let mut asks = ASKS.locked();

    asks.push(ask);

    if !asks.running {
        asks.running = true;
        thread::spawn(run);
    }
}

// the asks run until none wait
fn run() {
    loop {
        let ask = {
            let mut asks = ASKS.locked();

            if asks.waiting.is_empty() {
                asks.running = false;
                return;
            }

            asks.waiting.remove(0)
        };

        ask.run();
    }
}

/*
 * `dump` and `act` have a race because wpctl has no serial; recheck duplex defaults afterward.
 * `pw-metadata` can silently exit 0 when the named metadata no longer exists.
 */
fn perform(
    ask: &Ask,
    act: impl FnOnce(&str, &[&str]) -> Result<(), String>,
    dump: impl Fn(Option<u64>) -> Result<String, String>,
) -> Result<(), String> {
    let node = match ask {
        Ask::Volume(node, _) | Ask::Muted(node, _) | Ask::Route(node, _) => *node,
        Ask::Default(device, _) => device.node,
    };

    if !shows(&dump(Some(node.id))?, node) {
        return Err(gone(ask));
    }

    // the output it is moved to, which a serial not shown any more would leave the app without
    if let Ask::Route(_, Some(output)) = ask
        && !shows(&dump(Some(output.id))?, *output)
    {
        return Err(format!("output {} is gone", output.id));
    }

    let (program, args) = command(ask);
    let args: Vec<_> = args.iter().map(String::as_str).collect();

    act(program, &args)?;

    let Ask::Default(
        Device {
            choice: Choice::Configured { key, name },
            ..
        },
        _,
    ) = ask
    else {
        return Ok(());
    };

    let graph = dump(None)?;

    match configured(&graph, key) {
        Some(set) if set == *name => {}
        set => {
            return Err(format!(
                "`{program}` did not configure {name} as {key}, which is {}",
                set.as_deref().unwrap_or("unset")
            ));
        }
    }

    // gone while it was configured, which leaves only a preference for when it is back
    match shows(&graph, node) {
        true => Ok(()),
        false => Err(gone(ask)),
    }
}

fn gone(ask: &Ask) -> String {
    match ask {
        Ask::Volume(node, _) | Ask::Muted(node, _) | Ask::Route(node, _) => {
            format!("node {} is gone", node.id)
        }
        Ask::Default(device, _) => format!("{} is gone", device.name),
    }
}

// whether `node` is still the object at its id, as pw-dump prints the graph
fn shows(dump: &str, node: Node) -> bool {
    let mut shows = false;

    pipewire::prints(dump.as_bytes(), |objects| {
        shows |= objects.iter().map(Object).any(|object| {
            object.id() == Some(node.id)
                && object.kind() == Some(NODE)
                && object.serial() == Some(node.serial)
        });
    });

    shows
}

// the device `key` of the defaults' metadata names, as pw-dump prints the graph
fn configured(dump: &str, key: &str) -> Option<String> {
    let mut configured = None;

    pipewire::prints(dump.as_bytes(), |objects| {
        let metadata = objects.iter().filter(|object| {
            Object(object).kind() == Some(METADATA) && metadata_name(object) == Some(DEFAULTS)
        });

        for (entry, name) in metadata.flat_map(defaults) {
            if entry == key {
                configured = name;
            }
        }
    });

    configured
}

/*
 * what carries `ask` out: wpctl for a level, and for a default but a duplex device's, which wpctl
 * turns down and is configured by name, as wpctl would; pw-metadata for moving an app
 */
fn command(ask: &Ask) -> (&'static str, Vec<String>) {
    let wpctl = |args: &[&str]| (WPCTL, args.iter().map(|arg| arg.to_string()).collect());

    match ask {
        Ask::Volume(node, volume) => wpctl(&[
            "set-volume",
            &node.id.to_string(),
            &format!("{}%", volume.min(&100)),
        ]),
        Ask::Muted(node, muted) => wpctl(&[
            "set-mute",
            &node.id.to_string(),
            if *muted { "1" } else { "0" },
        ]),
        Ask::Route(stream, Some(output)) => (
            pipewire::SET_METADATA,
            [
                "-n",
                DEFAULTS,
                &stream.id.to_string(),
                TARGET,
                &output.serial.to_string(),
                "Spa:Id",
            ]
            .map(String::from)
            .to_vec(),
        ),
        Ask::Route(stream, None) => (
            pipewire::SET_METADATA,
            ["-n", DEFAULTS, "-d", &stream.id.to_string(), TARGET]
                .map(String::from)
                .to_vec(),
        ),
        Ask::Default(device, _) => match &device.choice {
            Choice::Node => wpctl(&["set-default", &device.node.id.to_string()]),
            Choice::Configured { key, name } => {
                let value = format!("{{ \"name\": {} }}", json::quote(name));
                let args = ["-n", DEFAULTS, "0", key, &value, "Spa:String:JSON"];

                (pipewire::SET_METADATA, args.map(String::from).to_vec())
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEAKER: u64 = 55;
    const MICROPHONE: u64 = 56;
    const HEADPHONES: u64 = 116;
    const DEFAULTS_ID: u64 = 40;

    // the node at `id`, its serial as `Node::of` has it
    fn node(id: u64, props: &str, volumes: &str, muted: bool) -> String {
        serialed(id, id + 1000, props, volumes, muted)
    }

    fn serialed(id: u64, serial: u64, props: &str, volumes: &str, muted: bool) -> String {
        format!(
            r#"  {{
    "id": {id},
    "type": "{NODE}",
    "info": {{
      "props": {{ "object.serial": {serial}, {props} }},
      "params": {{
        "Props": [
          {{ "device": "x" }},
          {{ "volume": 1.0, "mute": {muted}, "channelVolumes": [ {volumes} ] }}
        ]
      }}
    }}
  }}"#
        )
    }

    fn device(id: u64, class: &str, name: &str, description: &str, volumes: &str) -> String {
        let props = format!(
            r#""media.class": "{class}", "node.name": "{name}", "node.description": "{description}""#
        );

        node(id, &props, volumes, false)
    }

    fn defaults(entries: &[(&str, &str)]) -> String {
        let entries: Vec<_> = entries
            .iter()
            .map(|(key, name)| {
                format!(
                    r#"{{ "subject": 0, "key": "{key}", "type": "Spa:String:JSON", "value": {{ "name": "{name}" }} }}"#
                )
            })
            .collect();

        format!(
            r#"  {{
    "id": {DEFAULTS_ID},
    "type": "{METADATA}",
    "props": {{ "metadata.name": "default" }},
    "metadata": [ {} ]
  }}"#,
            entries.join(", ")
        )
    }

    fn print(objects: &[String]) -> String {
        format!("[\n{}\n]\n", objects.join(",\n"))
    }

    // this machine's graph as pw-dump first prints it
    fn machine() -> String {
        print(&[
            device(
                SPEAKER,
                "Audio/Sink",
                "alsa_output.analog",
                "Built-in Audio",
                "0.000343, 0.000343",
            ),
            device(
                MICROPHONE,
                "Audio/Source",
                "alsa_input.analog",
                "Built-in Microphone",
                "1.0, 1.0",
            ),
            device(
                HEADPHONES,
                "Audio/Sink",
                "bluez_output.1",
                "Moondrop",
                "0.046656, 0.046656",
            ),
            device(58, "Video/Source", "v4l2_input", "Camera", ""),
            defaults(&[
                ("default.configured.audio.sink", "alsa_output.usb"),
                (DEFAULT_OUTPUT, "bluez_output.1"),
                (DEFAULT_INPUT, "alsa_input.analog"),
            ]),
        ])
    }

    // what each print wrote, reading the defaults' metadata again as `whole` prints it
    fn rereading(prints: &[String], whole: Result<String, String>) -> Vec<Mixer> {
        let mut posts = Vec::new();
        let mut shown = Mixer::default();

        let mut reread = |id| {
            assert_eq!(id, DEFAULTS_ID);
            whole.clone()
        };

        let text = prints.concat();
        let lost = watch(text.as_bytes(), &mut reread, &mut shown, &mut |mixer| {
            posts.push(mixer.clone())
        });

        assert_eq!(lost.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(posts.last().cloned().unwrap_or_default(), shown);

        posts
    }

    // what each print wrote, where nothing reads the defaults' metadata again
    fn posts(prints: &[String]) -> Vec<Mixer> {
        rereading(prints, Err("not reread".into()))
    }

    fn level(volume: u8, muted: bool) -> Level {
        Level { volume, muted }
    }

    fn device_of(node: u64, name: &str, default: bool, volume: u8) -> Device {
        Device {
            node: Node::of(node),
            name: name.into(),
            default,
            level: level(volume, false),
            choice: Choice::Node,
        }
    }

    #[test]
    fn the_graph_parses_to_devices_by_name_with_their_defaults() {
        let posts = posts(&[machine()]);

        assert_eq!(
            posts,
            vec![Mixer {
                outputs: vec![
                    device_of(SPEAKER, "Built-in Audio", false, 7),
                    device_of(HEADPHONES, "Moondrop", true, 36),
                ],
                inputs: vec![device_of(MICROPHONE, "Built-in Microphone", true, 100)],
                streams: vec![],
            }]
        );
    }

    /*
     * what performing `ask` says while pw-dump prints `graph` at any id, and what it ran: nothing
     * unless the graph still shows its node
     */
    fn performed(ask: &Ask, graph: &str) -> (Result<(), String>, Vec<Vec<String>>) {
        let ran = std::cell::RefCell::new(Vec::new());

        let done = perform(
            ask,
            |program, args| {
                let mut line = vec![program.to_string()];
                line.extend(args.iter().map(|arg| arg.to_string()));
                ran.borrow_mut().push(line);
                Ok(())
            },
            |_| Ok(graph.into()),
        );

        (done, ran.into_inner())
    }

    fn playing(id: u64, serial: u64) -> String {
        let props = format!(
            r#""media.class": "Stream/Output/Audio", "node.name": "node{id}", "application.name": "pw-play""#
        );

        print(&[serialed(id, serial, &props, "1.0", false)])
    }

    // a stream gone and its id given to another, a level asked of it waiting meanwhile
    #[test]
    fn a_level_asked_of_a_node_gone_never_reaches_the_one_given_its_id() {
        let stream = Node::of(95);
        let after = playing(95, stream.again().serial);

        assert_eq!(
            posts(std::slice::from_ref(&after))[0].streams[0].node,
            stream.again()
        );

        for ask in [Ask::Volume(stream, 40), Ask::Muted(stream, true)] {
            assert_eq!(
                performed(&ask, &after),
                (Err("node 95 is gone".into()), vec![])
            );
            assert_eq!(
                performed(&ask, &print(&[])),
                (Err("node 95 is gone".into()), vec![])
            );
        }

        let still = playing(95, stream.serial);
        let ran = |ask| performed(&ask, &still).1.concat();

        assert_eq!(
            ran(Ask::Volume(stream, 140)),
            [WPCTL, "set-volume", "95", "100%"]
        );
        assert_eq!(
            ran(Ask::Muted(stream, true)),
            [WPCTL, "set-mute", "95", "1"]
        );
        assert_eq!(
            ran(Ask::Muted(stream, false)),
            [WPCTL, "set-mute", "95", "0"]
        );
    }

    // a sink or source gone and its id given to another, a switch to it waiting meanwhile
    #[test]
    fn a_default_asked_of_a_device_gone_never_reaches_the_one_given_its_id() {
        let microphone = device_of(MICROPHONE, "Built-in Microphone", false, 100);
        let replaced = print(&[serialed(
            MICROPHONE,
            microphone.node.again().serial,
            r#""media.class": "Audio/Source", "node.name": "alsa_input.usb""#,
            "1.0",
            false,
        )]);

        for direction in [Direction::Output, Direction::Input] {
            let ask = Ask::Default(microphone.clone(), direction);

            assert_eq!(
                performed(&ask, &replaced),
                (Err("Built-in Microphone is gone".into()), vec![])
            );
        }
    }

    // a stream moved to an output by the defaults' metadata, as pw-dump prints it
    #[test]
    fn a_moved_stream_names_its_output_by_serial_or_name_and_a_removal_clears_it() {
        let stream = |id: u64, serial: u64| {
            let props = format!(
                r#""media.class": "Stream/Output/Audio", "node.name": "node{id}", "application.name": "pw-play""#
            );

            serialed(id, serial, &props, "1.0", false)
        };
        let metadata = |entries: &str| {
            format!(
                r#"  {{ "id": {DEFAULTS_ID}, "type": "{METADATA}", "props": {{ "metadata.name": "default" }},
    "metadata": [ {entries} ] }}"#
            )
        };
        let moved = |subject: u64, value: &str| {
            format!(
                r#"{{ "subject": {subject}, "key": "target.object", "type": "Spa:Id", "value": {value} }}"#
            )
        };

        let machine = || {
            [
                device(
                    SPEAKER,
                    "Audio/Sink",
                    "alsa_output.analog",
                    "Built-in Audio",
                    "1.0, 1.0",
                ),
                device(
                    HEADPHONES,
                    "Audio/Sink",
                    "bluez_output.1",
                    "Moondrop",
                    "1.0, 1.0",
                ),
                stream(90, 1090),
                stream(91, 1091),
                stream(92, 1092),
            ]
        };
        let targets = |entries: &[String]| {
            let mut objects = machine().to_vec();
            objects.push(metadata(&entries.join(", ")));

            posts(&[print(&objects)])
                .pop()
                .unwrap()
                .streams
                .iter()
                .map(|stream| (stream.node.id, stream.target.map(|node| node.id)))
                .collect::<Vec<_>>()
        };

        // a serial, a name, an id that is no output and a stream moved nowhere, which a `-1` is
        assert_eq!(
            targets(&[
                moved(90, &format!("{}", 1000 + HEADPHONES)),
                moved(91, "\"alsa_output.analog\""),
                moved(92, "-1"),
                moved(93, "1000"),
            ]),
            [(90, Some(HEADPHONES)), (91, Some(SPEAKER)), (92, None)]
        );

        // an app moved to a gone output follows the default
        assert_eq!(
            targets(&[moved(90, "4242")]),
            [(90, None), (91, None), (92, None)]
        );

        // the defaults' own keys are for no stream
        assert_eq!(
            targets(&[format!(
                r#"{{ "subject": 0, "key": "target.object", "type": "Spa:Id", "value": {} }}"#,
                1000 + SPEAKER
            )]),
            [(90, None), (91, None), (92, None)]
        );
    }

    #[test]
    fn moving_an_app_runs_pw_metadata_only_while_both_nodes_are_there() {
        let stream = Node::of(90);
        let output = Node::of(SPEAKER);
        let graph = print(&[
            serialed(
                90,
                stream.serial,
                r#""media.class": "Stream/Output/Audio", "node.name": "n""#,
                "1.0",
                false,
            ),
            serialed(
                SPEAKER,
                output.serial,
                r#""media.class": "Audio/Sink", "node.name": "s""#,
                "1.0",
                false,
            ),
        ]);

        assert_eq!(
            performed(&Ask::Route(stream, Some(output)), &graph),
            (
                Ok(()),
                vec![vec![
                    "pw-metadata".to_string(),
                    "-n".into(),
                    "default".into(),
                    "90".into(),
                    "target.object".into(),
                    "1055".into(),
                    "Spa:Id".into(),
                ]]
            )
        );
        assert_eq!(
            performed(&Ask::Route(stream, None), &graph).1,
            [["pw-metadata", "-n", "default", "-d", "90", "target.object"]]
        );

        for ask in [
            Ask::Route(Node::of(91), None),
            Ask::Route(stream, Some(output.again())),
        ] {
            let (done, ran) = performed(&ask, &graph);

            assert!(done.is_err());
            assert!(ran.is_empty());
        }
    }

    #[test]
    fn percents_are_on_wpctls_scale() {
        assert_eq!(percent(0.125), 50);
        assert_eq!(percent(1.0), 100);
        assert_eq!(percent(0.0), 0);
        assert_eq!(percent(3.375), 150);
        assert_eq!(percent(1e9), u8::MAX);
    }
}
