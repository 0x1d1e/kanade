//! The battery's charge limit, through UPower 1.90 or later, with a sysfs fallback: UPower's
//! battery device says whether the hardware can stop charging short of full
//! (`ChargeThresholdSupported`), whether it does (`ChargeThresholdEnabled`) and where
//! (`ChargeEndThreshold`), and `EnableChargeThreshold` turns it on or off. When UPower is
//! unavailable, names no battery, or does not support thresholds, Kanade falls back to kernel
//! sysfs (`ideapad_acpi` `conservation_mode` or `power_supply` `charge_control_end_threshold`),
//! writing directly or via `pkexec` on `EACCES`.
//!
//! Its thread reads the device once, then again on each of the device's property changes (or
//! `power_supply` uevents for sysfs); while neither UPower nor sysfs names a battery it asks
//! again, ever less often, and says so in `kanade status`. Turning it on or off is asked on a
//! thread of its own, since UPower or `pkexec` may take a moment, so neither the Controls switch
//! nor `kanade battery limit` waits on the draw thread; a refusal shows on the switch, with the
//! reason, and `kanade` is answered once it finishes.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use kanade_runtime::service::Service;
use zbus::blocking::Connection;

use super::osd::UPOWER;
use super::wake::{Pace, Wakes};
use crate::backoff::Backoff;
use crate::bus::{Bus, Value};
use crate::later::Later;

const DEVICE: &str = "org.freedesktop.UPower.Device";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const ROOT: &str = "/org/freedesktop/UPower";

const IDEAPAD_DRIVER: &str = "/sys/bus/platform/drivers/ideapad_acpi";
const SYS_DEVICES: &str = "/sys/devices";
const POWER_SUPPLIES: &str = "/sys/class/power_supply";

const CONSERVATION_MODE: &str = "conservation_mode";
const END_THRESHOLD: &str = "charge_control_end_threshold";

// bound recursive search under /sys/devices/pci* to avoid deep walks
const MAX_PCI_DEPTH: usize = 6;

// UPower's Type for a battery
const BATTERY: f64 = 2.0;

// the wait before asking again for a battery, doubled at each try up to `LONGEST`: UPower may still
// be starting, and a machine may have none at all
const FIRST: Duration = Duration::from_secs(1);
const LONGEST: Duration = Duration::from_secs(60);

const SYSFS_PACE: Pace = Pace {
    poll: Duration::from_secs(1),
    settle: Duration::from_secs(2),
    idle: Some(Duration::from_secs(30)),
};

// the serials of the asks, so an older one's answer never takes a newer one's place
static ISSUED: AtomicU64 = AtomicU64::new(0);

// told how an ask went: the state left, or why it refused
pub type Done = Box<dyn FnOnce(Result<String, String>) + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SysfsKind {
    ConservationMode,
    ChargeControlEndThreshold,
}

// the battery's charge limit as last read; written only by this module's threads
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChargeLimit {
    // the battery's UPower object path or sysfs attribute path; none without a battery
    pub device: Option<String>,

    // the hardware can stop short of full and we can control it
    pub supported: bool,

    pub enabled: bool,

    // where charging stops while enabled, none when unknown or disabled
    pub end: Option<u8>,

    // the last ask by serial, and how it ended: none while still waiting
    pub asked: Option<(u64, Option<Result<(), String>>)>,
}

impl Service for ChargeLimit {
    fn new() -> Self {
        ChargeLimit::default()
    }

    fn listen() {}
}

// what `kanade battery limit` asks
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    On,
    Off,
    Status,
}

impl Request {
    pub fn parse(arguments: &[&str]) -> Option<Request> {
        match arguments {
            ["limit", "on"] => Some(Request::On),
            ["limit", "off"] => Some(Request::Off),
            ["limit", "status"] => Some(Request::Status),
            _ => None,
        }
    }
}

/*
 * does what `request` asks: the state for `status`; on and off are asked of UPower or sysfs, which
 * then answers `later` with the state it left, or its refusal
 */
pub fn request(request: Request, later: Later) {
    match request {
        Request::Status => later.done(said(&ChargeLimit::read())),
        Request::On | Request::Off => {
            let on = request == Request::On;
            let answer = later.clone();
            let done: Done = Box::new(move |result| answer.result(result));

            if let Err(why) = ask(on, Some(done)) {
                later.refused(why);
            }
        }
    }
}

