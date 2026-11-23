//! D-Bus calls, properties, signals and incoming method calls over zbus (ADR 0027 step 1).
//!
//! A bus that cannot be reached, a program that is not running or a reply of the wrong kind all
//! answer with nothing rather than an error: a missing player or network service is normal, and
//! a view shows the empty value.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError, TrySendError};
use std::sync::{Arc, Condvar, LazyLock, Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};

use zbus::blocking::{Connection, MessageIterator};
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::message::Type;
use zbus::names::BusName;
use zbus::zvariant::{ObjectPath, Structure, StructureBuilder, Value as Variant};
use zbus::{MatchRule, Message, OwnedMatchRule};

use crate::supervise;

const RETRY_INITIAL: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(30);
const DBUS_NAME: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const SIGNAL_CHANNEL_CAPACITY: usize = 256;

static SESSION: LazyLock<Manager> =
    LazyLock::new(|| Manager::new(Connection::session, "session bus"));
static SYSTEM: LazyLock<Manager> = LazyLock::new(|| Manager::new(Connection::system, "system bus"));

type Connector = fn() -> zbus::Result<Connection>;
type SignalCallback = Box<dyn FnMut(SignalEvent) -> bool + Send>;

struct Manager {
    connector: Connector,
    reader_name: &'static str,
    state: Mutex<ManagerState>,
    reader_once: Once,
    demuxer: Demuxer,
}

struct ManagerState {
    connection: Option<Connection>,
    generation: u64,
    failures: u32,
    retry_at: Option<Instant>,
}

struct Demuxer {
    // Serializes AddMatch / RemoveMatch / GetNameOwner calls without blocking signal matching.
    match_lock: Mutex<()>,
    inner: Mutex<DemuxState>,
    ready_cond: Condvar,
    has_tracked_owners: AtomicBool,
}

struct DemuxState {
    ready: bool,
    active: Option<(Connection, u64)>,
    rules: HashMap<OwnedMatchRule, RuleState>,
    owners: HashMap<String, OwnerEntry>,
    subscribers: HashMap<u64, Subscriber>,
    next_id: u64,
}

struct RuleState {
    count: usize,
    added_on: Option<u64>,
}

struct OwnerEntry {
    count: usize,
    owner: Option<String>,
    owner_rule: OwnedMatchRule,
}

struct Subscriber {
    rule: OwnedMatchRule,
    notify_lifecycle: bool,
    notified_gen: Option<u64>,
    slot: Arc<SubscriberSlot>,
}

struct SubscriberSlot {
    alive: Arc<AtomicBool>,
    cb: Mutex<Option<SignalCallback>>,
}

/// Keeps a [`Bus::watch_signals`] subscription active until dropped.
pub struct SignalGuard {
    manager: &'static Manager,
    id: u64,
    alive: Arc<AtomicBool>,
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.manager.remove_subscribers(&[self.id]);
    }
}

impl Demuxer {
    fn new() -> Self {
        Self {
            match_lock: Mutex::new(()),
            inner: Mutex::new(DemuxState {
                ready: false,
                active: None,
                rules: HashMap::new(),
                owners: HashMap::new(),
                subscribers: HashMap::new(),
                next_id: 1,
            }),
            ready_cond: Condvar::new(),
            has_tracked_owners: AtomicBool::new(false),
        }
    }
}

impl Manager {
    fn new(connector: Connector, reader_name: &'static str) -> Self {
        Self {
            connector,
            reader_name,
            state: Mutex::new(ManagerState {
                connection: None,
                generation: 0,
                failures: 0,
                retry_at: None,
            }),
            reader_once: Once::new(),
            demuxer: Demuxer::new(),
        }
    }

