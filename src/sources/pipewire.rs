//! `pw-dump --monitor`, shared across `audio` and `privacy` (ADR 0003, ADR 0011):
//! it prints PipeWire's graph, then every object that changes, so a reader blocks on its output and
//! wakes only when the graph does. What an object means stays with the Module reading it.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

use kanade_runtime::MutexExt;

use super::json::{self, Json};
use super::wake;
use crate::supervise;

// prints the PipeWire graph, and each change to it
pub const DUMP: &str = "pw-dump";

// what `wake::run` runs it with
pub const MONITOR: &[&str] = &["--monitor", "--no-colors"];

// sets one key of a metadata, like the defaults
pub const SET_METADATA: &str = "pw-metadata";

pub const NODE: &str = "PipeWire:Interface:Node";
pub const LINK: &str = "PipeWire:Interface:Link";
pub const METADATA: &str = "PipeWire:Interface:Metadata";

const TEXT_SHRINK_THRESHOLD: usize = 32 * 1024;
const TEXT_SHRINK_TARGET: usize = 16 * 1024;

fn clear_text(text: &mut String) {
    text.clear();
    if text.capacity() > TEXT_SHRINK_THRESHOLD {
        text.shrink_to(TEXT_SHRINK_TARGET);
    }
}

/*
 * hands `print` the objects of each print until the output ends, and says why it ended. Each print
 * is a JSON array whose closing bracket alone on a line ends it, the objects inside being indented
 */
pub fn prints(lines: impl BufRead, mut print: impl FnMut(&[Json])) -> io::Error {
    let mut text = String::new();

    for line in lines.lines() {
        let line = match line {
            Ok(line) => line,
            Err(error) => return error,
        };

        text.push_str(&line);
        text.push('\n');

        if line != "]" {
            continue;
        }

        // a print this reader cannot follow is skipped, the next one still counts
        let Some(objects) = json::parse(&text) else {
            eprintln!("kanade: skipped a pw-dump print that is not JSON");
            clear_text(&mut text);
            continue;
        };

        clear_text(&mut text);
        print(json::array(&objects).unwrap_or_default());
    }

    io::ErrorKind::UnexpectedEof.into()
}

// keeps only Node, Link, Metadata, and removal (`info: null` or missing) objects used by `audio` and `privacy`
pub fn relevant(object: &Json) -> bool {
    let parsed = Object(object);

    parsed.removed()
        || object.get("info").is_none()
        || matches!(parsed.kind(), Some(NODE | LINK | METADATA))
}

pub(super) enum BatchEvent {
    Objects(Arc<Vec<Json>>),
    Lost,
    Error(String),
}

struct Hub {
    started: bool,
    connected: bool,
    snapshot: Option<HashMap<u64, Json>>,
    partial_metadata: Option<HashSet<u64>>,
    error: Option<String>,
    subscribers: Vec<Sender<BatchEvent>>,
}

impl Hub {
    fn clear_snapshot(&mut self) {
        self.snapshot = None;
        self.partial_metadata = None;
    }
}

static HUB: Mutex<Hub> = Mutex::new(Hub {
    started: false,
    connected: false,
    snapshot: None,
    partial_metadata: None,
    error: None,
    subscribers: Vec::new(),
});

pub(super) fn follow(mut handle: impl FnMut(Option<&[Json]>)) -> Option<String> {
    let recv = subscribe();

    while let Ok(event) = recv.recv() {
        match event {
            BatchEvent::Objects(objects) => handle(Some(&objects)),
            BatchEvent::Lost => handle(None),
            BatchEvent::Error(why) => return Some(why),
        }
    }

    None
}

fn subscribe() -> Receiver<BatchEvent> {
    let (send, recv) = mpsc::channel();

    let should_spawn = {
        let mut hub = HUB.locked();

        if let Some(error) = &hub.error {
            let _ = send.send(BatchEvent::Error(error.clone()));
            return recv;
        }

        if hub.connected
            && let Some(snapshot) = &hub.snapshot
            && !snapshot.is_empty()
        {
            let initial = initial_batch(snapshot, hub.partial_metadata.as_ref());
            let _ = send.send(BatchEvent::Objects(Arc::new(initial)));
        }

        hub.subscribers.push(send);
        let should_spawn = !hub.started;
        if should_spawn {
            hub.started = true;
        }
        should_spawn
    };

    if should_spawn {
        supervise::spawn_once("pipewire", run);
    }

    recv
}

