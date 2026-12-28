//! UPnP mappings for the public Nova and bridge listeners.
use igd_next::{
    aio::{
        tokio::{search_gateway, Tokio},
        Gateway,
    },
    AddPortError::{ActionNotAuthorized, OnlyPermanentLeasesSupported},
    PortMappingProtocol::{self, TCP, UDP},
    SearchOptions,
};
use std::{net::SocketAddr, time::Duration};
use tokio::{net::UdpSocket, time::timeout};
use tokio_util::sync::CancellationToken;

/// A router closes the port this long after it last heard of Nova.
const LEASE: Duration = Duration::from_secs(30 * 60);
/// How often it is asked, as it can restart or be another one.
const AGAIN: Duration = Duration::from_secs(10 * 60);
/// After this time it is left as it is.
const CLOSING: Duration = Duration::from_secs(2);
/// People see this in the list of their router.
const NAME: &str = "Nova";

pub(crate) type Port = (PortMappingProtocol, u16);
pub(crate) type External = (PortMappingProtocol, SocketAddr);

/// The bridge can listen on either or both transports on the same port.
pub(crate) fn forward(port: u16, tcp: bool, udp: bool, stop: CancellationToken) {
    if cfg!(test) {
        return;
    }
    let mut ports = Vec::new();
    if tcp {
        ports.push((TCP, port));
    }
    if udp {
        ports.push((UDP, port));
    }
    tokio::spawn(keep(ports, stop, None, None));
}

/// The public discovery runtime also needs to know which external addresses
/// are usable, and must let pending deletions finish before it exits.
#[derive(Default)]
pub(crate) struct Mappings {
    ports: Vec<Port>,
    task: Option<(CancellationToken, tokio::task::JoinHandle<()>)>,
    addresses: Option<tokio::sync::watch::Receiver<Vec<External>>>,
}

impl Mappings {
    pub async fn close(&mut self) {
        if let Some((stop, task)) = &mut self.task {
            stop.cancel();
            let _ = task.await;
        }
        *self = Self::default();
    }

    pub async fn update(&mut self, ports: Vec<Port>, gateway: Option<SocketAddr>) -> Vec<External> {
        if ports != self.ports {
            self.close().await;
            if !ports.is_empty() && (!cfg!(test) || gateway.is_some()) {
                let stop = CancellationToken::new();
                let (tx, rx) = tokio::sync::watch::channel(Vec::new());
                let task = tokio::spawn(keep(ports.clone(), stop.clone(), gateway, Some(tx)));
                self.task = Some((stop, task));
                self.addresses = Some(rx);
            }
            self.ports = ports;
        }
        self.addresses.as_ref().map(|rx| rx.borrow().clone()).unwrap_or_default()
    }
}

async fn keep(
    ports: Vec<Port>,
    stop: CancellationToken,
    gateway: Option<SocketAddr>,
    published: Option<tokio::sync::watch::Sender<Vec<External>>>,
) {
    let mut open: Vec<(Gateway<Tokio>, Port)> = vec![];
    let ask = async {
        loop {
            let mut search = SearchOptions::default();
            if let Some(at) = gateway {
                search.broadcast_address = at;
            }
            let mut mapped = Vec::new();
            if let Ok(router) = search_gateway(search).await {
                for &(protocol, port) in &ports {
                    if add(&router, protocol, port).await.is_some() {
                        mapped.push((protocol, port));
                        if !open.iter().any(|(at, p)| at.addr == router.addr && *p == (protocol, port)) {
                            open.push((router.clone(), (protocol, port)));
                        }
                    }
                }
                if let Some(tx) = &published {
                    let mut external = Vec::new();
                    if !mapped.is_empty() {
                        if let Ok(std::net::IpAddr::V4(ip)) = router.get_external_ip().await {
                            for (protocol, port) in mapped {
                                let addr = SocketAddr::from((ip, port));
                                if crate::torrent::swarm::public(addr) {
                                    external.push((protocol, addr));
                                }
                            }
                        }
                    }
                    tx.send_replace(external);
                }
            } else if let Some(tx) = &published {
                tx.send_replace(Vec::new());
            }
            tokio::time::sleep(AGAIN).await;
        }
    };
    tokio::select! {
        _ = stop.cancelled() => (),
        _ = ask => (),
    }
    let close = open.iter().map(|(router, (protocol, port))| router.remove_port(*protocol, *port));
    let _ = timeout(CLOSING, futures::future::join_all(close)).await;
}

async fn add(router: &Gateway<Tokio>, protocol: PortMappingProtocol, port: u16) -> Option<()> {
    let own = SocketAddr::new(address(router.addr).await?, port);
    let open = |lease| router.add_port(protocol, port, own, lease, NAME);
    match open(LEASE.as_secs() as u32).await {
        // Some routers call a lease that they do not support an error of another kind.
        Err(OnlyPermanentLeasesSupported | ActionNotAuthorized) => open(0).await.ok(),
        result => result.ok(),
    }
}