    fn connection(&self) -> Option<(Connection, u64)> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(connection) = &state.connection {
            if !connection.is_closed() {
                return Some((connection.clone(), state.generation));
            }
            state.connection = None;
            state.generation = state.generation.wrapping_add(1);
            Self::schedule_retry(&mut state, Instant::now());
        }
        let now = Instant::now();
        if state.retry_at.is_some_and(|at| now < at) {
            return None;
        }
        match (self.connector)() {
            Ok(connection) => {
                state.generation = state.generation.wrapping_add(1);
                state.connection = Some(connection.clone());
                state.failures = 0;
                state.retry_at = None;
                Some((connection, state.generation))
            }
            Err(_) => {
                Self::schedule_retry(&mut state, now);
                None
            }
        }
    }

    fn schedule_retry(state: &mut ManagerState, now: Instant) {
        state.failures = state.failures.saturating_add(1);
        let shift = state.failures.saturating_sub(1).min(31);
        let delay = RETRY_INITIAL.saturating_mul(1_u32 << shift).min(RETRY_MAX);
        state.retry_at = Some(now + delay);
    }

    fn disconnected(&self, generation: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.generation == generation && state.connection.is_some() {
            state.connection = None;
            state.generation = state.generation.wrapping_add(1);
            Self::schedule_retry(&mut state, Instant::now());
        }
    }

    fn wait_for_retry(&self) {
        let wait = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state
                .retry_at
                .map(|at| at.saturating_duration_since(Instant::now()))
                .filter(|wait| !wait.is_zero())
                .unwrap_or(RETRY_INITIAL)
        };
        thread::sleep(wait);
    }

    fn ensure_reader(&'static self) {
        self.reader_once.call_once(|| {
            supervise::spawn(self.reader_name, move || self.read_signals());
        });

        let state = self
            .demuxer
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _state = self
            .demuxer
            .ready_cond
            .wait_while(state, |state| !state.ready)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }

    fn watch_signals(
        &'static self,
        rule: MatchRule<'static>,
        notify_lifecycle: bool,
        on_event: SignalCallback,
    ) -> SignalGuard {
        self.ensure_reader();

        let owned_rule = OwnedMatchRule::from(rule);
        let tracked_sender = well_known_tracked_sender(&owned_rule);
        let alive = Arc::new(AtomicBool::new(true));

        let _match_guard = self
            .demuxer
            .match_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let (id, active, need_rule, owner_setup) = {
            let mut state = self
                .demuxer
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            let id = state.next_id;
            state.next_id = state.next_id.wrapping_add(1);
            let active = state.active.clone();
            let active_gen = active.as_ref().map(|(_, generation)| *generation);

            state.subscribers.insert(
                id,
                Subscriber {
                    rule: owned_rule.clone(),
                    notify_lifecycle,
                    notified_gen: active_gen,
                    slot: Arc::new(SubscriberSlot {
                        alive: Arc::clone(&alive),
                        cb: Mutex::new(Some(on_event)),
                    }),
                },
            );

            let owner_setup = if let Some(wk) = tracked_sender {
                let first_owner = if let Some(entry) = state.owners.get_mut(&wk) {
                    entry.count += 1;
                    None
                } else {
                    let owner_rule = name_owner_changed_rule(&wk);
                    state.owners.insert(
                        wk.clone(),
                        OwnerEntry {
                            count: 1,
                            owner: None,
                            owner_rule: owner_rule.clone(),
                        },
                    );
                    self.demuxer
                        .has_tracked_owners
                        .store(true, Ordering::Release);
                    Some((wk, owner_rule))
                };

                first_owner.map(|(wk, owner_rule)| {
                    let rule_entry =
                        state
                            .rules
                            .entry(owner_rule.clone())
                            .or_insert_with(|| RuleState {
                                count: 0,
                                added_on: None,
                            });
                    rule_entry.count += 1;
                    let add_owner_rule = active_gen
                        .filter(|&generation| rule_entry.added_on != Some(generation))
                        .map(|generation| {
                            rule_entry.added_on = Some(generation);
                            owner_rule
                        });
                    (wk, add_owner_rule)
                })
            } else {
                None
            };

            let rule_entry = state
                .rules
                .entry(owned_rule.clone())
                .or_insert_with(|| RuleState {
                    count: 0,
                    added_on: None,
                });
            rule_entry.count += 1;
            let need_rule = active_gen
                .filter(|&generation| rule_entry.added_on != Some(generation))
                .map(|generation| {
                    rule_entry.added_on = Some(generation);
                    owned_rule
                });

            (id, active, need_rule, owner_setup)
        };

        if let Some((connection, generation)) = active {
            if let Some((wk, add_owner_rule)) = owner_setup {
                if let Some(owner_rule) = add_owner_rule
                    && connection.is_bus()
                    && add_match(&connection, &owner_rule).is_err()
                {
                    self.disconnected(generation);
                }

                let resolved = get_name_owner(&connection, &wk);
                let mut state = self
                    .demuxer
                    .inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state
                    .active
                    .as_ref()
                    .is_some_and(|(_, current)| *current == generation)
                    && let Some(entry) = state.owners.get_mut(&wk)
                    && entry.owner.is_none()
                {
                    entry.owner = resolved;
                }
            }

            if let Some(rule) = need_rule
                && connection.is_bus()
                && add_match(&connection, &rule).is_err()
            {
                self.disconnected(generation);
            }
        }

        SignalGuard {
            manager: self,
            id,
            alive,
        }
    }

    fn remove_subscribers(&self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }

        let _match_guard = self
            .demuxer
            .match_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let (active, to_remove) = {
            let mut state = self
                .demuxer
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            let active = state.active.clone();
            let active_gen = active.as_ref().map(|(_, generation)| *generation);
            let mut to_remove = Vec::new();

            for &id in ids {
                let Some(subscriber) = state.subscribers.remove(&id) else {
                    continue;
                };

                if let Some(rule) = decrement_rule(&mut state.rules, &subscriber.rule, active_gen) {
                    to_remove.push(rule);
                }

                if let Some(wk) = well_known_tracked_sender(&subscriber.rule) {
                    let owner_rule = if let Some(entry) = state.owners.get_mut(&wk) {
                        entry.count -= 1;
                        (entry.count == 0).then(|| entry.owner_rule.clone())
                    } else {
                        None
                    };

                    if let Some(owner_rule) = owner_rule {
                        state.owners.remove(&wk);
                        self.demuxer
                            .has_tracked_owners
                            .store(!state.owners.is_empty(), Ordering::Release);
                        if let Some(rule) =
                            decrement_rule(&mut state.rules, &owner_rule, active_gen)
                        {
                            to_remove.push(rule);
                        }
                    }
                }
            }

            (active, to_remove)
        };

        if let Some((connection, generation)) = active
            && connection.is_bus()
        {
            for rule in to_remove {
                if remove_match(&connection, &rule).is_err() && connection.is_closed() {
                    self.disconnected(generation);
                    break;
                }
            }
        }
    }

    fn read_signals(&self) {
        // Clear any stale reader state if a panic restarted the reader loop.
        self.clear_active_session();

        loop {
            let Some((connection, generation)) = self.connection() else {
                self.mark_ready();
                self.wait_for_retry();
                continue;
            };

            // Create the unfiltered iterator BEFORE issuing AddMatch so no signal falls between.
            let mut messages = MessageIterator::from(&connection);

            let add_failed = {
                let _match_guard = self
                    .demuxer
                    .match_lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());

                let (to_add, owners_to_resolve) = {
                    let mut state = self
                        .demuxer
                        .inner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());

                    state.active = Some((connection.clone(), generation));
                    let mut to_add = Vec::new();
                    for (rule, entry) in &mut state.rules {
                        if entry.added_on != Some(generation) {
                            entry.added_on = Some(generation);
                            to_add.push(rule.clone());
                        }
                    }
                    let owners_to_resolve: Vec<String> = state.owners.keys().cloned().collect();
                    state.ready = true;
                    self.demuxer.ready_cond.notify_all();
                    (to_add, owners_to_resolve)
                };

                let mut failed = false;
                if connection.is_bus() {
                    for rule in &to_add {
                        if add_match(&connection, rule).is_err() {
                            failed = true;
                            break;
                        }
                    }
                }

                if !failed && !owners_to_resolve.is_empty() {
                    for wk in owners_to_resolve {
                        let resolved = get_name_owner(&connection, &wk);
                        let mut state = self
                            .demuxer
                            .inner
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if state
                            .active
                            .as_ref()
                            .is_some_and(|(_, current)| *current == generation)
                            && let Some(entry) = state.owners.get_mut(&wk)
                        {
                            entry.owner = resolved;
                        }
                    }
                }

                failed
            };

            if add_failed {
                drop(messages);
                self.disconnected(generation);
                self.clear_active_session();
                self.wait_for_retry();
                continue;
            }

            let reconnect_targets: Vec<(u64, Arc<SubscriberSlot>)> = {
                let mut state = self
                    .demuxer
                    .inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state
                    .subscribers
                    .iter_mut()
                    .filter(|(_, sub)| sub.notify_lifecycle && sub.notified_gen != Some(generation))
                    .map(|(&id, sub)| {
                        sub.notified_gen = Some(generation);
                        (id, Arc::clone(&sub.slot))
                    })
                    .collect()
            };
            self.dispatch_event(&reconnect_targets, || SignalEvent::Reconnected);

            let mut matched = Vec::new();
            for item in &mut messages {
                let Ok(message) = item else {
                    break;
                };

                // Ignore non-signal traffic (such as Bus::call replies) before touching locks.
                if message.message_type() != Type::Signal {
                    continue;
                }

                let owner_update = if self.demuxer.has_tracked_owners.load(Ordering::Acquire) {
                    name_owner_changed_parts(&message)
                } else {
                    None
                };

                matched.clear();
                {
                    let mut state = self
                        .demuxer
                        .inner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());

                    if let Some((name, new_owner)) = owner_update
                        && let Some(entry) = state.owners.get_mut(&name)
                    {
                        entry.owner = (!new_owner.is_empty()).then_some(new_owner);
                    }

                    for (&id, subscriber) in &state.subscribers {
                        if rule_matches_signal(&subscriber.rule, &message, &state.owners) {
                            matched.push((id, Arc::clone(&subscriber.slot)));
                        }
                    }
                }

                if !matched.is_empty() {
                    let parsed = signal(message);
                    self.dispatch_event(&matched, || SignalEvent::Signal(parsed.clone()));
                }
            }

            drop(messages);
            self.disconnected(generation);

            let disconnect_targets = self.clear_active_for(generation);
            self.dispatch_event(&disconnect_targets, || SignalEvent::Disconnected);
            self.wait_for_retry();
        }
    }

    fn mark_ready(&self) {
        let mut state = self
            .demuxer
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !state.ready {
            state.ready = true;
            self.demuxer.ready_cond.notify_all();
        }
    }

    fn clear_active_session(&self) {
        let mut state = self
            .demuxer
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active = None;
        for rule in state.rules.values_mut() {
            rule.added_on = None;
        }
        for owner in state.owners.values_mut() {
            owner.owner = None;
        }
    }

    fn clear_active_for(&self, generation: u64) -> Vec<(u64, Arc<SubscriberSlot>)> {
        let mut state = self
            .demuxer
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active = None;
        for rule in state.rules.values_mut() {
            rule.added_on = None;
        }
        for owner in state.owners.values_mut() {
            owner.owner = None;
        }
        state
            .subscribers
            .iter_mut()
            .filter(|(_, sub)| sub.notify_lifecycle && sub.notified_gen == Some(generation))
            .map(|(&id, sub)| {
                sub.notified_gen = None;
                (id, Arc::clone(&sub.slot))
            })
            .collect()
    }

    fn dispatch_event(
        &self,
        targets: &[(u64, Arc<SubscriberSlot>)],
        mut make_event: impl FnMut() -> SignalEvent,
    ) {
        if targets.is_empty() {
            return;
        }

        let mut to_remove = Vec::new();
        for (id, slot) in targets {
            if !slot.alive.load(Ordering::Acquire) {
                continue;
            }

            let callback = slot
                .cb
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            let Some(mut callback) = callback else {
                continue;
            };

            let keep = callback(make_event());
            if keep && slot.alive.load(Ordering::Acquire) {
                *slot
                    .cb
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(callback);
            } else {
                slot.alive.store(false, Ordering::Release);
                to_remove.push(*id);
            }
        }

        if !to_remove.is_empty() {
            self.remove_subscribers(&to_remove);
        }
    }
}