// like "on, charging stops at 80%", "off" or why it is unavailable
fn said(limit: &ChargeLimit) -> String {
    match (
        limit.device.is_some(),
        limit.supported,
        limit.enabled,
        limit.end,
    ) {
        (false, ..) => String::from("unavailable: UPower names no battery"),
        (true, false, ..) => String::from(
            "unavailable: this battery or UPower cannot limit charging (UPower 1.90 or later needed)",
        ),
        (true, true, true, Some(end)) => format!("on, charging stops at {end}%"),
        (true, true, true, None) => String::from("on"),
        (true, true, false, _) => String::from("off"),
    }
}

/*
 * asks UPower or sysfs to turn the limit on or off on a thread of its own; `done` is told the
 * state it left, or the reason for refusing. Refused at once while unsupported
 */
pub fn ask(on: bool, done: Option<Done>) -> Result<(), String> {
    let limit = ChargeLimit::read().clone();

    let Some(device) = limit.device.clone().filter(|_| limit.supported) else {
        return Err(said(&limit));
    };

    let serial = ISSUED.fetch_add(1, Ordering::Relaxed) + 1;
    ChargeLimit::write().asked = Some((serial, None));

    let spawned = thread::Builder::new()
        .name(String::from("charge-limit ask"))
        .spawn(move || {
            let answer = enable(&device, on);

            if let Err(why) = &answer {
                eprintln!("kanade: charge limit: {why}");
            }

            // read back, as UPower or hardware may have changed or clamped it even on error
            let read = read(&device);
            let mut limit = ChargeLimit::write();

            limit.supported = read.supported;
            limit.enabled = read.enabled;
            limit.end = read.end;

            if limit
                .asked
                .as_ref()
                .is_some_and(|(asked, _)| *asked == serial)
            {
                limit.asked = Some((serial, Some(answer.clone())));
            }

            let state = said(&limit);

            drop(limit);

            if let Some(done) = done {
                done(answer.map(|()| state));
            }
        });

    spawned.map(drop).map_err(|error| {
        let why = format!("cannot start a thread: {error}");
        ChargeLimit::write().asked = Some((serial, Some(Err(why.clone()))));
        why
    })
}

fn enable(device: &str, on: bool) -> Result<(), String> {
    let path = Path::new(device);
    if let Some(kind) = sysfs_kind(path) {
        return write_sysfs(path, kind, on);
    }

    // over a connection of its own, which says why UPower refused, unlike `Bus`, which says nothing
    let bus = Connection::system().map_err(|error| said_by(&error))?;

    bus.call_method(
        Some(UPOWER),
        device,
        Some(DEVICE),
        "EnableChargeThreshold",
        &(on,),
    )
    .map(drop)
    .map_err(|error| said_by(&error))
}

fn said_by(error: &zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(_, Some(description), _) => description.clone(),
        error => error.to_string(),
    }
}

fn sysfs_kind(path: &Path) -> Option<SysfsKind> {
    match path.file_name().and_then(|name| name.to_str()) {
        Some(CONSERVATION_MODE) => Some(SysfsKind::ConservationMode),
        Some(END_THRESHOLD) => Some(SysfsKind::ChargeControlEndThreshold),
        _ => None,
    }
}

fn find_sysfs() -> Option<PathBuf> {
    find_sysfs_in(
        Path::new(IDEAPAD_DRIVER),
        Path::new(SYS_DEVICES),
        Path::new(POWER_SUPPLIES),
    )
}

fn find_sysfs_in(
    driver_dir: &Path,
    devices_dir: &Path,
    power_supply_dir: &Path,
) -> Option<PathBuf> {
    let known = driver_dir.join("VPC2004:00").join(CONSERVATION_MODE);
    if known.is_file() {
        return Some(known);
    }

    if let Some(found) = first_matching_child(driver_dir, CONSERVATION_MODE) {
        return Some(found);
    }

    if let Some(found) = find_conservation_in_pci(devices_dir) {
        return Some(found);
    }

    first_matching_child(power_supply_dir, END_THRESHOLD)
}

fn first_matching_child(dir: &Path, file: &str) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path().join(file))
        .filter(|candidate| candidate.is_file())
        .collect();
    paths.sort();
    paths.into_iter().next()
}

fn find_conservation_in_pci(devices_dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(devices_dir).ok()?;
    let mut roots: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("pci"))
                && entry.file_type().is_ok_and(|ft| ft.is_dir())
        })
        .map(|entry| entry.path())
        .collect();
    roots.sort();

    for root in roots {
        if let Some(found) = walk_for_file(&root, CONSERVATION_MODE, MAX_PCI_DEPTH) {
            return Some(found);
        }
    }

    None
}

