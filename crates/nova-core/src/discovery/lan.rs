//! The local networks: which interfaces to use, and how to reach all of them.
use super::{MULTICAST_GROUP, PORT};
use if_addrs::{IfAddr, IfOperStatus};
use socket2::SockRef;
use std::net::{Ipv4Addr, UdpSocket};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Interface {
    addr: Ipv4Addr,
    broadcast: Option<Ipv4Addr>,
}

/// Every interface a peer could be on. A closed network needs no default route.
/// Loopback counts only when there is nothing else.
pub(super) fn interfaces() -> Vec<Interface> {
    let all = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| {
            !i.is_p2p()
                && !matches!(
                    i.oper_status,
                    IfOperStatus::Down | IfOperStatus::NotPresent | IfOperStatus::LowerLayerDown
                )
        })
        .filter_map(|i| match i.addr {
            IfAddr::V4(v4) => Some(Interface { addr: v4.ip, broadcast: v4.broadcast }),
            IfAddr::V6(_) => None,
        })
        .collect();
    select(all)
}

fn select(mut all: Vec<Interface>) -> Vec<Interface> {
    if all.iter().any(|i| !i.addr.is_loopback()) {
        all.retain(|i| !i.addr.is_loopback());
    }
    all
}

#[cfg(test)]
pub(super) const LOOPBACK: Interface = Interface { addr: Ipv4Addr::LOCALHOST, broadcast: None };

#[test]
fn every_interface_is_used_and_loopback_only_alone() {
    let a = Interface { addr: Ipv4Addr::new(192, 0, 2, 1), broadcast: None };
    let b = Interface { addr: Ipv4Addr::new(192, 0, 2, 2), broadcast: None };
    assert_eq!(select(vec![a, LOOPBACK, b]), [a, b]);
    assert_eq!(select(vec![LOOPBACK]), [LOOPBACK]);
}

/// Join on the default interface and on each of the others. Joining again is harmless, and is needed after an
/// interface went away and came back.
pub(super) fn join(listener: &UdpSocket, interfaces: &[Interface]) {
    let _ = listener.join_multicast_v4(&MULTICAST_GROUP, &Ipv4Addr::UNSPECIFIED);
    for i in interfaces {
        let _ = listener.join_multicast_v4(&MULTICAST_GROUP, &i.addr);
    }
}

pub(super) fn multicast(socket: &UdpSocket, interfaces: &[Interface], message: &[u8]) -> bool {
    let mut sent = false;
    for i in interfaces {
        sent |= SockRef::from(socket).set_multicast_if_v4(&i.addr).is_ok()
            && socket.send_to(message, (MULTICAST_GROUP, PORT)).is_ok();
    }
    sent
}

pub(super) fn broadcast(socket: &UdpSocket, interfaces: &[Interface], message: &[u8]) {
    for i in interfaces {
        let _ = socket.send_to(message, (i.broadcast.unwrap_or(Ipv4Addr::BROADCAST), PORT));
    }
}