fn decrement_rule(
    rules: &mut HashMap<OwnedMatchRule, RuleState>,
    rule: &OwnedMatchRule,
    active_gen: Option<u64>,
) -> Option<OwnedMatchRule> {
    let entry = rules.get_mut(rule)?;
    entry.count -= 1;
    if entry.count > 0 {
        return None;
    }

    let removed = rules.remove(rule)?;
    (active_gen.is_some() && removed.added_on == active_gen).then(|| rule.clone())
}

fn add_match(connection: &Connection, rule: &OwnedMatchRule) -> zbus::Result<()> {
    connection
        .call_method(
            Some(DBUS_NAME),
            DBUS_PATH,
            Some(DBUS_NAME),
            "AddMatch",
            rule,
        )
        .map(drop)
}

fn remove_match(connection: &Connection, rule: &OwnedMatchRule) -> zbus::Result<()> {
    connection
        .call_method(
            Some(DBUS_NAME),
            DBUS_PATH,
            Some(DBUS_NAME),
            "RemoveMatch",
            rule,
        )
        .map(drop)
}

fn get_name_owner(connection: &Connection, name: &str) -> Option<String> {
    let reply = connection
        .call_method(
            Some(DBUS_NAME),
            DBUS_PATH,
            Some(DBUS_NAME),
            "GetNameOwner",
            &(name,),
        )
        .ok()?;
    let owner = reply.body().deserialize::<String>().ok()?;
    (!owner.is_empty()).then_some(owner)
}

