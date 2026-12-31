//! Shared outbound route for Nova transports and bridges.
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    net::{IpAddr, SocketAddr},
};
use zeroize::Zeroizing;

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProxyPassword(Zeroizing<String>);
impl fmt::Debug for ProxyPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}
impl ProxyPassword {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub(crate) fn value(&self) -> &str {
        &self.0
    }
}
impl From<String> for ProxyPassword {
    fn from(value: String) -> Self {
        Self(Zeroizing::new(value))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyType {
    Socks4,
    #[default]
    Socks5,
    Http,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectionSettings {
    /// Map active public listeners on direct connections.
    pub upnp: bool,
    /// Keep the original host:port representation to read earlier SOCKS5 profiles.
    pub proxy: Option<String>,
    pub proxy_type: ProxyType,
    pub proxy_lookup: bool,
    pub proxy_auth: bool,
    pub proxy_username: String,
    // Persisted only by the profile writer. Never sent to CLI output or a catalog.
    #[serde(skip)]
    pub proxy_password: ProxyPassword,
    pub interface: String,
    pub bind_ip: Option<IpAddr>,
    pub dns_server: Option<IpAddr>,
}

impl Default for ConnectionSettings {
    fn default() -> Self {
        Self {
            upnp: true,
            proxy: None,
            proxy_type: ProxyType::Socks5,
            proxy_lookup: true,
            proxy_auth: false,
            proxy_username: String::new(),
            proxy_password: Default::default(),
            interface: String::new(),
            bind_ip: None,
            dns_server: None,
        }
    }
}

impl ConnectionSettings {
    /// A saved password is valid only for the endpoint and account it was entered for.
    pub fn update_password(&mut self, password: Option<String>, before: &Self) {
        if !self.proxy_auth || self.proxy.is_none() {
            self.proxy_password = ProxyPassword::default();
        } else if let Some(new) = password {
            self.proxy_password = new.into();
        } else if self.proxy != before.proxy
            || self.proxy_type != before.proxy_type
            || self.proxy_username != before.proxy_username
        {
            self.proxy_password = ProxyPassword::default();
        }
    }

    pub fn endpoint(&self) -> Result<Option<(&str, u16)>, String> {
        let Some(addr) = &self.proxy else { return Ok(None) };
        let error = "Enter a proxy hostname or IP address and a port from 1 to 65535.";
        let (host, port) = addr.rsplit_once(':').ok_or(error)?;
        let port = port.parse::<u16>().ok().filter(|p| *p > 0).ok_or(error)?;
        let host = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(host);
        if let Ok(ip) = host.parse::<IpAddr>() {
            if ip.is_multicast() || ip.is_unspecified() {
                return Err(error.into());
            }
        } else if host.len() > 253
            || host.split('.').any(|l| {
                l.is_empty()
                    || l.len() > 63
                    || l.starts_with('-')
                    || l.ends_with('-')
                    || !l.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
            || host.bytes().all(|c| c.is_ascii_digit() || c == b'.')
        {
            return Err(error.into());
        }
        Ok(Some((host, port)))
    }

    pub fn validate(&self) -> Result<(), String> {
        self.endpoint()?;
        if self.proxy.is_some() {
            if self.proxy_auth {
                if self.proxy_type == ProxyType::Socks4 {
                    return Err("SOCKS4 does not support password authentication.".into());
                }
                if !(1..=255).contains(&self.proxy_username.len())
                    || !(1..=255).contains(&self.proxy_password.value().len())
                    || self.proxy_type == ProxyType::Http && self.proxy_username.contains(':')
                {
                    return Err(
                        "Enter a proxy username and password of 1–255 bytes. HTTP usernames cannot contain a colon."
                            .into(),
                    );
                }
            }
        }
        if self.bind_ip.is_some_and(|ip| ip.is_multicast() || ip.is_unspecified())
            || self.dns_server.is_some_and(|ip| ip.is_multicast() || ip.is_unspecified())
        {
            return Err("Choose a specific IP address.".into());
        }
        Ok(())
    }
    pub fn bound(&self) -> bool {
        !self.interface.is_empty() || self.bind_ip.is_some()
    }
    pub fn restricted(&self) -> bool {
        self.bound() || self.proxy.is_some()
    }
    pub fn remote_dns(&self) -> bool {
        self.proxy.is_some()
            && match self.proxy_type {
                ProxyType::Socks5 => self.proxy_lookup,
                ProxyType::Socks4 => false,
                ProxyType::Http => true,
            }
    }
}

use crate::protocol::err;
use std::{io, path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpSocket, TcpStream},
};

pub(crate) fn load(base: &Path) -> io::Result<ConnectionSettings> {
    let config = crate::extensions::load(crate::access::profile(base)).map_err(io::Error::other)?.connection;
    config.validate().map_err(io::Error::other)?;
    Ok(config)
}

impl crate::Nova {
    pub fn connection_settings(&self) -> Result<ConnectionSettings, String> {
        load(self.directory()).map_err(err)
    }
}

/// Require the selected adapter to still own the address on *each* dial.
/// A disconnected VPN must never select an address from a different adapter.
impl ConnectionSettings {
    pub fn interfaces() -> Vec<(String, IpAddr)> {
        let mut all: Vec<_> = if_addrs::get_if_addrs()
            .unwrap_or_default()
            .into_iter()
            .filter(|i| {
                i.oper_status != if_addrs::IfOperStatus::Down && !i.ip().is_unspecified() && !i.ip().is_multicast()
            })
            .map(|i| (i.name.clone(), i.ip()))
            .collect();
        all.sort();
        all.dedup();
        all
    }

    pub(crate) fn binding(&self, v4: Option<bool>) -> io::Result<Option<if_addrs::Interface>> {
        if !self.bound() {
            return Ok(None);
        }
        if_addrs::get_if_addrs()?
            .into_iter()
            .filter(|i| {
                i.oper_status != if_addrs::IfOperStatus::Down
                    && (self.interface.is_empty() || i.name == self.interface)
                    && self.bind_ip.is_none_or(|ip| i.ip() == ip)
                    && v4.is_none_or(|v| i.ip().is_ipv4() == v)
            })
            .min_by_key(|i| !i.ip().is_ipv4())
            .map(Some)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "The selected network interface or IP address is unavailable. Traffic is blocked.",
                )
            })
    }

    async fn socket(&self, addr: SocketAddr) -> io::Result<TcpStream> {
        let Some(binding) = self.binding(Some(addr.is_ipv4()))? else { return TcpStream::connect(addr).await };
        let tcp = if addr.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
        #[cfg(target_os = "linux")]
        socket2::SockRef::from(&tcp).bind_device(Some(binding.name.as_bytes()))?;
        #[cfg(target_os = "macos")]
        {
            let index = binding
                .index
                .and_then(std::num::NonZeroU32::new)
                .ok_or_else(|| io::Error::other("No adapter index"))?;
            if addr.is_ipv4() {
                socket2::SockRef::from(&tcp).bind_device_by_index_v4(Some(index))?
            } else {
                socket2::SockRef::from(&tcp).bind_device_by_index_v6(Some(index))?
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawSocket;
            use windows_sys::Win32::Networking::WinSock::{
                setsockopt, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF, IP_UNICAST_IF,
            };
            let index = binding.index.filter(|i| *i != 0).ok_or_else(|| io::Error::other("No adapter index"))?;
            // Winsock takes the IPv4 index in network order and the IPv6 index in host order.
            let (level, key, index) = if addr.is_ipv4() {
                (IPPROTO_IP, IP_UNICAST_IF, index.to_be())
            } else {
                (IPPROTO_IPV6, IPV6_UNICAST_IF, index)
            };
            // SAFETY: tcp owns this socket and the DWORD lives through the call.
            if unsafe { setsockopt(tcp.as_raw_socket() as _, level, key, (&index as *const u32).cast(), 4) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        tcp.bind((binding.ip(), 0).into())?;
        tcp.connect(addr).await
    }

    // A name from a DNS reply is complete, and only equals one that is marked so too.
    fn full_name(host: &str) -> io::Result<hickory_proto::rr::Name> {
        let mut name = hickory_proto::rr::Name::from_ascii(host).map_err(io::Error::other)?;
        name.set_fqdn(true);
        Ok(name)
    }

    /// VPN name resolution uses a DNS server reached through the selected interface.
    pub(crate) async fn lookup(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(vec![(ip, port).into()]);
        }
        if !self.bound() {
            return Ok(tokio::net::lookup_host((host, port)).await?.collect());
        }
        let dns = self
            .dns_server
            .ok_or_else(|| io::Error::other("Set a DNS server for the selected interface or use a numeric address."))?;
        use hickory_proto::{
            op::{Message, Query},
            rr::{RData, RecordType},
        };
        let mut answers = vec![];
        for ty in [RecordType::A, RecordType::AAAA] {
            if self.binding(Some(ty == RecordType::A)).is_err() {
                continue;
            }
            let mut query = Message::query();
            query.metadata.recursion_desired = true;
            query.add_query(Query::query(Self::full_name(host)?, ty));
            let bytes = query.to_vec().map_err(io::Error::other)?;
            let mut tcp = self.socket((dns, 53).into()).await?;
            tcp.write_u16(bytes.len() as u16).await?;
            tcp.write_all(&bytes).await?;
            let mut data = vec![0; tcp.read_u16().await? as usize];
            tcp.read_exact(&mut data).await?;
            let response = Message::from_vec(&data).map_err(io::Error::other)?;
            if response.metadata.id != query.metadata.id || response.queries != query.queries {
                return Err(io::Error::other("Unexpected DNS response"));
            }
            for record in response.answers {
                let ip = match record.data {
                    RData::A(a) => IpAddr::V4(a.0),
                    RData::AAAA(a) => IpAddr::V6(a.0),
                    _ => continue,
                };
                answers.push((ip, port).into());
            }
            if !answers.is_empty() {
                break;
            }
        }
        Ok(answers)
    }

    pub(crate) async fn dial(&self, host: &str, port: u16, public_only: bool) -> io::Result<TcpStream> {
        self.validate().map_err(io::Error::other)?;
        let proxy = self.endpoint().map_err(io::Error::other)?;
        let (connect_host, connect_port) = proxy.unwrap_or((host, port));
        let mut last = io::Error::other("No usable address for the selected connection");
        for addr in self.lookup(connect_host, connect_port).await? {
            if proxy.is_none() && public_only && !crate::torrent::swarm::public(addr) {
                continue;
            }
            let tcp = match self.socket(addr).await {
                Ok(s) => s,
                Err(e) => {
                    last = e;
                    continue;
                }
            };
            if proxy.is_none() {
                return Ok(tcp);
            }
            let target = if let Ok(ip) = host.parse::<IpAddr>() {
                Some(SocketAddr::new(ip, port))
            } else if self.remote_dns() {
                None
            } else {
                Some(
                    self.lookup(host, port)
                        .await?
                        .into_iter()
                        .find(|a| {
                            (!public_only || crate::torrent::swarm::public(*a))
                                && (self.proxy_type != ProxyType::Socks4 || a.is_ipv4())
                        })
                        .ok_or_else(|| io::Error::other("No suitable proxy target"))?,
                )
            };
            if public_only && target.is_some_and(|a| !crate::torrent::swarm::public(a)) {
                return Err(io::Error::other("Not a public address"));
            }
            let failure = |e: tokio_socks::Error| io::Error::other(format!("Proxy connection failed: {e}"));
            use tokio_socks::{
                tcp::{Socks4Stream, Socks5Stream},
                TargetAddr,
            };
            return match self.proxy_type {
                ProxyType::Socks4 => {
                    let a = target.ok_or_else(|| io::Error::other("SOCKS4 needs IPv4"))?;
                    if !a.is_ipv4() {
                        return Err(io::Error::other("SOCKS4 needs IPv4"));
                    }
                    Socks4Stream::connect_with_socket(tcp, a).await.map(|s| s.into_inner()).map_err(failure)
                }
                ProxyType::Socks5 => {
                    let dest = target.map(TargetAddr::Ip).unwrap_or_else(|| TargetAddr::Domain(host.into(), port));
                    let tunnel = if self.proxy_auth {
                        Socks5Stream::connect_with_password_and_socket(
                            tcp,
                            dest,
                            &self.proxy_username,
                            self.proxy_password.value(),
                        )
                        .await
                    } else {
                        Socks5Stream::connect_with_socket(tcp, dest).await
                    };
                    tunnel.map(|s| s.into_inner()).map_err(failure)
                }
                ProxyType::Http => {
                    let authority = match target {
                        Some(a) => a.to_string(),
                        None => {
                            let name = url::Host::parse(host).map_err(io::Error::other)?;
                            format!("{name}:{port}")
                        }
                    };
                    self.tunnel(tcp, &authority).await
                }
            };
        }
        Err(last)
    }

    async fn tunnel(&self, mut tcp: TcpStream, authority: &str) -> io::Result<TcpStream> {
        let mut request = Zeroizing::new(format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n"));
        if self.proxy_auth {
            let credentials = Zeroizing::new(format!("{}:{}", self.proxy_username, self.proxy_password.value()));
            request.push_str("Proxy-Authorization: Basic ");
            request.push_str(&data_encoding::BASE64.encode(credentials.as_bytes()));
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        tcp.write_all(request.as_bytes()).await?;
        let mut response = vec![];
        // Do not consume any of the peer greeting after the response headers.
        while response.len() < 16384 {
            response.push(tcp.read_u8().await?);
            if response.ends_with(b"\r\n\r\n") {
                let line = response.split(|&c| c == b'\n').next().unwrap_or_default();
                if line.starts_with(b"HTTP/1.") && line.get(9..12) == Some(b"200") {
                    return Ok(tcp);
                }
                return Err(io::Error::other("HTTP proxy refused CONNECT. Check authentication and the target port."));
            }
        }
        Err(io::Error::other("Oversized proxy response"))
    }

    pub(crate) fn blocking(&self, host: &str, port: u16, timeout: Duration) -> io::Result<std::net::TcpStream> {
        let work = || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            let socket = runtime
                .block_on(async { tokio::time::timeout(timeout, self.dial(host, port, false)).await? })?
                .into_std()?;
            socket.set_nonblocking(false)?;
            Ok(socket)
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::scope(|s| s.spawn(work).join().map_err(|_| io::Error::other("Connection worker stopped"))?)
        } else {
            work()
        }
    }

    fn http_proxy(&self) -> Result<Option<reqwest::Proxy>, String> {
        let Some((host, port)) = self.endpoint()? else { return Ok(None) };
        let scheme = match self.proxy_type {
            ProxyType::Socks4 => "socks4",
            ProxyType::Socks5 if self.remote_dns() => "socks5h",
            ProxyType::Socks5 => "socks5",
            ProxyType::Http => "http",
        };
        let host = if host.contains(':') { format!("[{host}]") } else { host.into() };
        let mut proxy = reqwest::Proxy::all(format!("{scheme}://{host}:{port}")).map_err(err)?;
        if self.proxy_auth {
            proxy = proxy.basic_auth(&self.proxy_username, self.proxy_password.value())
        }
        Ok(Some(proxy))
    }
}

struct Resolver(ConnectionSettings);
impl reqwest::dns::Resolve for Resolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let route = self.0.clone();
        Box::pin(async move {
            let proxy =
                route.endpoint().map_err(io::Error::other)?.is_some_and(|(p, _)| p.eq_ignore_ascii_case(name.as_str()));
            let mut addresses = route.lookup(name.as_str(), 1).await?;
            addresses.retain(|a| proxy || crate::torrent::swarm::public(*a));
            Ok(Box::new(addresses.into_iter().map(|a| SocketAddr::new(a.ip(), 0))) as reqwest::dns::Addrs)
        })
    }
}
macro_rules! route_http {
    ($method:ident,$builder:ty) => {
        impl ConnectionSettings {
            pub(crate) fn $method(&self, builder: $builder) -> Result<$builder, String> {
                self.validate()?;
                let mut builder = builder.no_proxy().dns_resolver(Arc::new(Resolver(self.clone())));
                if let Some(adapter) = self.binding(None).map_err(err)? {
                    builder = builder.local_address(adapter.ip());
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    {
                        builder = builder.interface(&adapter.name);
                    }
                }
                if let Some(proxy) = self.http_proxy()? {
                    builder = builder.proxy(proxy)
                }
                Ok(builder)
            }
        }
    };
}
route_http!(http, reqwest::ClientBuilder);
route_http!(http_blocking, reqwest::blocking::ClientBuilder);

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    async fn server(kind: ProxyType, auth: bool) -> (TcpListener, ConnectionSettings) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let c = ConnectionSettings {
            proxy: Some(l.local_addr().unwrap().to_string()),
            proxy_type: kind,
            proxy_auth: auth,
            proxy_username: "user".into(),
            proxy_password: String::from("pass").into(),
            ..Default::default()
        };
        (l, c)
    }

