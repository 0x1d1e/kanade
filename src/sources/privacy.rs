//! Microphone, camera and screen capture for the privacy cluster (ADR 0005): what captures now,
//! never an Activity. The microphone and camera come from PipeWire here (ADR 0003), screen casts
//! from the island's niri stream (`niri.rs`), each writing its half of `Privacy`.
//!
//! PipeWire is the only place that knows: the portal has no signal for a microphone, and apps
//! outside a sandbox skip it. This follows `pw-dump --monitor` (`pipewire.rs`) on its own, apart
//! from `audio`, so it wakes only when the graph does. An app capturing is a
//! stream node with an active link from a source node; a link still negotiating or paused moves
//! nothing. A camera an app opens directly (`/dev/video*`) bypasses PipeWire and is not seen.

use std::collections::{BTreeSet, HashMap};
#[cfg(test)]
use std::io::{self, BufRead};
use std::thread;

use kanade_runtime::service::Service;

use super::json::Json;
use super::niri::{self, Acted, Niri, Target};
use super::pipewire::{self, LINK, NODE, Object};
use crate::supervise;

// what captures now, as the privacy cluster and the Controls Surface show it
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Privacy {
    // none while no app captures from a microphone or a camera
    pub sensors: Option<Sensors>,

    // what the casts niri has capture, paused ones included; niri says
    // what, a window or an output, never whose, so a cast is never a "Recording" or "Sharing"
    pub casts: BTreeSet<Target>,

    // the sessions of the PipeWire ones, which niri can stop; none of a wlr-screencopy cast
    pub sessions: BTreeSet<u64>,

    // every cast has stopped streaming frames, like OBS on another scene; the dots stay, as the
    // cast is still open and can resume
    pub paused: bool,
}

impl Privacy {
    pub fn casting(&self) -> bool {
        !self.casts.is_empty()
    }

    pub fn any(&self) -> bool {
        self.sensors.is_some() || self.casting()
    }
}

impl Service for Privacy {
    fn new() -> Self {
        Privacy::default()
    }

    fn listen() {}
}

// a watcher of `Niri`: what screen casts capture; the same again changes nothing
pub fn follow_casts() {
    let (casts, sessions, paused) = {
        let niri = Niri::read();

        (
            niri.seen.casts.clone(),
            niri.seen.sessions.clone(),
            niri.seen.paused,
        )
    };
    let mut privacy = Privacy::write();

    if privacy.casts == casts && privacy.sessions == sessions && privacy.paused == paused {
        privacy.quiet();
    } else {
        privacy.casts = casts;
        privacy.sessions = sessions;
        privacy.paused = paused;
    }
}

/*
 * asks niri to stop the PipeWire casts, on a thread of their own, as niri may take seconds to
 * answer; a screen share ends when its portal session does. A refusal, as from a niri without the
 * action, is logged and leaves the cast as it was; an answer niri never gave is logged as unknown,
 * the cast maybe stopped, and not asked again, as the privacy dots say what is still captured
 */
pub fn stop_sharing(sessions: &BTreeSet<u64>) {
    for &session in sessions {
        thread::spawn(move || match niri::stop(session) {
            Ok(Acted::Done) => {}
            Ok(Acted::Unknown(why)) => eprintln!(
                "kanade: niri gave no clear answer to stopping a cast ({why}); it may be stopped, check the privacy dots"
            ),
            Err(error) => eprintln!("kanade: niri did not stop a cast ({error})"),
        });
    }
}

// the microphone or camera an app captures from, at least one of them
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sensors {
    pub microphone: bool,
    pub camera: bool,

    // the apps capturing, by the name they give, sorted; may be empty
    pub apps: Vec<String>,
}

// a node as far as capture goes
#[derive(Debug)]
struct Node {
    // like Audio/Source or Stream/Input/Audio
    class: String,

    // the app it belongs to, or the node's own name when it gives none
    app: Option<String>,