// Walks only real (non-symlink) directories up to `depth` to avoid sysfs symlink cycles.
fn walk_for_file(dir: &Path, target: &str, depth: usize) -> Option<PathBuf> {
    let candidate = dir.join(target);
    if candidate.is_file() {
        return Some(candidate);
    }

    if depth == 0 {
        return None;
    }

    let entries = fs::read_dir(dir).ok()?;
    let mut subdirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|ft| ft.is_dir()))
        .map(|entry| entry.path())
        .collect();
    subdirs.sort();

    for subdir in subdirs {
        if let Some(found) = walk_for_file(&subdir, target, depth - 1) {
            return Some(found);
        }
    }

    None
}

fn read_sysfs(path: &Path) -> Option<ChargeLimit> {
    let kind = sysfs_kind(path)?;
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();

    let (enabled, end) = match kind {
        SysfsKind::ConservationMode => match trimmed {
            "1" => (true, Some(80)),
            "0" => (false, None),
            _ => return None,
        },
        SysfsKind::ChargeControlEndThreshold => {
            let val: u8 = trimmed.parse().ok()?;
            if val < 100 {
                (true, Some(val))
            } else {
                (false, None)
            }
        }
    };

    Some(ChargeLimit {
        device: Some(path.to_string_lossy().into_owned()),
        supported: true,
        enabled,
        end,
        asked: None,
    })
}

fn write_sysfs(path: &Path, kind: SysfsKind, on: bool) -> Result<(), String> {
    let val = match (kind, on) {
        (SysfsKind::ConservationMode, true) => "1",
        (SysfsKind::ConservationMode, false) => "0",
        (SysfsKind::ChargeControlEndThreshold, true) => "80",
        (SysfsKind::ChargeControlEndThreshold, false) => "100",
    };

    match fs::write(path, val) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            let Some(path_str) = path.to_str() else {
                return Err(String::from("sysfs path is not valid UTF-8"));
            };
            let output = Command::new("pkexec")
                .args([
                    "sh",
                    "-c",
                    "printf '%s\\n' \"$1\" > \"$2\"",
                    "--",
                    val,
                    path_str,
                ])
                .output()
                .map_err(|err| format!("cannot run pkexec: {err}"))?;

            if output.status.success() {
                Ok(())
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                if stderr.is_empty() {
                    Err(format!("pkexec failed ({})", output.status))
                } else {
                    Err(stderr)
                }
            }
        }
        Err(error) => Err(error.to_string()),
    }
}

// the first battery UPower knows that powers the machine, not a mouse's or a phone's
fn battery(bus: Bus) -> Option<String> {
    let devices = bus.call(
        UPOWER,
        ROOT,
        "org.freedesktop.UPower",
        "EnumerateDevices",
        &[],
    );

    devices
        .list()
        .iter()
        .map(Value::text)
        .find(|&path| {
            bus.property(UPOWER, path, DEVICE, "Type").number() == BATTERY
                && bus.property(UPOWER, path, DEVICE, "PowerSupply").bool()
        })
        .map(str::to_owned)
}

fn read(device: &str) -> ChargeLimit {
    let path = Path::new(device);
    if sysfs_kind(path).is_some() {
        return read_sysfs(path).unwrap_or_else(|| ChargeLimit {
            device: Some(device.to_owned()),
            ..Default::default()
        });
    }

    read_upower(device)
}

// the device's limit as UPower says now
fn read_upower(device: &str) -> ChargeLimit {
    let bus = Bus::system();
    let property = |name| bus.property(UPOWER, device, DEVICE, name);

    // 0 is unset, and 100 stops nowhere short of full
    let end = property("ChargeEndThreshold").number();

    ChargeLimit {
        device: Some(device.to_owned()),
        supported: property("ChargeThresholdSupported").bool(),
        enabled: property("ChargeThresholdEnabled").bool(),
        end: (1.0..100.0).contains(&end).then_some(end as u8),
        asked: None,
    }
}

// the limit as read now, keeping the last ask's outcome; written only when it changed
fn publish(read: ChargeLimit) {
    let same = {
        let limit = ChargeLimit::read();
        let ChargeLimit {
            device,
            supported,
            enabled,
            end,
            ..
        } = &*limit;

        (device, supported, enabled, end)
            == (&read.device, &read.supported, &read.enabled, &read.end)
    };

    if !same {
        // the ask taken under the same lock, so one asked meanwhile is kept
        let mut limit = ChargeLimit::write();
        let asked = limit.asked.take();

        *limit = ChargeLimit { asked, ..read };
    }
}