fn name_owner_changed_rule(name: &str) -> OwnedMatchRule {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(DBUS_NAME)
        .expect("valid DBus bus name")
        .path(DBUS_PATH)
        .expect("valid DBus path")
        .interface(DBUS_NAME)
        .expect("valid DBus interface")
        .member("NameOwnerChanged")
        .expect("valid member name")
        .add_arg(name)
        .expect("valid arg0")
        .build();
    OwnedMatchRule::from(rule)
}

fn well_known_tracked_sender(rule: &MatchRule<'_>) -> Option<String> {
    match rule.sender() {
        Some(BusName::WellKnown(name)) if name.as_str() != DBUS_NAME => Some(name.to_string()),
        _ => None,
    }
}

fn name_owner_changed_parts(message: &Message) -> Option<(String, String)> {
    let header = message.header();
    if header.sender().map(|s| s.as_str()) != Some(DBUS_NAME)
        || header.interface().map(|i| i.as_str()) != Some(DBUS_NAME)
        || header.member().map(|m| m.as_str()) != Some("NameOwnerChanged")
    {
        return None;
    }

    let (name, _old, new): (String, String, String) = message.body().deserialize().ok()?;
    Some((name, new))
}

fn rule_matches_signal(
    rule: &MatchRule<'_>,
    message: &Message,
    owners: &HashMap<String, OwnerEntry>,
) -> bool {
    if !matches!(rule.matches(message), Ok(true)) {
        return false;
    }

    // `MatchRule::matches` cannot resolve well-known `sender` names against unique `:1.x` names,
    // so verify well-known senders explicitly here against the bus daemon or tracked name owner.
    if let Some(BusName::WellKnown(wk)) = rule.sender() {
        let header = message.header();
        let Some(msg_sender) = header.sender() else {
            return false;
        };

        if wk.as_str() == DBUS_NAME {
            return msg_sender.as_str() == DBUS_NAME;
        }

        return owners
            .get(wk.as_str())
            .and_then(|entry| entry.owner.as_deref())
            == Some(msg_sender.as_str());
    }

    true
}

#[derive(Clone, Copy)]
enum WhichBus {
    Session,
    System,
}

impl WhichBus {
    fn manager(self) -> &'static Manager {
        match self {
            Self::Session => &SESSION,
            Self::System => &SYSTEM,
        }
    }
}

const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

#[derive(Clone, Copy)]
pub struct Bus {
    which: WhichBus,
}

/// What a reply holds, every number as one kind, object paths and signatures as text.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Value {
    #[default]
    Nothing,
    Bool(bool),
    Number(f64),
    Text(String),
    // arrays, and a struct's fields
    List(Vec<Value>),
    Map(BTreeMap<String, Value>),
}

/// What a call sends, each of the exact kind D-Bus checks.
#[derive(Debug, Clone, PartialEq)]
pub enum Argument {
    Bool(bool),
    Int(i32),
    Unsigned(u32),
    Unsigned64(u64),
    Long(i64),
    Float(f64),
    Text(String),
    Path(String),
    TextList(Vec<String>),
    Bytes(Vec<u8>),
    // string to variant, like a Wi-Fi scan's options
    Map(BTreeMap<String, Argument>),
    // groups of string to variant, like a NetworkManager connection's settings
    Groups(BTreeMap<String, BTreeMap<String, Argument>>),
    // fields in order, like a polkit subject's kind and details
    Struct(Vec<Argument>),
    Variant(Box<Argument>),
}

/// A signal heard on the bus.
#[derive(Debug, Clone, PartialEq)]
pub enum SignalEvent {
    Disconnected,
    Reconnected,
    Signal(Signal),
}

/// A method subscription was attached on a connection, or a call arrived on it.
pub enum MethodEvent {
    Attached(Connection, u64),
    Method(Method),
}

/// A signal heard on the bus.
#[derive(Debug, Clone, PartialEq)]
pub struct Signal {
    // the unique name like :1.42, not a well-known one
    sender: String,
    path: String,
    arguments: Vec<Value>,
}

/// A call another program made to Kanade, waiting for its reply.
pub struct Method {
    connection: Connection,
    message: Message,
    name: String,
    arguments: Vec<Value>,
}

static NOTHING: Value = Value::Nothing;

impl Bus {
    /// The user's own programs: media players, notifications, the tray.
    pub fn session() -> Self {
        Self {
            which: WhichBus::Session,
        }
    }

    /// Programs every user shares: NetworkManager, UPower, logind.
    pub fn system() -> Self {
        Self {
            which: WhichBus::System,
        }
    }

