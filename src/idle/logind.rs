//! Whether logind lists an idle inhibitor, as `systemd-inhibit --what=idle` takes: its
//! `BlockInhibited` naming `idle`, followed over the shared system bus whose match rule names the
//! manager's properties. Until logind says, and while it cannot be followed, it is unknown, which
//! inhibits nothing: an idle lock lost to a wrong guess is worse than one an inhibitor would have
//! held.

use std::sync::Mutex;

use kanade_runtime::MutexExt;
use zbus::MatchRule;

use crate::bus::{Bus, SignalEvent, Value};

const LOGIND: &str = "org.freedesktop.login1";
const PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

static INHIBITED: Mutex<Option<bool>> = Mutex::new(None);

// whether logind lists an idle inhibitor, none while unknown
pub fn inhibited() -> Option<bool> {
    *INHIBITED.locked()
}

fn set(inhibited: Option<bool>) {
    let changed = std::mem::replace(&mut *INHIBITED.locked(), inhibited) != inhibited;

    if changed {
        super::look();
    }
}

// runs on its own thread for good
pub fn follow() {
    // subscribed before it is read, so no change falls between
    let rule = format!(
        "type='signal',sender='{LOGIND}',path='{PATH}',interface='{PROPERTIES}',\
         member='PropertiesChanged',arg0='{MANAGER}'"
    );
    let rule = MatchRule::try_from(rule.as_str()).expect("valid logind match rule");
    let signals = Bus::system().signals_matching_with_reconnect(rule.into_owned());

    read();

    // read again on any change, since one may only say `BlockInhibited` was invalidated
    for event in signals {
        match event {
            SignalEvent::Disconnected => set(None),
            SignalEvent::Reconnected | SignalEvent::Signal(_) => read(),
        }
    }

    set(None);
}

// a logind that does not answer is unknown
fn read() {
    let blocked = match Bus::system().property(LOGIND, PATH, MANAGER, "BlockInhibited") {
        Value::Text(blocked) => Some(idle(&blocked)),
        _ => None,
    };

    set(blocked);
}

// `BlockInhibited` is what is inhibited, joined by colons, like "idle:handle-power-key"
fn idle(blocked: &str) -> bool {
    blocked.split(':').any(|what| what == "idle")
}

#[cfg(test)]
mod tests {
    use super::*;

    // parses logind's outside input: only `idle` itself inhibits idle
    #[test]
    fn only_idle_in_the_list_inhibits() {
        assert!(idle("idle"));
        assert!(idle("sleep:idle:handle-lid-switch"));
        assert!(!idle("handle-power-key"));
        assert!(!idle("idle-like"));
        assert!(!idle(""));
    }
}
