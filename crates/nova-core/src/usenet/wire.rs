//! Only the read-only subset needed to resolve NZB message IDs.
use super::err;
use crate::{transfers::check_cancel, DownloadCancel};
use quick_xml::{events::Event, Reader};
use rustls_platform_verifier::ConfigVerifierExt;
use std::{
    env,
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::Path,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub(super) const MAX_ARTICLE: usize = 16 << 20;
const TIMEOUT: Duration = Duration::from_secs(20);

pub(super) fn valid_id(id: &str) -> bool {
    id.len() <= 250 && id.contains('@') && id.bytes().all(|b| b.is_ascii_graphic() && !matches!(b, b'<' | b'>'))
}

// Select by position, never by an untrusted filename or an estimated encoded size.
pub(super) fn select(path: &Path, number: usize) -> Result<Vec<String>, String> {
    let mut bytes = Vec::new();
    File::open(path).map_err(err)?.take(super::MAX_MAP + 1).read_to_end(&mut bytes).map_err(err)?;
    if bytes.len() as u64 > super::MAX_MAP || number == 0 {
        return Err("Oversized NZB or invalid file number".into());
    }
    let mut xml = Reader::from_reader(bytes.as_slice());
    xml.config_mut().expand_empty_elements = true;
    let mut files = 0;
    let mut selected = false;
    let mut parts = Vec::new();
    loop {
        match xml.read_event().map_err(err)? {
            Event::Start(tag) if tag.local_name().as_ref() == "file" => {
                files += 1;
                selected = files == number;
            }
            Event::End(tag) if tag.local_name().as_ref() == "file" && selected => break,
            Event::Start(tag) if selected && tag.local_name().as_ref() == "segment" => {
                let a = tag.try_get_attribute("number").map_err(err)?.ok_or("Missing segment number")?;
                let n = a.value.parse::<usize>().map_err(err)?;
                let raw = xml.read_text(tag.name()).map_err(err)?;
                let id = quick_xml::escape::unescape(raw.trim()).map_err(err)?;
                if !valid_id(&id) {
                    return Err("Invalid NZB message ID".into());
                }
                parts.push((n, id.into_owned()));
            }
            Event::Eof => return Err("Missing or incomplete NZB file".into()),
            _ => {}
        }
    }
    parts.sort_unstable_by_key(|p| p.0);
    if parts.is_empty() || parts.iter().enumerate().any(|(i, p)| i + 1 != p.0) {
        return Err("Expected consecutive NZB segments starting at 1".into());
    }
    Ok(parts.into_iter().map(|(_, id)| id).collect())
}

fn line(input: &mut impl BufRead, buf: &mut Vec<u8>) -> Result<(), String> {
    buf.clear();
    input.take(8194).read_until(b'\n', buf).map_err(err)?;
    if !buf.ends_with(b"\r\n") {
        return Err("Truncated or oversized NNTP line".into());
    }
    buf.truncate(buf.len() - 2);
    Ok(())
}

fn code(input: &mut impl BufRead) -> Result<u16, String> {
    let mut buf = vec![];
    line(input, &mut buf)?;
    let digits = buf.get(..3).ok_or("Invalid NNTP response")?;
    std::str::from_utf8(digits).map_err(err)?.parse().map_err(err)
}

pub(super) trait Bodies {
    fn body(&mut self, id: &str, cancel: &DownloadCancel) -> Result<Vec<u8>, String>;
}

type Line = BufReader<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>;

/// Providers close idle lines and long ones, so a lost line is opened again after these waits in seconds.
const REDIAL: [u64; 3] = [0, 2, 5];

enum Trouble {
    /// The line broke or the provider asked to come back later.
    Lost(String),
    Refused(String),
}
use Trouble::{Lost, Refused};

fn lost(e: impl std::fmt::Display) -> Trouble {
    Lost(e.to_string())
}
fn refused(e: impl std::fmt::Display) -> Trouble {
    Refused(e.to_string())
}

pub(super) struct Server {
    pub(super) root: Option<crate::files::Hash>,
    line: Option<Line>,
    profile: std::path::PathBuf,
    route: crate::ConnectionSettings,
    limits: std::sync::Arc<crate::throttle::Limits>,
}

impl Server {
    pub fn connect(base: &Path) -> Result<Self, String> {
        let route = crate::connection::load(base).map_err(|e| e.to_string())?;
        let line = dial(&route).map_err(|(Lost(e) | Refused(e))| e)?;
        Ok(Self {
            root: None,
            profile: base.into(),
            route,
            line: Some(line),
            limits: crate::throttle::Limits::of(base),
        })
    }

    fn article(&mut self, id: &str, cancel: &DownloadCancel) -> Result<Vec<u8>, Trouble> {
        // It only goes back once a reply has been read to its end.
        let route = crate::connection::load(&self.profile).map_err(lost)?;
        if route != self.route {
            self.line = None;
            self.route = route;
        }
        let mut io = match self.line.take() {
            Some(line) => line,
            None => dial(&self.route)?,
        };
        let peer = self.limits.traffic.bridge(crate::USENET, env::var("NOVA_NNTP_HOST").map_err(lost)?, self.root);
        write!(io.get_mut(), "BODY <{id}>\r\n").map_err(lost)?;
        match code(&mut io).map_err(lost)? {
            222 => (),
            // Closing down, or logged out.
            n @ (400 | 480) => return Err(Lost(format!("NNTP BODY failed ({n})"))),
            n => {
                self.line = Some(io);
                return Err(Refused(format!("NNTP BODY failed ({n})")));
            }
        }
        let mut body = Vec::new();
        let mut buf = vec![];
        let mut charged = 0;
        loop {
            check_cancel(cancel).map_err(refused)?;
            line(&mut io, &mut buf).map_err(lost)?;
            if buf == b"." {
                break;
            }
            peer.received(buf.len() + 2);
            body.extend_from_slice(buf.strip_prefix(b".").unwrap_or(&buf));
            body.extend_from_slice(b"\r\n");
            if body.len() > 2 * MAX_ARTICLE + 65536 {
                return Err(Refused("Oversized NNTP article".into()));
            }
            if body.len() - charged >= 65536 {
                std::thread::sleep(self.limits.down().spend(body.len() - charged));
                charged = body.len();
            }
        }
        std::thread::sleep(self.limits.down().spend(body.len() - charged));
        self.line = Some(io);
        Ok(body)
    }
}

fn dial(route: &crate::ConnectionSettings) -> Result<Line, Trouble> {
    let host =
        env::var("NOVA_NNTP_HOST").map_err(|_| refused("Set NOVA_NNTP_HOST to your Usenet provider hostname"))?;
    let port = env::var("NOVA_NNTP_PORT").unwrap_or_else(|_| "563".into()).parse::<u16>().map_err(refused)?;
    let name = rustls::pki_types::ServerName::try_from(host.clone()).map_err(refused)?;
    let config = rustls::ClientConfig::with_platform_verifier().map_err(refused)?;
    let conn = rustls::ClientConnection::new(config.into(), name).map_err(refused)?;
    let socket = route.blocking(&host, port, TIMEOUT).map_err(lost)?;
    socket.set_read_timeout(Some(TIMEOUT)).map_err(lost)?;
    socket.set_write_timeout(Some(TIMEOUT)).map_err(lost)?;
    let mut io = BufReader::new(rustls::StreamOwned::new(conn, socket));
    if !matches!(code(&mut io).map_err(lost)?, 200 | 201) {
        return Err(lost("Usenet provider rejected connection"));
    }
    if let Ok(user) = env::var("NOVA_NNTP_USER") {
        let pass = env::var("NOVA_NNTP_PASSWORD").map_err(|_| refused("Set NOVA_NNTP_PASSWORD"))?;
        let pass = Zeroizing::new(pass);
        if user.contains(['\r', '\n']) || pass.contains(['\r', '\n']) {
            return Err(refused("Invalid NNTP credentials"));
        }
        write!(io.get_mut(), "AUTHINFO USER {user}\r\n").map_err(lost)?;
        let mut status = code(&mut io).map_err(lost)?;
        if status == 381 {
            write!(io.get_mut(), "AUTHINFO PASS {}\r\n", pass.as_str()).map_err(lost)?;
            status = code(&mut io).map_err(lost)?;
        }
        if status != 281 {
            return Err(refused("Usenet authentication failed"));
        }
    }
    Ok(io)
}

impl Bodies for Server {
    fn body(&mut self, id: &str, cancel: &DownloadCancel) -> Result<Vec<u8>, String> {
        check_cancel(cancel)?;
        if !valid_id(id) {
            return Err("Invalid message ID".into());
        }
        let mut waits = REDIAL.iter();
        loop {
            let error = match self.article(id, cancel) {
                Ok(body) => return Ok(body),
                Err(Refused(e)) => return Err(e),
                Err(Lost(e)) => e,
            };
            let Some(&wait) = waits.next() else { return Err(error) };
            let until = Instant::now() + Duration::from_secs(wait);
            while Instant::now() < until {
                check_cancel(cancel)?;
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn field(line: &[u8], key: &[u8]) -> Result<u64, String> {
    let value = line.split(|&b| b == b' ').find_map(|s| s.strip_prefix(key)).ok_or("Missing yEnc field")?;
    std::str::from_utf8(value).map_err(err)?.parse().map_err(err)
}

// yEnc offsets are one-based and inclusive. No filename, CRC or server claim
// is used as evidence that these bytes belong to the requested file.
pub(super) fn decode(body: &[u8], offset: u64, size: u64) -> Result<Vec<u8>, String> {
    let mut lines = body.split(|&b| b == b'\n').map(|l| l.strip_suffix(b"\r").unwrap_or(l));
    let header = lines.find(|l| l.starts_with(b"=ybegin ")).ok_or("Missing yEnc header")?;
    if field(header, b"size=")? != size {
        return Err("Wrong yEnc file size".into());
    }
    let mut lines = lines.peekable();
    let end = if let Some(part) = lines.next_if(|l| l.starts_with(b"=ypart ")) {
        if field(part, b"begin=")? != offset + 1 {
            return Err("Noncontiguous yEnc parts".into());
        }
        field(part, b"end=")?
    } else if offset == 0 {
        size
    } else {
        return Err("Missing yEnc part".into());
    };
    if end <= offset || end > size || end - offset > MAX_ARTICLE as u64 {
        return Err("Invalid yEnc range".into());
    }
    let mut out = Vec::with_capacity((end - offset) as usize);
    for l in lines {
        if l.starts_with(b"=yend ") {
            if out.len() as u64 != end - offset || field(l, b"size=")? != end - offset {
                return Err("Wrong yEnc length".into());
            }
            return Ok(out);
        }
        let mut bytes = l.iter().copied();
        while let Some(mut b) = bytes.next() {
            if b == b'=' {
                b = bytes.next().ok_or("Truncated yEnc escape")?.wrapping_sub(64);
            }
            if out.len() as u64 >= end - offset {
                return Err("yEnc data exceeds range".into());
            }
            out.push(b.wrapping_sub(42));
        }
    }
    Err("Missing yEnc end".into())
}