    /// The generation of the live connection, without trying to reconnect.
    pub fn generation(&self) -> Option<u64> {
        let state = self
            .which
            .manager()
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .connection
            .as_ref()
            .filter(|connection| !connection.is_closed())
            .map(|_| state.generation)
    }

    /// One value back as itself, several as a list, a failed call as nothing.
    pub fn call(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
        method: &str,
        arguments: &[Argument],
    ) -> Value {
        self.try_call(destination, path, interface, method, arguments)
            .unwrap_or_default()
    }

    /// As `call`, but says why a call failed in the callee's own words, for one whose failure is
    /// worth telling apart from its answer.
    pub fn try_call(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
        method: &str,
        arguments: &[Argument],
    ) -> Result<Value, String> {
        let Some((connection, _)) = self.which.manager().connection() else {
            return Err(String::from("no bus"));
        };

        let reply = if arguments.is_empty() {
            connection.call_method(Some(destination), path, Some(interface), method, &())
        } else {
            connection.call_method(
                Some(destination),
                path,
                Some(interface),
                method,
                &body(arguments),
            )
        };

        let reply = reply.map_err(|error| error.to_string())?;
        let mut values = message_values(&reply);

        Ok(match values.len() {
            0 => Value::Nothing,
            1 => values.remove(0),
            _ => Value::List(values),
        })
    }

    /// Calls a D-Bus method that returns a single file descriptor, marking it `FD_CLOEXEC`.
    pub fn call_fd(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
        method: &str,
        arguments: &[Argument],
    ) -> Result<std::os::fd::OwnedFd, String> {
        let Some((connection, _)) = self.which.manager().connection() else {
            return Err(String::from("no bus"));
        };

        let reply = if arguments.is_empty() {
            connection.call_method(Some(destination), path, Some(interface), method, &())
        } else {
            connection.call_method(
                Some(destination),
                path,
                Some(interface),
                method,
                &body(arguments),
            )
        };

        let reply = reply.map_err(|error| error.to_string())?;
        let fd = reply
            .body()
            .deserialize::<zbus::zvariant::OwnedFd>()
            .map_err(|error| error.to_string())?;
        let fd: std::os::fd::OwnedFd = fd.into();
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)
            .map_err(|error| error.to_string())?;
        Ok(fd)
    }

    pub fn property(&self, destination: &str, path: &str, interface: &str, name: &str) -> Value {
        self.call(
            destination,
            path,
            PROPERTIES,
            "Get",
            &[Argument::from(interface), Argument::from(name)],
        )
    }

    pub fn set_property(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
        name: &str,
        value: Argument,
    ) {
        self.call(
            destination,
            path,
            PROPERTIES,
            "Set",
            &[
                Argument::from(interface),
                Argument::from(name),
                Argument::Variant(Box::new(value)),
            ],
        );
    }

    /// Watches signals matching `rule` on the shared bus reader thread.
    ///
    /// Returns a [`SignalGuard`] that unsubscribes on drop.
    ///
    /// Callbacks run directly on the shared bus reader thread and MUST be fast, non-blocking,
    /// and MUST NOT call `Bus` synchronously.
    pub fn watch_signals(
        &self,
        rule: MatchRule<'static>,
        notify_lifecycle: bool,
        on_event: impl FnMut(SignalEvent) -> bool + Send + 'static,
    ) -> SignalGuard {
        self.which
            .manager()
            .watch_signals(rule, notify_lifecycle, Box::new(on_event))
    }

    /// Signals matching `rule` across bus disconnects and reconnects, backed by a bounded queue.
    pub fn signals_matching_with_reconnect(
        &self,
        rule: MatchRule<'static>,
    ) -> impl Iterator<Item = SignalEvent> + use<> {
        self.signals_matching(rule, true)
    }

    fn signals_matching(&self, rule: MatchRule<'static>, notify_lifecycle: bool) -> SignalStream {
        let (sender, receiver) = mpsc::sync_channel(SIGNAL_CHANNEL_CAPACITY);
        let lagged = Arc::new(AtomicBool::new(false));
        let lagged_cb = Arc::clone(&lagged);

        let guard = self.watch_signals(rule, notify_lifecycle, move |event| {
            match sender.try_send(event) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    lagged_cb.store(true, Ordering::Release);
                    true
                }
                Err(TrySendError::Disconnected(_)) => false,
            }
        });

        SignalStream {
            receiver,
            lagged,
            _guard: guard,
        }
    }

    /// Each signal of `interface` named `name`, waited for; from a Source's thread, never a view.
    pub fn signals(&self, interface: &str, name: &str) -> impl Iterator<Item = Signal> + use<> {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .interface(interface)
            .expect("failed to watch signals: bad interface name")
            .member(name)
            .expect("failed to watch signals: bad signal name")
            .build();

        self.signals_matching(rule.into_owned(), false)
            .filter_map(|event| match event {
                SignalEvent::Signal(signal) => Some(signal),
                SignalEvent::Disconnected | SignalEvent::Reconnected => None,
            })
    }

    /// As `signals`, only those the object at `path` sends, so other objects' never wake the thread.
    pub fn signals_from(
        &self,
        path: &str,
        interface: &str,
        name: &str,
    ) -> impl Iterator<Item = Signal> + use<> {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .path(path)
            .expect("failed to watch signals: bad path")
            .interface(interface)
            .expect("failed to watch signals: bad interface name")
            .member(name)
            .expect("failed to watch signals: bad signal name")
            .build();

        self.signals_matching(rule.into_owned(), false)
            .filter_map(|event| match event {
                SignalEvent::Signal(signal) => Some(signal),
                SignalEvent::Disconnected | SignalEvent::Reconnected => None,
            })
    }

    /// As `signals_from`, with a notification after each successful signal subscription.
    pub fn signals_from_with_reconnect(
        &self,
        path: &str,
        interface: &str,
        name: &str,
    ) -> impl Iterator<Item = SignalEvent> + use<> {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .path(path)
            .expect("failed to watch signals: bad path")
            .interface(interface)
            .expect("failed to watch signals: bad interface name")
            .member(name)
            .expect("failed to watch signals: bad signal name")
            .build();

        self.signals_matching_with_reconnect(rule.into_owned())
    }

    /// Each call to `path` and `interface`, waited for; watch before taking the name, so no
    /// early call is missed. Reattaches after bus reconnects and signals each new subscription.
    pub fn methods_with_reconnect(
        &self,
        path: &str,
        interface: &str,
    ) -> Box<dyn Iterator<Item = MethodEvent> + Send> {
        let rule = MatchRule::builder()
            .msg_type(Type::MethodCall)
            .path(path)
            .expect("failed to watch method calls: bad path")
            .interface(interface)
            .expect("failed to watch method calls: bad interface name")
            .build();

        Box::new(MethodIterator::new(*self, rule.into_owned()))
    }

    /// A signal from Kanade's object at `path`, to whoever listens.
    pub fn emit(&self, path: &str, interface: &str, name: &str, arguments: &[Argument]) {
        self.send(None, path, interface, name, arguments);
    }

    /// A signal from Kanade's object at `path`, to the one program at the unique name `to`.
    pub fn emit_to(
        &self,
        to: &str,
        path: &str,
        interface: &str,
        name: &str,
        arguments: &[Argument],
    ) {
        self.send(Some(to), path, interface, name, arguments);
    }

    fn send(
        &self,
        to: Option<&str>,
        path: &str,
        interface: &str,
        name: &str,
        arguments: &[Argument],
    ) {
        let Some((connection, _)) = self.which.manager().connection() else {
            return;
        };

        let _ = if arguments.is_empty() {
            connection.emit_signal(to, path, interface, name, &())
        } else {
            connection.emit_signal(to, path, interface, name, &body(arguments))
        };
    }

    /// False when another program already owns the name; Kanade never takes it from them. Claim
    /// it on the method subscription's connection, so calls sent to the name arrive on that server.
    pub fn own_on(&self, connection: &Connection, name: &str) -> bool {
        let reply = connection.request_name_with_flags(name, RequestNameFlags::DoNotQueue.into());

        matches!(
            reply,
            Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner)
        )
    }
}

