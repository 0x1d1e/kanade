//! Single kernel `NETLINK_KOBJECT_UEVENT` listener shared by uevent-driven sources (`battery`,
//! `osd`). Replaces per-subsystem `udevadm monitor` processes with one safe netlink socket.

use std::os::fd::OwnedFd;
use std::sync::Mutex;
use std::sync::mpsc::Sender;

use kanade_runtime::MutexExt;
use rustix::io::Errno;
use rustix::net::netlink::{KOBJECT_UEVENT, SocketAddrNetlink};
use rustix::net::{AddressFamily, RecvFlags, SocketFlags, SocketType, bind, recvfrom, socket_with};

use super::wake::Message;
use crate::supervise;

const KERNEL_GROUP: u32 = 1;
const PACKET_BUFFER: usize = 8192;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Unstarted,
    Starting,
    Up,
    Down,
}

struct Subscriber {
    id: u64,
    subsystem: &'static str,
    send: Sender<Message>,
}

struct State {
    status: Status,
    next_id: u64,
    subscribers: Vec<Subscriber>,
}

static STATE: Mutex<State> = Mutex::new(State {
    status: Status::Unstarted,
    next_id: 1,
    subscribers: Vec::new(),
});

/// Unsubscribes a uevent listener on drop.
pub(super) struct Subscription {
    id: u64,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        STATE
            .locked()
            .subscribers
            .retain(|subscriber| subscriber.id != self.id);
    }
}

/// Subscribes `send` to kernel uevents matching `subsystem` (`Up` / `Down` / `Announced`).
pub(super) fn subscribe(subsystem: &'static str, send: Sender<Message>) -> Subscription {
    let (id, should_spawn) = {
        let mut state = STATE.locked();
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);

        if state.status == Status::Up {
            let _ = send.send(Message::Up);
        }

        state.subscribers.push(Subscriber {
            id,
            subsystem,
            send,
        });

        let should_spawn = state.status == Status::Unstarted;
        if should_spawn {
            state.status = Status::Starting;
        }
        (id, should_spawn)
    };

    if should_spawn {
        supervise::spawn("uevent", listen);
    }

    Subscription { id }
}

/// Extracts `SUBSYSTEM=<name>` from a NUL-delimited kernel uevent packet.
pub fn subsystem(packet: &[u8]) -> Option<&str> {
    packet
        .split(|&byte| byte == 0)
        .find_map(|field| field.strip_prefix(b"SUBSYSTEM="))
        .and_then(|value| std::str::from_utf8(value).ok())
}

fn open_socket() -> Result<OwnedFd, Errno> {
    let fd = socket_with(
        AddressFamily::NETLINK,
        SocketType::DGRAM,
        SocketFlags::CLOEXEC,
        Some(KOBJECT_UEVENT),
    )?;
    bind(&fd, &SocketAddrNetlink::new(0, KERNEL_GROUP))?;
    Ok(fd)
}

fn listen() {
    // If a panic restarted `listen`, tell existing subscribers the listener went down before
    // reopening the socket so `down` counts remain accurate.
    {
        let mut state = STATE.locked();
        if state.status == Status::Up {
            state.status = Status::Starting;
            for subscriber in &state.subscribers {
                let _ = subscriber.send.send(Message::Down);
            }
        }
    }

    let fd = match open_socket() {
        Ok(fd) => fd,
        Err(error) => {
            eprintln!("kanade: cannot listen for uevents ({error}), polling instead");
            STATE.locked().status = Status::Down;
            return;
        }
    };

    {
        let mut state = STATE.locked();
        state.status = Status::Up;
        for subscriber in &state.subscribers {
            let _ = subscriber.send.send(Message::Up);
        }
    }

    let mut buffer = [0_u8; PACKET_BUFFER];
    loop {
        match recvfrom(&fd, &mut buffer, RecvFlags::empty()) {
            Ok((len, _, addr)) => {
                // Only kernel-originated uevents (pid == 0); ignore userspace netlink packets.
                let from_kernel = addr
                    .and_then(|addr| SocketAddrNetlink::try_from(addr).ok())
                    .is_some_and(|netlink| netlink.pid() == 0);
                if !from_kernel {
                    continue;
                }

                let Some(sub) = subsystem(&buffer[..len]) else {
                    continue;
                };

                let state = STATE.locked();
                for subscriber in &state.subscribers {
                    if subscriber.subsystem == sub {
                        let _ = subscriber.send.send(Message::Announced);
                    }
                }
            }
            Err(Errno::INTR) => continue,
            Err(Errno::NOBUFS) => {
                // Socket buffer overran; wake all subscribers so none miss a change.
                let state = STATE.locked();
                for subscriber in &state.subscribers {
                    let _ = subscriber.send.send(Message::Announced);
                }
            }
            Err(error) => {
                eprintln!("kanade: lost uevent listener ({error}), polling instead");
                let mut state = STATE.locked();
                state.status = Status::Down;
                for subscriber in &state.subscribers {
                    let _ = subscriber.send.send(Message::Down);
                }
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subsystem_parses_nul_delimited_uevent_fields() {
        let power = b"change@/devices/LNXSYSTM:00/power_supply/AC\0ACTION=change\0DEVPATH=/devices/LNXSYSTM:00/power_supply/AC\0SUBSYSTEM=power_supply\0SEQNUM=42\0";
        assert_eq!(subsystem(power), Some("power_supply"));

        let backlight = b"change@/devices/pci0000:00/backlight/intel_backlight\0ACTION=change\0SUBSYSTEM=backlight\0";
        assert_eq!(subsystem(backlight), Some("backlight"));

        assert_eq!(subsystem(b"ACTION=change\0DEVNAME=sda\0"), None);
        assert_eq!(subsystem(b""), None);
        assert_eq!(subsystem(b"SUBSYSTEM=\xff\xfe\0"), None);
    }
}