    // a level meter like pavucontrol's, which reads a source without capturing it
    monitor: bool,
}

impl Node {
    fn microphone(&self) -> bool {
        self.class == "Audio/Source" || self.class.starts_with("Audio/Source/")
    }

    fn camera(&self) -> bool {
        self.class == "Video/Source" || self.class.starts_with("Video/Source/")
    }

    fn captures(&self) -> bool {
        self.class.starts_with("Stream/Input/") && !self.monitor
    }
}

// PipeWire's graph, as far as nodes and the links between them go
#[derive(Debug, Default)]
struct Graph {
    nodes: HashMap<u64, Node>,

    // output node to input node, by link id, of the links media flows over; a link per channel, so
    // one capture has several
    links: HashMap<u64, (u64, u64)>,
}

impl Graph {
    // one object as pw-dump prints it; without info it was removed
    fn apply(&mut self, object: &Json) {
        let object = Object(object);

        let Some(id) = object.id() else {
            return;
        };

        // ids are unique across types, and the removal names none
        self.nodes.remove(&id);
        self.links.remove(&id);

        let Some(info) = object.info() else {
            return;
        };

        match object.kind() {
            Some(NODE) => {
                let text = |key| object.prop(key).map(String::from);

                if let Some(class) = text("media.class") {
                    self.nodes.insert(
                        id,
                        Node {
                            class,
                            app: text("application.name").or_else(|| text("node.name")),
                            monitor: object.flag("stream.monitor"),
                        },
                    );
                }
            }
            // a link is negotiating before it is active and paused while its nodes stop, both
            // moving nothing
            Some(LINK) if info.get("state").and_then(Json::as_str) == Some("active") => {
                let node = |key| info.get(key).and_then(Json::as_u64);

                if let (Some(output), Some(input)) = (node("output-node-id"), node("input-node-id"))
                {
                    self.links.insert(id, (output, input));
                }
            }
            _ => {}
        }
    }

    // none while nothing captures
    fn sensors(&self) -> Option<Sensors> {
        let mut microphone = false;
        let mut camera = false;
        let mut apps = BTreeSet::new();

        for (output, input) in self.links.values() {
            let (Some(source), Some(stream)) = (self.nodes.get(output), self.nodes.get(input))
            else {
                continue;
            };

            if !stream.captures() || !(source.microphone() || source.camera()) {
                continue;
            }

            microphone |= source.microphone();
            camera |= source.camera();
            apps.extend(stream.app.clone());
        }

        (microphone || camera).then(|| Sensors {
            microphone,
            camera,
            apps: apps.into_iter().collect(),
        })
    }
}

// runs on its own thread for good; without pw-dump there is no microphone or camera indicator
pub fn follow() {
    // kept across a run that panicked, so the next one clears what no longer captures
    let mut shown = None;
    let mut graph = Graph::default();

    let error = pipewire::follow(|batch| match batch {
        Some(objects) => apply_batch(&mut graph, objects, &mut shown, &mut show),
        None => {
            graph = Graph::default();

            // nobody can say any more whether something captures
            if shown.take().is_some() {
                show(None);
            }
        }
    });

    // nothing stops it
    let Some(error) = error else { return };

    let why = format!("cannot run pw-dump ({error}), no microphone or camera indicator");

    eprintln!("kanade: {why}");
    supervise::stopped("privacy", why);
}

// follows pw-dump until its output ends, writing what changes the Sensors, so the graph changing
// otherwise wakes nothing; returns why it ended
#[cfg(test)]
fn watch(
    lines: impl BufRead,
    shown: &mut Option<Sensors>,
    show: &mut impl FnMut(Option<&Sensors>),
) -> io::Error {
    let mut graph = Graph::default();

    pipewire::prints(lines, |objects| {
        apply_batch(&mut graph, objects, shown, show);
    })
}