struct MethodIterator {
    bus: Bus,
    rule: MatchRule<'static>,
    messages: Option<MessageIterator>,
    connection: Option<Connection>,
    generation: Option<u64>,
    attached_pending: bool,
}

impl MethodIterator {
    fn new(bus: Bus, rule: MatchRule<'static>) -> Self {
        let mut iterator = Self {
            bus,
            rule,
            messages: None,
            connection: None,
            generation: None,
            attached_pending: false,
        };
        iterator.subscribe_once();
        iterator
    }

    // the match is set up before the caller registers anything, so no early call is missed
    fn subscribe_once(&mut self) {
        let manager = self.bus.which.manager();
        if let Some((connection, generation)) = manager.connection() {
            match MessageIterator::for_match_rule(self.rule.clone(), &connection, None) {
                Ok(messages) => {
                    self.messages = Some(messages);
                    self.connection = Some(connection);
                    self.generation = Some(generation);
                    self.attached_pending = true;
                }
                Err(_) => manager.disconnected(generation),
            }
        }
    }
}

impl Iterator for MethodIterator {
    type Item = MethodEvent;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.attached_pending {
                self.attached_pending = false;

                if let (Some(connection), Some(generation)) = (&self.connection, self.generation) {
                    return Some(MethodEvent::Attached(connection.clone(), generation));
                }
            }

            if let Some(messages) = &mut self.messages {
                match messages.next() {
                    Some(Ok(message)) => {
                        let connection = self.connection.as_ref()?.clone();
                        return Some(MethodEvent::Method(Method {
                            connection,
                            name: message
                                .header()
                                .member()
                                .map(ToString::to_string)
                                .unwrap_or_default(),
                            arguments: message_values(&message),
                            message,
                        }));
                    }
                    Some(Err(_)) | None => {
                        self.messages = None;
                        self.connection = None;
                        if let Some(generation) = self.generation.take() {
                            self.bus.which.manager().disconnected(generation);
                        }
                    }
                }
            }

            let manager = self.bus.which.manager();
            if let Some((connection, generation)) = manager.connection() {
                match MessageIterator::for_match_rule(self.rule.clone(), &connection, None) {
                    Ok(messages) => {
                        self.messages = Some(messages);
                        self.connection = Some(connection);
                        self.generation = Some(generation);
                        self.attached_pending = true;
                    }
                    Err(_) => {
                        manager.disconnected(generation);
                        manager.wait_for_retry();
                    }
                }
            } else {
                manager.wait_for_retry();
            }
        }
    }
}

struct SignalStream {
    receiver: Receiver<SignalEvent>,
    lagged: Arc<AtomicBool>,
    _guard: SignalGuard,
}

impl Iterator for SignalStream {
    type Item = SignalEvent;