fn run() {
    {
        let mut hub = HUB.locked();
        hub.clear_snapshot();
        if hub.connected {
            hub.connected = false;
            hub.subscribers
                .retain(|send| send.send(BatchEvent::Lost).is_ok());
        }
    }

    let stop = wake::Stop::default();

    let error = wake::run(DUMP, MONITOR, &stop, |output| {
        {
            let mut hub = HUB.locked();
            hub.connected = true;
            hub.clear_snapshot();
        }

        let lost = prints(output, |objects| {
            let filtered: Vec<Json> = objects
                .iter()
                .filter(|object| relevant(object))
                .cloned()
                .collect();

            if filtered.is_empty() {
                return;
            }

            let batch = Arc::new(filtered);
            let mut hub = HUB.locked();
            let Hub {
                snapshot,
                partial_metadata,
                subscribers,
                ..
            } = &mut *hub;
            let snapshot = snapshot.get_or_insert_with(HashMap::new);
            let partial_metadata = partial_metadata.get_or_insert_with(HashSet::new);
            update_snapshot(snapshot, partial_metadata, &batch);
            subscribers.retain(|send| send.send(BatchEvent::Objects(Arc::clone(&batch))).is_ok());
        });

        {
            let mut hub = HUB.locked();
            hub.connected = false;
            hub.clear_snapshot();
            hub.subscribers
                .retain(|send| send.send(BatchEvent::Lost).is_ok());
        }

        lost
    });

    let Some(error) = error else { return };
    let why = error.to_string();

    let mut hub = HUB.locked();
    hub.connected = false;
    hub.clear_snapshot();
    hub.error = Some(why.clone());
    hub.subscribers
        .retain(|send| send.send(BatchEvent::Error(why.clone())).is_ok());
}

fn initial_batch(
    snapshot: &HashMap<u64, Json>,
    partial_metadata: Option<&HashSet<u64>>,
) -> Vec<Json> {
    let mut initial = Vec::with_capacity(snapshot.len() + partial_metadata.map_or(0, HashSet::len));

    for (&id, object) in snapshot {
        initial.push(object.clone());
        if partial_metadata.is_some_and(|partial| partial.contains(&id)) {
            initial.push(object.clone());
        }
    }

    initial
}

fn update_snapshot(
    snapshot: &mut HashMap<u64, Json>,
    partial_metadata: &mut HashSet<u64>,
    objects: &[Json],
) {
    for object in objects {
        let parsed = Object(object);
        let Some(id) = parsed.id() else {
            continue;
        };

        if parsed.removed() || (object.get("info").is_none() && parsed.kind() != Some(METADATA)) {
            snapshot.remove(&id);
            partial_metadata.remove(&id);
        } else if matches!(parsed.kind(), Some(NODE | LINK | METADATA)) {
            if parsed.kind() == Some(METADATA) && snapshot.contains_key(&id) {
                partial_metadata.insert(id);
            }
            snapshot.insert(id, object.clone());
        }
    }
}

// an object as pw-dump prints it
pub struct Object<'a>(pub &'a Json);