fn follow_upower(bus: Bus, device: &str) {
    // watched before the first read, so no change between them is missed
    let changes = bus.signals_from(device, PROPERTIES, "PropertiesChanged");

    publish(read_upower(device));

    // a battery that has gone away ends the subscription, and is looked for again
    for change in changes {
        if change.arguments().first().map(Value::text) == Some(DEVICE) {
            publish(read_upower(device));
        }
    }
}

fn follow_sysfs(path: &Path) {
    let mut wakes = Wakes::watch(SYSFS_PACE, Vec::new(), &["power_supply"]);
    let mut last: Option<ChargeLimit> = None;

    while let Some(reading) = read_sysfs(path) {
        let changed = last.as_ref() != Some(&reading);
        publish(reading.clone());
        last = Some(reading);
        wakes.wait(changed);
    }
}

/*
 * runs on its own thread for good: the battery's limit read at start and on each change UPower
 * announces, or via sysfs fallback when UPower is absent, names no battery, or lacks threshold
 * support. With neither UPower nor sysfs it asks again after a backoff, and says so while it does
 */
pub fn follow() {
    let bus = Bus::system();
    let mut backoff = Backoff::new(FIRST, LONGEST);
    let mut said = false;

    loop {
        if let Some(device) = battery(bus) {
            let reading = read_upower(&device);
            if reading.supported {
                if said {
                    eprintln!("kanade: charge limit: UPower names a battery again");
                    said = false;
                }
                backoff.reset();
                follow_upower(bus, &device);
                continue;
            }

            if let Some(path) = find_sysfs() {
                said = false;
                backoff.reset();
                follow_sysfs(&path);
                continue;
            }

            said = false;
            backoff.reset();
            follow_upower(bus, &device);
            continue;
        }

        if let Some(path) = find_sysfs() {
            said = false;
            backoff.reset();
            follow_sysfs(&path);
            continue;
        }

        publish(ChargeLimit::default());

        if !said {
            eprintln!("kanade: charge limit: UPower names no battery, asking again");
            said = true;
        }

        thread::sleep(backoff.failed());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "kanade-charge-limit-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sysfs_conservation_mode_read_and_write() {
        let root = temp_dir("conservation");
        let driver = root.join("driver");
        let vpc = driver.join("VPC2004:00");
        fs::create_dir_all(&vpc).unwrap();
        let file = vpc.join(CONSERVATION_MODE);
        fs::write(&file, "1\n").unwrap();

        let found = find_sysfs_in(&driver, &root.join("devices"), &root.join("power_supply"));
        assert_eq!(found.as_deref(), Some(file.as_path()));

        let reading = read_sysfs(&file).unwrap();
        assert!(reading.supported);
        assert!(reading.enabled);
        assert_eq!(reading.end, Some(80));
        assert_eq!(said(&reading), "on, charging stops at 80%");

        write_sysfs(&file, SysfsKind::ConservationMode, false).unwrap();
        let off = read_sysfs(&file).unwrap();
        assert!(off.supported);
        assert!(!off.enabled);
        assert_eq!(off.end, None);
        assert_eq!(said(&off), "off");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sysfs_pci_and_power_supply_fallback() {
        let root = temp_dir("fallback");
        let driver = root.join("driver");
        let devices = root.join("devices");
        let power = root.join("power_supply");
        let bat = power.join("BAT0");
        fs::create_dir_all(&bat).unwrap();
        let threshold = bat.join(END_THRESHOLD);
        fs::write(&threshold, "75\n").unwrap();

        assert_eq!(
            find_sysfs_in(&driver, &devices, &power).as_deref(),
            Some(threshold.as_path())
        );

        let reading = read_sysfs(&threshold).unwrap();
        assert!(reading.supported);
        assert!(reading.enabled);
        assert_eq!(reading.end, Some(75));

        write_sysfs(&threshold, SysfsKind::ChargeControlEndThreshold, false).unwrap();
        let off = read_sysfs(&threshold).unwrap();
        assert!(off.supported);
        assert!(!off.enabled);
        assert_eq!(off.end, None);

        // pci* conservation_mode takes precedence over power_supply threshold
        let pci_node = devices.join("pci0000:00/0000:00:1f.0/PNP0C09:00/VPC2004:00");
        fs::create_dir_all(&pci_node).unwrap();
        let cons = pci_node.join(CONSERVATION_MODE);
        fs::write(&cons, "0\n").unwrap();

        assert_eq!(
            find_sysfs_in(&driver, &devices, &power).as_deref(),
            Some(cons.as_path())
        );

        let _ = fs::remove_dir_all(root);
    }
}
