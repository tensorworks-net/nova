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
    let all: Vec<_> = if_addrs::get_if_addrs()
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
            IfAddr::V4(v4) => Some((v4.is_loopback(), Interface { addr: v4.ip, broadcast: v4.broadcast })),
            IfAddr::V6(_) => None,
        })
        .collect();
    let outside = all.iter().any(|(loopback, _)| !loopback);
    all.into_iter().filter(|(loopback, _)| !(outside && *loopback)).map(|(_, i)| i).collect()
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
