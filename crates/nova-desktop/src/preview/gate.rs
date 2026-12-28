//! The only way out of a preview. It is a small server on this device that answers for the open session,
//! and the web view uses it as its proxy too, so that requests to anywhere else end here as well.
use super::{Body, Reply, Session};
use rand::Rng;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The first piece of an answer that is sent in several.
pub(super) const STEP: u64 = 64 * 1024;
const CONNECTIONS: usize = 32;
const HEAD: usize = 16 * 1024;
/// A page asks for this when it has something to show.
pub(super) const SHOWN: &str = "shown";
const IDLE: Duration = Duration::from_secs(60);
/// A page can ask this often on average, after a burst.
const PACE: Duration = Duration::from_millis(2);
const BURST: Duration = Duration::from_secs(1);

pub struct Gate {
    port: u16,
    shared: Arc<Shared>,
}

/// Called when a page has something to show.
type Told = Box<dyn FnOnce() + Send>;

struct Open {
    /// The secret part of the address.
    token: String,
    session: Arc<Session>,
    told: Option<Told>,
}

struct Shared {
    host: String,
    /// The last is the current one. The one before it can stay in view until that has something to show.
    open: Mutex<Vec<Open>>,
    closed: AtomicBool,
    connections: AtomicUsize,
    /// When all requests so far are paid for.
    paid: Mutex<Instant>,
}

impl Drop for Gate {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        self.close();
        // Wake the listener.
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
    }
}

impl Gate {
    pub fn new() -> io::Result<Gate> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let shared = Arc::new(Shared {
            open: Mutex::default(),
            host: format!("127.0.0.1:{port}"),
            closed: AtomicBool::new(false),
            connections: AtomicUsize::new(0),
            paid: Mutex::new(Instant::now()),
        });
        let serving = shared.clone();
        std::thread::Builder::new().name("preview".into()).spawn(move || {
            for stream in listener.incoming() {
                if serving.closed.load(Ordering::Acquire) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                if serving.connections.fetch_add(1, Ordering::AcqRel) >= CONNECTIONS {
                    serving.connections.fetch_sub(1, Ordering::AcqRel);
                    continue;
                }
                let shared = serving.clone();
                std::thread::spawn(move || {
                    let _ = shared.serve(stream);
                    shared.connections.fetch_sub(1, Ordering::AcqRel);
                });
            }
        })?;
        Ok(Gate { port, shared })
    }

    /// Answer for a session, in place of the last. Returns the address of its page.
    /// Nothing outside this address belongs to the preview.
    #[cfg(any(target_os = "macos", test))]
    pub fn open(&self, session: Arc<Session>) -> String {
        let address = self.prepare(session, || ());
        self.settle();
        address
    }

    /// The same, but the last session goes on until `settle`. `told` is called when the page has something to show.
    pub fn prepare(&self, session: Arc<Session>, told: impl FnOnce() + Send + 'static) -> String {
        // Other programs on this device can reach the port, but cannot guess this.
        let token = format!("{:032x}", rand::rngs::OsRng.gen::<u128>());
        let address = format!("http://{}/{token}/", self.shared.host);
        self.shared.open.lock().unwrap().push(Open { token, session, told: Some(Box::new(told)) });
        address
    }

    /// End all sessions but the current one.
    pub fn settle(&self) {
        self.shared.end(1);
    }

    pub fn close(&self) {
        self.shared.end(0);
    }

    /// Where the web view sends everything.
    pub fn proxy(&self) -> String {
        format!("http://{}", self.shared.host)
    }

    pub fn session(&self) -> Option<Arc<Session>> {
        self.shared.open.lock().unwrap().last().map(|open| open.session.clone())
    }
}

struct Request {
    method: String,
    target: String,
    host: String,
    range: Option<String>,
    close: bool,
}