    fn next(&mut self) -> Option<Self::Item> {
        match self.receiver.try_recv() {
            Ok(event) => return Some(event),
            Err(TryRecvError::Empty) => {
                if self.lagged.swap(false, Ordering::AcqRel) {
                    return Some(SignalEvent::Reconnected);
                }
            }
            Err(TryRecvError::Disconnected) => {
                if self.lagged.swap(false, Ordering::AcqRel) {
                    return Some(SignalEvent::Reconnected);
                }
                return None;
            }
        }

        match self.receiver.recv() {
            Ok(event) => Some(event),
            Err(_) => self
                .lagged
                .swap(false, Ordering::AcqRel)
                .then_some(SignalEvent::Reconnected),
        }
    }
}

fn signal(message: Message) -> Signal {
    let header = message.header();

    Signal {
        sender: header.sender().map(ToString::to_string).unwrap_or_default(),
        path: header.path().map(ToString::to_string).unwrap_or_default(),
        arguments: message_values(&message),
    }
}

impl Signal {
    pub fn sender(&self) -> &str {
        &self.sender
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn arguments(&self) -> &[Value] {
        &self.arguments
    }
}

impl Method {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The caller's unique name like :1.42, empty when the bus gave none.
    pub fn sender(&self) -> String {
        self.message
            .header()
            .sender()
            .map(ToString::to_string)
            .unwrap_or_default()
    }

    pub fn arguments(&self) -> &[Value] {
        &self.arguments
    }

    /// A reply that fails means the caller already left.
    pub fn reply(&self, arguments: &[Argument]) {
        let header = self.message.header();

        let _ = if arguments.is_empty() {
            self.connection.reply(&header, &())
        } else {
            self.connection.reply(&header, &body(arguments))
        };
    }

    /// A call Kanade cannot take, as a caller reads it rather than as an answer. The name is one
    /// of the bus's own, like `org.freedesktop.DBus.Error.InvalidArgs`.
    pub fn fail(&self, name: &str, message: &str) {
        let header = self.message.header();

        let _ = self.connection.reply_error(&header, name, &(message,));
    }
}

// each getter answers empty for the wrong kind
impl Value {
    pub fn bool(&self) -> bool {
        matches!(self, Value::Bool(true))
    }

    pub fn number(&self) -> f64 {
        match self {
            Value::Number(number) => *number,
            _ => 0.0,
        }
    }

    pub fn text(&self) -> &str {
        match self {
            Value::Text(text) => text,
            _ => "",
        }
    }

    pub fn list(&self) -> &[Value] {
        match self {
            Value::List(list) => list,
            _ => &[],
        }
    }