    async fn receive(s: &mut TcpStream, n: usize) -> Vec<u8> {
        let mut v = vec![0; n];
        s.read_exact(&mut v).await.unwrap();
        v
    }
    async fn headers(s: &mut TcpStream) -> String {
        let mut bytes = vec![];
        while !bytes.ends_with(b"\r\n\r\n") {
            bytes.push(s.read_u8().await.unwrap());
            assert!(bytes.len() < 4096);
        }
        String::from_utf8(bytes).unwrap()
    }

    #[tokio::test]
    async fn socks5_auth_and_proxy_dns_for_peer_and_http() {
        let (l, c) = server(ProxyType::Socks5, true).await;
        let mock = tokio::spawn(async move {
            for http in [false, true] {
                let (mut s, _) = l.accept().await.unwrap();
                assert_eq!(s.read_u8().await.unwrap(), 5);
                let n = s.read_u8().await.unwrap();
                assert!(receive(&mut s, n.into()).await.contains(&2));
                s.write_all(&[5, 2]).await.unwrap();
                assert_eq!(receive(&mut s, 11).await, b"\x01\x04user\x04pass");
                s.write_all(&[1, 0]).await.unwrap();
                assert_eq!(receive(&mut s, 5).await, [5, 1, 0, 3, 12]);
                assert_eq!(receive(&mut s, 12).await, b"mock.invalid");
                assert_eq!(s.read_u16().await.unwrap(), 80);
                s.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 1]).await.unwrap();
                if http {
                    let h = headers(&mut s).await;
                    assert!(!h.to_lowercase().contains("proxy-authorization"));
                    s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await.unwrap();
                } else {
                    s.write_all(b"ok").await.unwrap();
                }
            }
        });
        let mut tcp = c.dial("mock.invalid", 80, false).await.unwrap();
        assert_eq!(receive(&mut tcp, 2).await, b"ok");
        let client = c.http(reqwest::Client::builder().timeout(Duration::from_secs(4))).unwrap().build().unwrap();
        assert_eq!(client.get("http://mock.invalid").send().await.unwrap().text().await.unwrap(), "ok");
        mock.await.unwrap();
    }
    #[tokio::test]
    async fn socks4_and_http_connect_negotiate_before_sending_peer_data() {
        for kind in [ProxyType::Socks4, ProxyType::Http] {
            let (l, c) = server(kind, kind == ProxyType::Http).await;
            let mock = tokio::spawn(async move {
                let (mut s, _) = l.accept().await.unwrap();
                if kind == ProxyType::Socks4 {
                    assert_eq!(receive(&mut s, 9).await, [4, 1, 0, 80, 1, 1, 1, 1, 0]);
                    s.write_all(&[0, 90, 0, 80, 1, 1, 1, 1]).await.unwrap();
                } else {
                    let h = headers(&mut s).await;
                    assert!(h.starts_with("CONNECT 1.1.1.1:80 HTTP/1.1\r\n"));
                    assert!(h.contains("Proxy-Authorization: Basic dXNlcjpwYXNz\r\n"));
                    s.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
                }
                s.write_all(b"ok").await.unwrap();
            });
            let mut tcp = c.dial("1.1.1.1", 80, false).await.unwrap();
            assert_eq!(receive(&mut tcp, 2).await, b"ok");
            mock.await.unwrap();
        }
    }
    #[tokio::test]
    async fn missing_adapter_or_refused_proxy_never_falls_back() {
        let (l, mut c) = server(ProxyType::Http, false).await;
        let addr = l.local_addr().unwrap();
        let mock = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            assert!(headers(&mut s).await.starts_with("CONNECT "));
            s.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n").await.unwrap();
            l
        });
        assert!(c.dial("127.0.0.1", addr.port(), false).await.is_err());
        let l = mock.await.unwrap();
        c.proxy = None;
        c.interface = "nova-missing-adapter".into();
        assert!(c.http(reqwest::Client::builder()).is_err());
        assert!(c.dial("127.0.0.1", addr.port(), false).await.is_err());
        assert!(c.lookup("mock.invalid", 80).await.is_err());
        assert!(tokio::time::timeout(Duration::from_millis(80), l.accept()).await.is_err());
        c.interface.clear();
        c.bind_ip = Some(addr.ip());
        let s = c.dial("127.0.0.1", addr.port(), false).await.unwrap();
        assert_eq!(s.local_addr().unwrap().ip(), addr.ip());
    }
    #[test]
    fn dns_replies_match_the_question() {
        use hickory_proto::{
            op::{Message, Query},
            rr::RecordType,
        };
        for host in ["tracker.example", "tracker.example."] {
            let mut query = Message::query();
            query.add_query(Query::query(ConnectionSettings::full_name(host).unwrap(), RecordType::A));
            assert_eq!(Message::from_vec(&query.to_vec().unwrap()).unwrap().queries, query.queries);
        }
    }
    #[test]
    fn legacy_profile_migrates_and_credentials_stay_out_of_public_output() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings.json"), r#"{"torrent":{"proxy":"127.0.0.1:8080","seed_ratio":2.5}}"#)
            .unwrap();
        let node = crate::Nova::open(dir.path()).unwrap();
        let mut o = node.torrent_settings().unwrap();
        assert_eq!(o.seed_ratio, 2.5);
        assert_eq!(o.connection.proxy.as_deref(), Some("127.0.0.1:8080"));
        o.connection.proxy_auth = true;
        o.connection.proxy_username = "user".into();
        o.connection.proxy_password = String::from("example-secret").into();
        node.set_torrent_settings(o.clone()).unwrap();
        let mut saved = node.connection_settings().unwrap();
        assert_eq!(saved, o.connection);
        assert!(!format!("{saved:?}").contains("example-secret"));
        assert!(!serde_json::to_string(&saved).unwrap().contains("example-secret"));
        saved.proxy = Some("different.invalid:8080".into());
        saved.update_password(None, &o.connection);
        assert!(saved.validate().is_err());
    }
}