impl Request {
    /// Read the next request. None at the end of the connection.
    fn read(stream: &mut TcpStream, rest: &mut Vec<u8>) -> io::Result<Option<Request>> {
        let bad = || io::Error::from(io::ErrorKind::InvalidData);
        let end = loop {
            if let Some(end) = rest.windows(4).position(|w| w == b"\r\n\r\n") {
                break end;
            }
            if rest.len() > HEAD {
                return Err(bad());
            }
            let mut buffer = [0; 4096];
            match stream.read(&mut buffer)? {
                0 => return Ok(None),
                n => rest.extend_from_slice(&buffer[..n]),
            }
        };
        let head = String::from_utf8(rest[..end].to_vec()).map_err(|_| bad())?;
        rest.drain(..end + 4);
        let mut lines = head.split("\r\n");
        let mut first = lines.next().unwrap_or_default().split(' ');
        let (Some(method), Some(target)) = (first.next(), first.next()) else { return Err(bad()) };
        let mut request =
            Request { method: method.into(), target: target.into(), host: String::new(), range: None, close: false };
        for line in lines {
            let Some((name, value)) = line.split_once(':') else { return Err(bad()) };
            let value = value.trim();
            match name.to_ascii_lowercase().as_str() {
                "host" => request.host = value.into(),
                "range" => request.range = Some(value.into()),
                "connection" | "proxy-connection" => request.close |= value.eq_ignore_ascii_case("close"),
                // Pages have nothing to send.
                "content-length" if value != "0" => request.close = true,
                "transfer-encoding" => request.close = true,
                _ => (),
            }
        }
        Ok(Some(request))
    }
}

impl Shared {
    /// Keep only the last sessions.
    fn end(&self, keep: usize) {
        let mut open = self.open.lock().unwrap();
        let ended = open.len().saturating_sub(keep);
        let ended: Vec<_> = open.drain(..ended).collect();
        // The same session can go on in a new page.
        for old in ended.iter().filter(|old| !open.iter().any(|now| Arc::ptr_eq(&now.session, &old.session))) {
            old.session.close();
        }
    }