impl Object<'_> {
    // ids are unique across types
    pub fn id(&self) -> Option<u64> {
        self.0.get("id").and_then(Json::as_u64)
    }

    // removed objects print only their id and a null info, naming no type
    pub fn removed(&self) -> bool {
        self.0.get("info") == Some(&Json::Null)
    }

    pub fn kind(&self) -> Option<&str> {
        self.0.get("type").and_then(Json::as_str)
    }

    pub fn info(&self) -> Option<&Json> {
        self.0.get("info").filter(|info| **info != Json::Null)
    }

    // a text property of a node
    pub fn prop(&self, key: &str) -> Option<&str> {
        self.info()?.get("props")?.get(key)?.as_str()
    }

    // the serial PipeWire gives the object, which unlike its id it never gives another; printed as
    // a number, or as text by older pw-dump
    pub fn serial(&self) -> Option<u64> {
        let serial = self.info()?.get("props")?.get("object.serial")?;

        serial.as_u64().or_else(|| serial.as_str()?.parse().ok())
    }

    // a property of a node that is true, not false or missing
    pub fn flag(&self, key: &str) -> bool {
        let flag = || self.info()?.get("props")?.get(key)?.as_bool();

        flag() == Some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(text: &str) -> (Vec<Vec<u64>>, io::ErrorKind) {
        let mut prints = Vec::new();

        let lost = super::prints(text.as_bytes(), |objects| {
            prints.push(
                objects
                    .iter()
                    .filter_map(|object| Object(object).id())
                    .collect(),
            )
        });

        (prints, lost.kind())
    }

    #[test]
    fn each_print_ends_at_its_closing_bracket() {
        let text = "[\n  {\n    \"id\": 1\n  },\n  {\n    \"id\": 2\n  }\n]\n[\n  {\n    \"id\": 3\n  }\n]\n";

        assert_eq!(
            ids(text),
            (vec![vec![1, 2], vec![3]], io::ErrorKind::UnexpectedEof)
        );
    }

    #[test]
    fn a_print_that_is_not_json_is_skipped() {
        let text = "[\n  {\n]\n[\n  {\n    \"id\": 3\n  }\n]\n";

        assert_eq!(ids(text).0, vec![vec![3]]);
    }

    #[test]
    fn only_a_null_info_is_a_removal() {
        let removed = json::parse(r#"{"id": 4, "info": null}"#).unwrap();
        let metadata = json::parse(r#"{"id": 4, "type": "x", "metadata": []}"#).unwrap();

        assert!(Object(&removed).removed());
        assert!(!Object(&metadata).removed());
    }

    #[test]
    fn filters_to_nodes_links_metadata_and_removals() {
        let node =
            json::parse(r#"{"id": 1, "type": "PipeWire:Interface:Node", "info": {}}"#).unwrap();
        let link =
            json::parse(r#"{"id": 2, "type": "PipeWire:Interface:Link", "info": {}}"#).unwrap();
        let metadata =
            json::parse(r#"{"id": 3, "type": "PipeWire:Interface:Metadata", "metadata": []}"#)
                .unwrap();
        let port =
            json::parse(r#"{"id": 4, "type": "PipeWire:Interface:Port", "info": {}}"#).unwrap();
        let device =
            json::parse(r#"{"id": 5, "type": "PipeWire:Interface:Device", "info": {}}"#).unwrap();
        let removed = json::parse(r#"{"id": 1, "info": null}"#).unwrap();
        let missing_info = json::parse(r#"{"id": 2}"#).unwrap();

        assert!(relevant(&node));
        assert!(relevant(&link));
        assert!(relevant(&metadata));
        assert!(!relevant(&port));
        assert!(!relevant(&device));
        assert!(relevant(&removed));
        assert!(relevant(&missing_info));

        let mut snapshot = HashMap::new();
        let mut partial_metadata = HashSet::new();
        update_snapshot(
            &mut snapshot,
            &mut partial_metadata,
            &[node, link, metadata, port, device],
        );
        assert_eq!(snapshot.len(), 3);
        assert!(snapshot.contains_key(&1));
        assert!(snapshot.contains_key(&2));
        assert!(snapshot.contains_key(&3));
        assert!(partial_metadata.is_empty());

        update_snapshot(
            &mut snapshot,
            &mut partial_metadata,
            &[removed, missing_info],
        );
        assert_eq!(snapshot.len(), 1);
        assert!(snapshot.contains_key(&3));
    }

    #[test]
    fn partial_metadata_delta_replays_twice_so_audio_rereads_defaults() {
        let initial_metadata = json::parse(
            r#"{"id": 3, "type": "PipeWire:Interface:Metadata", "props": {"metadata.name": "default"}, "metadata": [{"subject": 0, "key": "default.audio.sink", "value": {"name": "a"}}, {"subject": 0, "key": "default.audio.source", "value": {"name": "b"}}]}"#,
        )
        .unwrap();
        let delta_metadata = json::parse(
            r#"{"id": 3, "type": "PipeWire:Interface:Metadata", "props": {"metadata.name": "default"}, "metadata": [{"subject": 0, "key": "default.audio.sink", "value": {"name": "c"}}]}"#,
        )
        .unwrap();
        let removed_metadata = json::parse(r#"{"id": 3, "info": null}"#).unwrap();

        let mut snapshot = HashMap::new();
        let mut partial_metadata = HashSet::new();

        update_snapshot(&mut snapshot, &mut partial_metadata, &[initial_metadata]);
        assert!(!partial_metadata.contains(&3));
        assert_eq!(initial_batch(&snapshot, Some(&partial_metadata)).len(), 1);

        update_snapshot(&mut snapshot, &mut partial_metadata, &[delta_metadata]);
        assert!(partial_metadata.contains(&3));
        let replayed = initial_batch(&snapshot, Some(&partial_metadata));
        assert_eq!(
            replayed
                .iter()
                .filter(|object| Object(object).id() == Some(3))
                .count(),
            2
        );

        update_snapshot(&mut snapshot, &mut partial_metadata, &[removed_metadata]);
        assert!(!partial_metadata.contains(&3));
        assert!(initial_batch(&snapshot, Some(&partial_metadata)).is_empty());
    }
}