    pub fn get(&self, key: &str) -> &Value {
        match self {
            Value::Map(map) => map.get(key).unwrap_or(&NOTHING),
            _ => &NOTHING,
        }
    }
}

impl From<bool> for Argument {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i32> for Argument {
    fn from(value: i32) -> Self {
        Self::Int(value)
    }
}

impl From<u32> for Argument {
    fn from(value: u32) -> Self {
        Self::Unsigned(value)
    }
}

impl From<u64> for Argument {
    fn from(value: u64) -> Self {
        Self::Unsigned64(value)
    }
}

impl From<i64> for Argument {
    fn from(value: i64) -> Self {
        Self::Long(value)
    }
}

impl From<f64> for Argument {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl From<&str> for Argument {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<String> for Argument {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<Vec<String>> for Argument {
    fn from(value: Vec<String>) -> Self {
        Self::TextList(value)
    }
}

fn value(variant: &Variant) -> Value {
    match variant {
        Variant::Bool(value) => Value::Bool(*value),
        Variant::U8(number) => Value::Number(f64::from(*number)),
        Variant::I16(number) => Value::Number(f64::from(*number)),
        Variant::U16(number) => Value::Number(f64::from(*number)),
        Variant::I32(number) => Value::Number(f64::from(*number)),
        Variant::U32(number) => Value::Number(f64::from(*number)),
        Variant::I64(number) => Value::Number(*number as f64),
        Variant::U64(number) => Value::Number(*number as f64),
        Variant::F64(number) => Value::Number(*number),
        Variant::Str(text) => Value::Text(text.to_string()),
        Variant::Signature(signature) => Value::Text(signature.to_string()),
        Variant::ObjectPath(path) => Value::Text(path.to_string()),
        Variant::Value(inner) => value(inner),
        Variant::Array(array) => Value::List(array.inner().iter().map(value).collect()),
        Variant::Structure(structure) => {
            Value::List(structure.fields().iter().map(value).collect())
        }
        Variant::Dict(dict) => Value::Map(
            dict.iter()
                .map(|(key, entry)| (key_text(key), value(entry)))
                .collect(),
        ),
        _ => Value::Nothing,
    }
}

// keys are strings but for the odd number
fn key_text(key: &Variant) -> String {
    match value(key) {
        Value::Text(text) => text,
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

// one value per argument of the body; a body read as a structure reads any body
fn message_values(message: &Message) -> Vec<Value> {
    let body = message.body();

    if body.is_empty() {
        return Vec::new();
    }

    body.deserialize::<Structure>()
        .map(|structure| structure.fields().iter().map(value).collect())
        .unwrap_or_default()
}

fn body(arguments: &[Argument]) -> Structure<'static> {
    arguments
        .iter()
        .fold(StructureBuilder::new(), |builder, argument| {
            builder.append_field(variant(argument))
        })
        .build()
        .expect("failed to build D-Bus arguments")
}

fn variant(argument: &Argument) -> Variant<'static> {
    match argument {
        Argument::Bool(value) => Variant::Bool(*value),
        Argument::Int(number) => Variant::I32(*number),
        Argument::Unsigned(number) => Variant::U32(*number),
        Argument::Unsigned64(number) => Variant::U64(*number),
        Argument::Long(number) => Variant::I64(*number),
        Argument::Float(number) => Variant::F64(*number),
        Argument::Text(text) => Variant::from(text.clone()),
        Argument::Path(path) => Variant::ObjectPath(
            ObjectPath::try_from(path.clone())
                .expect("failed to send object path: it must look like /org/example"),
        ),
        Argument::TextList(texts) => Variant::from(texts.clone()),
        Argument::Bytes(bytes) => Variant::from(bytes.clone()),
        Argument::Map(map) => Variant::from(entries(map)),
        Argument::Groups(groups) => Variant::from(
            groups
                .iter()
                .map(|(name, group)| (name.clone(), entries(group)))
                .collect::<HashMap<_, _>>(),
        ),
        Argument::Struct(fields) => Variant::Structure(body(fields)),
        Argument::Variant(inner) => Variant::Value(Box::new(variant(inner))),
    }
}

// each entry keeps its own kind, sent as string to variant
fn entries(map: &BTreeMap<String, Argument>) -> HashMap<String, Variant<'static>> {
    map.iter()
        .map(|(key, argument)| (key.clone(), variant(argument)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_keep_their_kind_and_replies_read_back() {
        let mut options = BTreeMap::new();
        options.insert(String::from("ssids"), Argument::Bytes(vec![1, 2]));

        let sent = body(&[
            Argument::from("wlan0"),
            Argument::Path(String::from("/org/freedesktop/NetworkManager")),
            Argument::from(7_u32),
            Argument::Map(options),
            Argument::from(1_u64 << 40),
            // a struct's fields read back as a list, which is how polkit's subject is taken
            Argument::Struct(vec![
                Argument::from("unix-session"),
                Argument::Map(BTreeMap::from([(
                    String::from("session-id"),
                    Argument::from("3"),
                )])),
            ]),
        ]);

        assert_eq!(sent.fields()[5].value_signature().to_string(), "(sa{sv})");

        let read: Vec<Value> = sent.fields().iter().map(value).collect();

        assert_eq!(read[0].text(), "wlan0");
        assert_eq!(read[1].text(), "/org/freedesktop/NetworkManager");
        assert_eq!(read[2].number(), 7.0);
        assert_eq!(read[3].get("ssids").list().len(), 2);
        assert_eq!(read[3].get("missing"), &Value::Nothing);
        // a window id is a `t`, which a `u` is refused for
        assert_eq!(sent.fields()[4].value_signature().to_string(), "t");
        assert_eq!(read[4].number(), (1_u64 << 40) as f64);

        // a struct's fields read back as a list, in order
        assert_eq!(read[5].list()[0].text(), "unix-session");
        assert_eq!(read[5].list()[1].get("session-id").text(), "3");
    }

    #[test]
    fn demux_filters_well_known_senders_and_rule_fields() {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender("org.freedesktop.login1")
            .unwrap()
            .path("/org/freedesktop/login1")
            .unwrap()
            .interface("org.freedesktop.DBus.Properties")
            .unwrap()
            .member("PropertiesChanged")
            .unwrap()
            .add_arg("org.freedesktop.login1.Manager")
            .unwrap()
            .build();

        let from_logind = Message::signal(
            "/org/freedesktop/login1",
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
        )
        .unwrap()
        .sender(":1.5")
        .unwrap()
        .build(&("org.freedesktop.login1.Manager",))
        .unwrap();

        let from_stranger = Message::signal(
            "/org/freedesktop/login1",
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
        )
        .unwrap()
        .sender(":1.99")
        .unwrap()
        .build(&("org.freedesktop.login1.Manager",))
        .unwrap();

        let wrong_arg0 = Message::signal(
            "/org/freedesktop/login1",
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
        )
        .unwrap()
        .sender(":1.5")
        .unwrap()
        .build(&("org.freedesktop.login1.Session",))
        .unwrap();

        let mut owners = HashMap::from([(
            String::from("org.freedesktop.login1"),
            OwnerEntry {
                count: 1,
                owner: Some(String::from(":1.5")),
                owner_rule: name_owner_changed_rule("org.freedesktop.login1"),
            },
        )]);

        assert!(rule_matches_signal(&rule, &from_logind, &owners));
        assert!(!rule_matches_signal(&rule, &from_stranger, &owners));
        assert!(!rule_matches_signal(&rule, &wrong_arg0, &owners));

        // After NameOwnerChanged clears or moves ownership, old unique sender stops matching.
        owners.get_mut("org.freedesktop.login1").unwrap().owner = Some(String::from(":1.6"));
        assert!(!rule_matches_signal(&rule, &from_logind, &owners));

        // Bus-emitted signals carry "org.freedesktop.DBus" directly as header sender.
        let dbus_rule = name_owner_changed_rule("org.freedesktop.login1");
        let bus_signal = Message::signal(DBUS_PATH, DBUS_NAME, "NameOwnerChanged")
            .unwrap()
            .sender(DBUS_NAME)
            .unwrap()
            .build(&("org.freedesktop.login1", ":1.5", ":1.6"))
            .unwrap();
        let spoofed_bus = Message::signal(DBUS_PATH, DBUS_NAME, "NameOwnerChanged")
            .unwrap()
            .sender(":1.99")
            .unwrap()
            .build(&("org.freedesktop.login1", ":1.5", ":1.6"))
            .unwrap();

        assert!(rule_matches_signal(&dbus_rule, &bus_signal, &owners));
        assert!(!rule_matches_signal(&dbus_rule, &spoofed_bus, &owners));
    }
}