    fn serve(&self, mut stream: TcpStream) -> io::Result<()> {
        stream.set_read_timeout(Some(IDLE))?;
        stream.set_nodelay(true)?;
        let mut rest = vec![];
        while let Some(request) = Request::read(&mut stream, &mut rest)? {
            self.pace(1);
            if self.closed.load(Ordering::Acquire) {
                break;
            }
            // Some web views reach their own proxy through a tunnel too. It only leads back here.
            if request.method == "CONNECT" && request.target == self.host {
                stream.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
                continue;
            }
            let found = self.find(&request);
            #[cfg(windows)]
            if let Some((session, path, query)) = &found {
                if path == "compatible" && request.method == "GET" && session.can_convert() {
                    let url = self
                        .open
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|entry| Arc::ptr_eq(session, &entry.session))
                        .map(|entry| format!("http://{}/{}/file", self.host, entry.token))
                        .ok_or(io::ErrorKind::ConnectionAborted)?;
                    return session.convert(&url, query, &mut stream);
                }
            }
            let reply = match &found {
                Some(_) if !matches!(request.method.as_str(), "GET" | "HEAD") => {
                    Reply::error(405, "Previews can only read.")
                }
                Some((session, path, query)) => session.answer(path, query, request.range.as_deref()),
                None => Reply::error(403, "Previews have no network access."),
            };
            let session = found.as_ref().map(|(session, ..)| &**session);
            self.send(&mut stream, session, reply, request.method == "HEAD", request.close)?;
            if request.close {
                break;
            }
        }
        Ok(())
    }

    /// The session, the path below its token and the query, or nothing for requests to other places.
    fn find(&self, request: &Request) -> Option<(Arc<Session>, String, String)> {
        let target = match request.target.strip_prefix("http://") {
            Some(rest) => rest.strip_prefix(self.host.as_str())?,
            None => request.target.as_str(),
        };
        if request.host != self.host {
            return None;
        }
        let (token, path) = target.strip_prefix('/')?.split_once('/')?;
        let mut open = self.open.lock().unwrap();
        let open = open.iter_mut().find(|open| open.token == token)?;
        let path = path.split('#').next().unwrap();
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        if path == SHOWN {
            if let Some(told) = open.told.take() {
                told();
            }
        }
        Some((open.session.clone(), decode(path)?, query.to_owned()))
    }

    /// Slow a page down that asks without end.
    fn pace(&self, cost: u32) {
        let now = Instant::now();
        let mut paid = self.paid.lock().unwrap();
        *paid = (*paid).max(now) + PACE * cost;
        let wait = paid.duration_since(now).saturating_sub(BURST);
        drop(paid);
        std::thread::sleep(wait);
    }

    fn send(
        &self,
        stream: &mut TcpStream,
        session: Option<&Session>,
        reply: Reply,
        head_only: bool,
        close: bool,
    ) -> io::Result<()> {
        let len = match &reply.body {
            Body::Bytes(bytes) => bytes.len() as u64,
            Body::Part(_, part, ..) => part.end - part.start,
        };
        let reason = match reply.status {
            200 => "OK",
            206 => "Partial Content",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            416 => "Range Not Satisfiable",
            _ => "Service Unavailable",
        };
        let mut head = format!(
            "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {len}\r\nCache-Control: no-store\r\n\
             X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nX-DNS-Prefetch-Control: off\r\n\
             Cross-Origin-Resource-Policy: same-origin\r\nCross-Origin-Opener-Policy: same-origin\r\n",
            reply.status, reply.kind
        );
        if let Some(session) = session.filter(|_| reply.page) {
            let [content, features] = session.rules();
            head += &format!("Content-Security-Policy: {content}\r\nPermissions-Policy: {features}\r\n");
        } else {
            // A file must not run as a page of its own.
            head += "Content-Security-Policy: default-src 'none'; sandbox\r\n";
        }
        if let Some(range) = &reply.range {
            head += &format!("Content-Range: {range}\r\n");
        }
        if matches!(reply.status, 200 | 206) && !reply.page {
            head += "Accept-Ranges: bytes\r\n";
        }
        head += if close { "Connection: close\r\n\r\n" } else { "Connection: keep-alive\r\n\r\n" };
        stream.write_all(head.as_bytes())?;
        if head_only {
            return Ok(());
        }
        match reply.body {
            Body::Bytes(bytes) => stream.write_all(&bytes),
            Body::Part(contents, part, flow, first) => {
                let session = session.ok_or(io::ErrorKind::InvalidData)?;
                stream.write_all(&first)?;
                let mut at = part.start + first.len() as u64;
                let mut step = STEP;
                while at < part.end {
                    let mut len = step.min(part.end - at);
                    if let Some(flow) = &flow {
                        len = flow.take(at, len);
                        if len == 0 {
                            if session.is_closed() || is_gone(stream) {
                                return Err(io::ErrorKind::ConnectionAborted.into());
                            }
                            continue;
                        }
                    }
                    let bytes = match session.read(&contents, at, len, flow.as_deref()) {
                        Ok(bytes) => bytes,
                        // A player that has begun waits until a peer is back.
                        Err(_) if flow.is_some() && !session.is_closed() && !is_gone(stream) => {
                            std::thread::sleep(Duration::from_millis(500));
                            continue;
                        }
                        Err(error) => return Err(io::Error::other(error)),
                    };
                    stream.write_all(&bytes)?;
                    at += bytes.len() as u64;
                    step = (step * 2).min(512 * 1024);
                    self.pace(1);
                }
                Ok(())
            }
        }
    }
}

/// Whether the other side closed the connection.
fn is_gone(stream: &TcpStream) -> bool {
    let seen = stream.set_nonblocking(true).and_then(|()| stream.peek(&mut [0]));
    let gone = !matches!(&seen, Ok(1)) && !seen.is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock);
    stream.set_nonblocking(false).is_err() || gone
}

/// Undo percent encoding.
fn decode(text: &str) -> Option<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(b) = bytes.next() {
        out.push(if b == b'%' {
            let digit = |b: Option<u8>| (b? as char).to_digit(16);
            (digit(bytes.next())? * 16 + digit(bytes.next())?) as u8
        } else {
            b
        });
    }
    String::from_utf8(out).ok()
}