/// The address that the router knows this device by.
async fn address(router: SocketAddr) -> Option<std::net::IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    socket.connect(router).await.ok()?;
    Some(socket.local_addr().ok()?.ip())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        sync::mpsc,
    };

    /// Tells of each port that it is asked to open or close. It has no leases that end.
    pub(crate) fn router() -> (SocketAddr, mpsc::Receiver<String>) {
        let (udp, tcp) =
            (std::net::UdpSocket::bind("127.0.0.1:0").unwrap(), std::net::TcpListener::bind("127.0.0.1:0").unwrap());
        let (at, web) = (udp.local_addr().unwrap(), tcp.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut buffer = [0; 2048];
            while let Ok((_, from)) = udp.recv_from(&mut buffer) {
                let reply = format!("HTTP/1.1 200 OK\r\nLOCATION: http://{web}/root.xml\r\n\r\n");
                udp.send_to(reply.as_bytes(), from).unwrap();
            }
        });
        let (tell, told) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in tcp.incoming() {
                let mut stream = BufReader::new(stream.unwrap());
                let (mut path, mut size) = (String::new(), 0);
                stream.read_line(&mut path).unwrap();
                loop {
                    let mut line = String::new();
                    stream.read_line(&mut line).unwrap();
                    if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                        size = n.trim().parse().unwrap();
                    }
                    if line.trim().is_empty() {
                        break;
                    }
                }
                let mut body = vec![0; size];
                stream.read_exact(&mut body).unwrap();
                let body = String::from_utf8(body).unwrap();
                let value = |name: &str| {
                    let rest = body.split_once(&format!("<{name}>"))?.1;
                    Some(rest.split_once('<')?.0.to_owned())
                };
                let envelope = |inner: &str| {
                    format!("<s:Envelope xmlns:s=\"s\" xmlns:u=\"u\"><s:Body>{inner}</s:Body></s:Envelope>")
                };
                let reply = if path.contains("/root.xml") {
                    "<root><device><serviceList><service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:2</serviceType><SCPDURL>/actions.xml</SCPDURL><controlURL>/control</controlURL></service></serviceList></device></root>".into()
                } else if path.contains("/actions.xml") {
                    let action = |name: &str, takes: &str| {
                        let takes = takes
                            .split(' ')
                            .map(|a| format!("<argument><name>{a}</name><direction>in</direction></argument>"));
                        format!(
                            "<action><name>{name}</name><argumentList>{}</argumentList></action>",
                            takes.collect::<String>()
                        )
                    };
                    let add = "NewRemoteHost NewExternalPort NewProtocol NewInternalPort NewInternalClient NewEnabled NewPortMappingDescription NewLeaseDuration";
                    let delete = "NewRemoteHost NewExternalPort NewProtocol";
                    let actions = action("AddPortMapping", add) + &action("DeletePortMapping", delete);
                    format!("<scpd><actionList>{actions}</actionList></scpd>")
                } else if body.contains("GetExternalIPAddress") {
                    envelope("<u:GetExternalIPAddressResponse><NewExternalIPAddress>93.184.216.34</NewExternalIPAddress></u:GetExternalIPAddressResponse>")
                } else if value("NewLeaseDuration").is_some_and(|n| n != "0") {
                    envelope("<s:Fault><detail><UPnPError><errorCode>725</errorCode><errorDescription>OnlyPermanentLeasesSupported</errorDescription></UPnPError></detail></s:Fault>")
                } else {
                    let names = [
                        "NewProtocol",
                        "NewExternalPort",
                        "NewInternalClient",
                        "NewInternalPort",
                        "NewPortMappingDescription",
                    ];
                    let _ = tell.send(names.iter().filter_map(|n| value(n)).collect::<Vec<_>>().join(" "));
                    let done = if body.contains("DeletePortMapping") { "Delete" } else { "Add" };
                    envelope(&format!("<u:{done}PortMappingResponse/>"))
                };
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", reply.len());
                stream.get_mut().write_all((head + &reply).as_bytes()).unwrap();
            }
        });
        (at, told)
    }

    #[test]
    fn a_router_opens_the_port_and_closes_it_at_the_end() {
        let (at, told) = router();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let stop = CancellationToken::new();
        let work = runtime.spawn(keep(vec![(TCP, 4567), (UDP, 4567)], stop.clone(), Some(at), None));
        let next = || told.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(next(), "TCP 4567 127.0.0.1 4567 Nova");
        assert_eq!(next(), "UDP 4567 127.0.0.1 4567 Nova");
        // It may still be busy with the last answer.
        std::thread::sleep(Duration::from_millis(200));
        stop.cancel();
        runtime.block_on(work).unwrap();
        let mut closed = [next(), next()];
        closed.sort();
        assert_eq!(closed, ["TCP 4567", "UDP 4567"]);
    }
}