fn apply_batch(
    graph: &mut Graph,
    objects: &[Json],
    shown: &mut Option<Sensors>,
    show: &mut impl FnMut(Option<&Sensors>),
) {
    for object in objects {
        graph.apply(object);
    }

    let sensors = graph.sensors();

    if sensors != *shown {
        show(sensors.as_ref());
        *shown = sensors;
    }
}

fn show(sensors: Option<&Sensors>) {
    Privacy::write().sensors = sensors.cloned();
}

#[cfg(test)]
mod tests {
    use super::*;

    const MICROPHONE: u64 = 56;
    const CAMERA: u64 = 58;
    const SPEAKER: u64 = 55;

    fn node(id: u64, class: &str, app: Option<&str>, monitor: bool) -> String {
        let app = app.map_or_else(String::new, |app| {
            format!(r#""application.name": "{app}","#)
        });

        format!(
            r#"  {{
    "id": {id},
    "type": "{NODE}",
    "info": {{
      "state": "running",
      "props": {{
        {app}
        "node.name": "node{id}",
        "media.class": "{class}",
        "stream.monitor": {monitor}
      }}
    }}
  }}"#
        )
    }

    fn link(id: u64, output: u64, input: u64) -> String {
        link_in(id, output, input, "active")
    }

    fn link_in(id: u64, output: u64, input: u64, state: &str) -> String {
        format!(
            r#"  {{
    "id": {id},
    "type": "{LINK}",
    "info": {{
      "output-node-id": {output},
      "input-node-id": {input},
      "state": "{state}"
    }}
  }}"#
        )
    }

    fn removed(id: u64) -> String {
        format!("  {{\n    \"id\": {id},\n    \"info\": null\n  }}")
    }

    fn print(objects: &[String]) -> String {
        format!("[\n{}\n]\n", objects.join(",\n"))
    }

    // the devices of this machine, nothing capturing
    fn devices() -> String {
        print(&[
            node(SPEAKER, "Audio/Sink", None, false),
            node(MICROPHONE, "Audio/Source", None, false),
            node(CAMERA, "Video/Source", None, false),
        ])
    }

    fn capture(stream: u64, class: &str, app: &str, source: u64) -> String {
        print(&[
            node(stream, &format!("Stream/Input/{class}"), Some(app), false),
            link(stream + 100, source, stream),
            link(stream + 200, source, stream),
        ])
    }

    // what each print posted, and what shows at the end
    fn posts(prints: &[String]) -> Vec<Option<Sensors>> {
        let mut posts = Vec::new();
        let mut shown = None;

        let text = prints.concat();
        let lost = watch(text.as_bytes(), &mut shown, &mut |sensors| {
            posts.push(sensors.cloned())
        });

        assert_eq!(lost.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(posts.last().cloned().flatten(), shown);

        posts
    }

    fn sensors(microphone: bool, camera: bool, apps: &[&str]) -> Option<Sensors> {
        Some(Sensors {
            microphone,
            camera,
            apps: apps.iter().map(|app| app.to_string()).collect(),
        })
    }

    #[test]
    fn devices_alone_post_nothing() {
        assert_eq!(posts(&[devices()]), vec![]);
    }

    #[test]
    fn an_app_capturing_the_microphone_posts_until_it_stops() {
        let posts = posts(&[
            devices(),
            capture(74, "Audio", "Firefox", MICROPHONE),
            print(&[removed(174), removed(274)]),
            print(&[removed(74)]),
        ]);

        assert_eq!(posts, vec![sensors(true, false, &["Firefox"]), None]);
    }

    #[test]
    fn a_camera_joining_reposts_with_both_and_every_app() {
        let posts = posts(&[
            devices(),
            capture(74, "Audio", "Firefox", MICROPHONE),
            capture(80, "Video", "Chromium", CAMERA),
        ]);

        assert_eq!(
            posts,
            vec![
                sensors(true, false, &["Firefox"]),
                sensors(true, true, &["Chromium", "Firefox"]),
            ]
        );
    }

    // its node comes before its links, so nothing captures until they do
    #[test]
    fn a_stream_without_links_captures_nothing() {
        let posts = posts(&[
            devices(),
            print(&[node(74, "Stream/Input/Audio", Some("pw-record"), false)]),
        ]);

        assert_eq!(posts, vec![]);
    }

    #[test]
    fn level_meters_and_desktop_audio_capture_no_sensor() {
        let posts = posts(&[
            devices(),
            print(&[
                node(74, "Stream/Input/Audio", Some("pavucontrol"), true),
                link(174, MICROPHONE, 74),
                node(75, "Stream/Input/Audio", Some("OBS"), false),
                link(175, SPEAKER, 75),
            ]),
        ]);

        assert_eq!(posts, vec![]);
    }

    #[test]
    fn a_virtual_microphone_counts_and_a_stream_without_app_gives_its_node_name() {
        let posts = posts(&[
            print(&[node(60, "Audio/Source/Virtual", None, false)]),
            print(&[
                node(74, "Stream/Input/Audio", None, false),
                link(174, 60, 74),
            ]),
        ]);

        assert_eq!(posts, vec![sensors(true, false, &["node74"])]);
    }

    #[test]
    fn the_same_app_twice_is_named_once() {
        let posts = posts(&[
            devices(),
            print(&[
                node(74, "Stream/Input/Audio", Some("Firefox"), false),
                link(174, MICROPHONE, 74),
                node(75, "Stream/Input/Audio", Some("Firefox"), false),
                link(175, MICROPHONE, 75),
            ]),
        ]);

        assert_eq!(posts, vec![sensors(true, false, &["Firefox"])]);
    }

    // the stream's state and links change while it captures, the island hears nothing of it
    #[test]
    fn changes_that_keep_the_sensors_post_nothing_more() {
        let posts = posts(&[
            devices(),
            capture(74, "Audio", "Firefox", MICROPHONE),
            capture(74, "Audio", "Firefox", MICROPHONE),
            print(&[removed(174)]),
        ]);

        assert_eq!(posts, vec![sensors(true, false, &["Firefox"])]);
    }

    #[test]
    fn a_print_that_is_not_json_is_skipped() {
        let posts = posts(&[
            devices(),
            "[\n  {\n]\n".into(),
            capture(74, "Audio", "Firefox", MICROPHONE),
        ]);

        assert_eq!(posts, vec![sensors(true, false, &["Firefox"])]);
    }

    // links as PipeWire makes them for a capture, then as the app pauses and resumes it
    fn capture_in(state: &str) -> String {
        print(&[
            link_in(174, MICROPHONE, 74, state),
            link_in(274, MICROPHONE, 74, state),
        ])
    }

    fn stream() -> String {
        print(&[node(74, "Stream/Input/Audio", Some("Firefox"), false)])
    }

    #[test]
    fn only_active_links_capture() {
        for state in [
            "init",
            "negotiating",
            "allocating",
            "paused",
            "error",
            "unlinked",
        ] {
            let posts = posts(&[devices(), stream(), capture_in(state)]);

            assert_eq!(posts, vec![], "{state}");
        }
    }

    #[test]
    fn a_capture_shows_while_active() {
        let posts = posts(&[
            devices(),
            stream(),
            capture_in("negotiating"),
            capture_in("active"),
            capture_in("paused"),
            capture_in("active"),
        ]);

        let firefox = sensors(true, false, &["Firefox"]);
        assert_eq!(posts, vec![firefox.clone(), None, firefox]);
    }

    #[test]
    fn a_capture_shows_while_one_of_its_links_is_active() {
        let posts = posts(&[
            devices(),
            stream(),
            capture_in("active"),
            print(&[link_in(174, MICROPHONE, 74, "paused")]),
        ]);

        assert_eq!(posts, vec![sensors(true, false, &["Firefox"])]);
    }
}
