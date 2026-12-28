//! Dial-only TCP transport. There is no unrestricted TCP, DNS or QUIC fallback.
use super::*;
use libp2p::{
    core::transport::{DialOpts, ListenerId, Transport, TransportError, TransportEvent},
    multiaddr::Protocol,
    tcp,
};
use std::{
    pin::Pin,
    task::{Context, Poll},
};

pub(super) struct Routed(pub crate::ConnectionSettings);

impl Transport for Routed {
    type Output = tcp::tokio::TcpStream;
    type Error = io::Error;
    type ListenerUpgrade = futures::future::Pending<io::Result<Self::Output>>;
    type Dial = futures::future::BoxFuture<'static, io::Result<Self::Output>>;

    fn listen_on(&mut self, _: ListenerId, addr: Multiaddr) -> Result<(), TransportError<Self::Error>> {
        Err(TransportError::MultiaddrNotSupported(addr))
    }
    fn remove_listener(&mut self, _: ListenerId) -> bool {
        false
    }
    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<TransportEvent<Self::ListenerUpgrade, Self::Error>> {
        Poll::Pending
    }

    fn dial(&mut self, addr: Multiaddr, _: DialOpts) -> Result<Self::Dial, TransportError<Self::Error>> {
        let unsupported = || TransportError::MultiaddrNotSupported(addr.clone());
        let mut parts = addr.iter();
        let host = parts.next().ok_or_else(unsupported)?;
        // Use the TCP records of Nova's pinned bootstrap peers. SOCKS cannot resolve TXT records.
        // Never send a DNS name supplied by another peer to a proxy that could reach private hosts.
        let (host, port) = match host {
            Protocol::Dnsaddr(name) => match name.as_ref() {
                "sg1.bootstrap.libp2p.io" => ("sing-1.bootstrap.ipni.io".into(), 4001),
                "sv15.bootstrap.libp2p.io" => ("chic-1-b.bootstrap.ipni.io".into(), 4011),
                "am6.bootstrap.libp2p.io" => ("lith-1.bootstrap.ipni.io".into(), 4001),
                "ny5.bootstrap.libp2p.io" => ("chic-1.bootstrap.ipni.io".into(), 4001),
                _ => return Err(unsupported()),
            },
            _ => {
                let ip = match host {
                    Protocol::Ip4(a) => IpAddr::V4(a),
                    Protocol::Ip6(a) => IpAddr::V6(a),
                    _ => return Err(unsupported()),
                };
                let Some(Protocol::Tcp(port)) = parts.next() else { return Err(unsupported()) };
                if !crate::torrent::swarm::public((ip, port).into()) {
                    return Err(unsupported());
                }
                (ip.to_string(), port)
            }
        };
        if parts.any(|part| !matches!(part, Protocol::P2p(_))) {
            return Err(unsupported());
        }
        let route = self.0.clone();
        Ok(Box::pin(async move {
            let stream = route.dial(&host, port, true).await?;
            stream.set_nodelay(true)?;
            Ok(tcp::tokio::TcpStream(stream))
        }))
    }
}
