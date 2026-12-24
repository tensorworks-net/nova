//! The two bridges against real protocols: an HTTP tracker with aria2 as the other BitTorrent client, and a news
//! server that speaks NNTP over TLS. Both can misbehave.
use crate::{
    check,
    lab::{field, round, sh, text, Host, Job, Lab, Outcome},
};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const PIECE: usize = 256 << 10;

/// Nova asks only trackers and peers with public addresses, so this lab has some.
fn public(lab: &Lab) -> Outcome<Host<'_>> {
    lab.host_on("lan", [11, 0, 0])
}

fn torrent(lab: &Lab, source: &Path, tracker: &str) -> Outcome<PathBuf> {
    let data = fs::read(source).map_err(text)?;
    let name = source.file_name().unwrap().to_string_lossy();
    let mut out = format!("d8:announce{}:{tracker}4:infod6:lengthi{}e", tracker.len(), data.len()).into_bytes();
    let count = data.len().div_ceil(PIECE) * 20;
    out.extend(format!("4:name{}:{name}12:piece lengthi{PIECE}e6:pieces{count}:", name.len()).bytes());
    data.chunks(PIECE).for_each(|p| out.extend(Sha1::digest(p)));
    out.extend(b"ee");
    let path = lab.root.path().join(format!("{name}.torrent"));
    fs::write(&path, out).map_err(text)?;
    Ok(path)
}

/// Answer every announcement with the same peers.
fn track(host: &Host, peers: &[(Ipv4Addr, u16)]) -> Outcome<()> {
    let packed: Vec<u8> =
        peers.iter().flat_map(|(ip, port)| [&ip.octets()[..], &port.to_be_bytes()].concat()).collect();
    let mut body = format!("d8:intervali1800e5:peers{}:", packed.len()).into_bytes();
    body.extend(packed);
    body.push(b'e');
    host.inside(move || {
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 6969)).unwrap();
        for stream in listener.incoming().flatten() {
            let mut input = BufReader::new(stream);
            let mut line = String::new();
            while input.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = input.get_mut().write_all(&[head.as_bytes(), &body].concat());
        }
    })
    .map(drop)
}

/// Seed with aria2, which checks what it has unless told to trust it.
fn seed(host: &Host, torrent: &Path, folder: &Path, honest: bool) -> Outcome<Job> {
    let check = if honest { "--check-integrity=true" } else { "--bt-seed-unverified=true" };
    let folder = format!("--dir={}", folder.display());
    #[rustfmt::skip]
    let args = ["aria2c", "--no-conf", "--enable-dht=false", "--bt-enable-lpd=false", "--enable-peer-exchange=false",
        "--listen-port=6881", "--seed-ratio=0", "--allow-overwrite=true", "--file-allocation=none", check, &folder, &torrent.to_string_lossy()];
    let job = host.spawn(&args)?;
    std::thread::sleep(Duration::from_secs(2));
    Ok(job)
}

/// Import a torrent, follow it from elsewhere and let the swarm deliver. The first reader then serves Nova peers.
pub fn torrent_only(lab: &Lab) -> Outcome<Value> {
    let (owner, reader, plain, seeder, tracker) =
        (public(lab)?, public(lab)?, public(lab)?, public(lab)?, public(lab)?);
    let bytes = 12 << 20;
    let source = lab.payload("swarm.bin", bytes)?;
    let meta = torrent(lab, &source, &format!("http://{}:6969/announce", tracker.ip))?;
    track(&tracker, &[(seeder.ip, 6881)])?;
    let _seeder = seed(&seeder, &meta, source.parent().unwrap(), true)?;
    owner.run(&["bittorrent", "on"])?;
    owner.run(&["keygen", "owner", "--unprotected"])?;
    let local = field(&owner.run(&["create", "Swarm"])?, "id")?;
    owner.run(&["import", &local, &meta.to_string_lossy()])?;
    let index = owner.sign(&local)?;
    let _owner = owner.serve()?;
    for r in [&reader, &plain] {
        r.follow(&index)?;
    }
    let off = plain.refused(&["download", &index.index, "1", "--output", &plain.output().to_string_lossy()])?;
    reader.run(&["bittorrent", "on"])?;
    let seconds = reader.download(&index.index, 1, &source, 100)?;
    let via = reader.run(&["history"])?;
    // The bridge is off here, so everything has to come from the first reader.
    let _reader = reader.serve()?;
    let native = plain.download(&index.index, 1, &source, 60)?;
    let off = off.rsplit("failed: ").next().unwrap_or_default().to_string();
    Ok(
        json!({"bytes": bytes, "download_seconds": seconds, "via": via[0]["via"], "bridge_off": off, "from_nova_seconds": native}),
    )
}

/// Most of the swarm is dead, one seeder lies, and one is honest.
pub fn torrent_dead(lab: &Lab) -> Outcome<Value> {
    let (owner, reader, honest, liar, tracker) = (public(lab)?, public(lab)?, public(lab)?, public(lab)?, public(lab)?);
    let bytes = 8 << 20;
    let source = lab.payload("swarm.bin", bytes)?;
    let meta = torrent(lab, &source, &format!("http://{}:6969/announce", tracker.ip))?;
    let mut peers: Vec<_> = (150..220).map(|i| (Ipv4Addr::new(11, 0, 0, i), 6881)).collect();
    peers.extend([(liar.ip, 6881), (honest.ip, 6881)]);
    track(&tracker, &peers)?;
    let bad = lab.root.path().join("bad");
    fs::create_dir_all(&bad).map_err(text)?;
    let mut data = fs::read(&source).map_err(text)?;
    data.iter_mut().skip(1000).step_by(100_000).for_each(|b| *b ^= 1);
    fs::write(bad.join("swarm.bin"), data).map_err(text)?;
    let _seeders = (seed(&honest, &meta, source.parent().unwrap(), true)?, seed(&liar, &meta, &bad, false)?);
    owner.run(&["bittorrent", "on"])?;
    owner.run(&["keygen", "owner", "--unprotected"])?;
    let local = field(&owner.run(&["create", "Swarm"])?, "id")?;
    owner.run(&["import", &local, &meta.to_string_lossy()])?;
    let index = owner.sign(&local)?;
    let _owner = owner.serve()?;
    reader.follow(&index)?;
    reader.run(&["bittorrent", "on"])?;
    let seconds = reader.download(&index.index, 1, &source, 170)?;
    Ok(json!({"dead_peers": 70, "liars": 1, "honest": 1, "download_seconds": seconds}))
}

#[derive(Default)]
struct Faults {
    /// Close the connection after this many articles.
    per_connection: Option<usize>,
    missing: HashSet<String>,
    damaged: HashSet<String>,
}

#[derive(Default)]
struct News {
    articles: HashMap<String, Vec<u8>>,
    faults: Mutex<Faults>,
    /// Article IDs in the order asked for.
    asked: Mutex<Vec<String>>,
    connections: Mutex<usize>,
}

fn yenc(data: &[u8], part: usize, begin: usize, size: usize) -> Vec<u8> {
    let mut out = format!(
        "=ybegin part={part} line=128 size={size} name=post.bin\r\n=ypart begin={} end={}\r\n",
        begin + 1,
        begin + data.len()
    )
    .into_bytes();
    let mut column = 0;
    for b in data {
        let c = b.wrapping_add(42);
        let encoded: &[u8] = &if matches!(c, 0 | 10 | 13 | b'=') || (column == 0 && c == b'.') {
            vec![b'=', c.wrapping_add(64)]
        } else {
            vec![c]
        };
        out.extend(encoded);
        column += encoded.len();
        if column >= 128 {
            out.extend(b"\r\n");
            column = 0;
        }
    }
    if column > 0 {
        out.extend(b"\r\n");
    }
    out.extend(format!("=yend size={} part={part} pcrc32=00000000\r\n", data.len()).bytes());
    out
}

/// A posting, its NZB and a server with a certificate from an authority of its own.
struct Provider {
    news: Arc<News>,
    nzb: PathBuf,
    authority: PathBuf,
    ids: Vec<String>,
    ip: Ipv4Addr,
}

impl Provider {
    fn start(lab: &Lab, host: &Host, source: &Path) -> Outcome<Self> {
        let data = fs::read(source).map_err(text)?;
        let mut news = News::default();
        let (mut ids, mut segments) = (vec![], String::new());
        for (i, part) in data.chunks(700_000).enumerate() {
            let id = format!("part{}.of.post@lab", i + 1);
            let body = yenc(part, i + 1, i * 700_000, data.len());
            segments.push_str(&format!("<segment bytes=\"{}\" number=\"{}\">{id}</segment>", body.len(), i + 1));
            news.articles.insert(id.clone(), body);
            ids.push(id);
        }
        let nzb = lab.root.path().join("post.nzb");
        fs::write(&nzb, format!("<?xml version=\"1.0\"?><nzb xmlns=\"http://www.newzbin.com/DTD/2003/nzb\"><file poster=\"a\" date=\"1\" subject=\"post\"><groups><group>alt.test</group></groups><segments>{segments}</segments></file></nzb>")).map_err(text)?;

        let key = rcgen::KeyPair::generate().map_err(text)?;
        let mut params = rcgen::CertificateParams::default();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.distinguished_name.push(rcgen::DnType::CommonName, "Lab authority");
        let root = params.self_signed(&key).map_err(text)?;
        let own = rcgen::KeyPair::generate().map_err(text)?;
        let leaf = rcgen::CertificateParams::new(vec![host.ip.to_string()]).map_err(text)?;
        let leaf = leaf.signed_by(&own, &root, &key).map_err(text)?;
        let authority = lab.root.path().join("authority.pem");
        fs::write(&authority, root.pem()).map_err(text)?;
        let config = rustls::ServerConfig::builder_with_provider(rustls::crypto::aws_lc_rs::default_provider().into())
            .with_safe_default_protocol_versions()
            .map_err(text)?
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                rustls::pki_types::PrivatePkcs8KeyDer::from(own.serialize_der()).into(),
            )
            .map_err(text)?;

        let news = Arc::new(news);
        let (shared, config) = (news.clone(), Arc::new(config));
        host.inside(move || {
            let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 563)).unwrap();
            for stream in listener.incoming().flatten() {
                // Threads inherit the namespace.
                let (news, config) = (shared.clone(), config.clone());
                std::thread::spawn(move || news.answer(stream, config));
            }
        })?;
        Ok(Self { news, nzb, authority, ids, ip: host.ip })
    }

    /// Give a host an account with the provider.
    fn account<'a>(&self, host: Host<'a>) -> Host<'a> {
        host.env("SSL_CERT_FILE", &self.authority.to_string_lossy())
            .env("NOVA_NNTP_HOST", &self.ip.to_string())
            .env("NOVA_NNTP_USER", "reader")
            .env("NOVA_NNTP_PASSWORD", "secret")
    }
    fn faults(&self, change: impl FnOnce(&mut Faults)) {
        change(&mut self.news.faults.lock().unwrap());
    }
    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.news.asked.lock().unwrap())
    }
    fn connections(&self) -> usize {
        std::mem::take(&mut *self.news.connections.lock().unwrap())
    }
}

impl News {
    fn answer(&self, stream: TcpStream, config: Arc<rustls::ServerConfig>) -> Option<()> {
        *self.connections.lock().unwrap() += 1;
        let session = rustls::ServerConnection::new(config).ok()?;
        let mut io = BufReader::new(rustls::StreamOwned::new(session, stream));
        io.get_mut().write_all(b"200 lab news\r\n").ok()?;
        let (mut line, mut allowed, mut sent) = (String::new(), false, 0);
        loop {
            line.clear();
            if (&mut io).take(1000).read_line(&mut line).ok()? == 0 {
                return None;
            }
            let words: Vec<_> = line.trim_end().split(' ').collect();
            let reply: Vec<u8> = match words[..] {
                ["AUTHINFO", "USER", _] => b"381 password\r\n".into(),
                ["AUTHINFO", "PASS", p] => {
                    allowed = p == "secret";
                    if allowed {
                        b"281 welcome\r\n".into()
                    } else {
                        b"481 no\r\n".into()
                    }
                }
                ["BODY", _] if !allowed => b"480 log in\r\n".into(),
                ["BODY", id] => {
                    let id = id.trim_matches(['<', '>']);
                    let faults = self.faults.lock().unwrap();
                    if faults.per_connection.is_some_and(|n| sent >= n) {
                        return None;
                    }
                    self.asked.lock().unwrap().push(id.into());
                    match self.articles.get(id).filter(|_| !faults.missing.contains(id)) {
                        None => b"430 no such article\r\n".into(),
                        Some(body) => {
                            sent += 1;
                            let mut body = body.clone();
                            if faults.damaged.contains(id) {
                                // Stay clear of line ends and escapes.
                                let at = (body.len() / 2..body.len())
                                    .find(|i| body[i - 1].is_ascii_alphabetic() && body[*i].is_ascii_lowercase())?;
                                body[at] ^= 1;
                            }
                            [b"222 body\r\n".as_slice(), &body, b".\r\n"].concat()
                        }
                    }
                }
                _ => b"500 what\r\n".into(),
            };
            io.get_mut().write_all(&reply).ok()?;
            io.get_mut().flush().ok()?;
        }
    }
}

struct Posting<'a> {
    provider: Provider,
    owner: Host<'a>,
    reader: Host<'a>,
    index: crate::lab::Published,
    source: PathBuf,
}

/// The owner verifies a posting and publishes it. A reader follows and the owner goes offline without a copy to give.
fn posting(lab: &Lab, bytes: usize) -> Outcome<(Posting<'_>, f64)> {
    let server = lab.host()?;
    let source = lab.payload("post.bin", bytes)?;
    let provider = Provider::start(lab, &server, &source)?;
    let (owner, reader) = (provider.account(lab.host()?), provider.account(lab.host()?));
    owner.run(&["usenet", "on"])?;
    owner.run(&["keygen", "owner", "--unprotected"])?;
    let local = field(&owner.run(&["create", "News"])?, "id")?;
    let sum = blake3::hash(&fs::read(&source).map_err(text)?).to_hex().to_string();
    let nzb = provider.nzb.to_string_lossy().into_owned();
    let begun = Instant::now();
    owner.run_for(&["import-nzb", &local, &nzb, "post.bin", &bytes.to_string(), &sum], 100)?;
    let imported = round(begun.elapsed().as_secs_f64());
    let wrong = blake3::hash(b"other").to_hex().to_string();
    owner.refused(&["import-nzb", &local, &nzb, "wrong.bin", &bytes.to_string(), &wrong])?;
    let index = owner.sign(&local)?;
    {
        let _node = owner.serve()?;
        reader.follow(&index)?;
        // The map of articles is an object of its own, which replicas keep.
        reader.run(&["replicate", &index.index, "--trust", &index.signer, "--metadata-only"])?;
    }
    owner.evict(bytes as u64)?;
    provider.asked();
    provider.connections();
    Ok((Posting { provider, owner, reader, index, source }, imported))
}

pub fn usenet(lab: &Lab) -> Outcome<Value> {
    let bytes = 12 << 20;
    let (p, imported) = posting(lab, bytes)?;
    let _node = p.owner.serve()?;
    let off = p.reader.refused(&["download", &p.index.index, "1", "--output", &p.reader.output().to_string_lossy()])?;
    p.reader.run(&["usenet", "on"])?;
    let seconds = p.reader.download(&p.index.index, 1, &p.source, 100)?;
    let via = p.reader.run(&["history"])?;
    let asked = p.provider.asked();
    check!(asked == p.provider.ids, "articles asked for: {asked:?}");
    let _reader = p.reader.serve()?;
    // Someone without an account gets it from the reader.
    let plain = lab.host()?;
    plain.follow(&p.index)?;
    let native = plain.download(&p.index.index, 1, &p.source, 60)?;
    let off = off.rsplit("failed: ").next().unwrap_or_default().to_string();
    Ok(json!({"bytes": bytes, "articles": asked.len(), "import_seconds": imported, "download_seconds": seconds,
        "via": via[0]["via"], "bridge_off": off, "from_nova_seconds": native}))
}

/// The provider closes the connection after every fifth article.
pub fn usenet_drops(lab: &Lab) -> Outcome<Value> {
    let bytes = 16 << 20;
    let (p, _) = posting(lab, bytes)?;
    let _node = p.owner.serve()?;
    p.reader.run(&["usenet", "on"])?;
    p.provider.faults(|f| f.per_connection = Some(5));
    let seconds = p.reader.download(&p.index.index, 1, &p.source, 100)?;
    let asked = p.provider.asked();
    let connections = p.provider.connections();
    check!(asked.len() <= p.provider.ids.len() + connections, "{} requests for {}", asked.len(), p.provider.ids.len());
    // Importing goes through the same line.
    let sum = blake3::hash(&fs::read(&p.source).map_err(text)?).to_hex().to_string();
    let nzb = p.provider.nzb.to_string_lossy().into_owned();
    let local = field(&p.owner.run(&["create", "Again"])?, "id")?;
    p.owner.run(&["import-nzb", &local, &nzb, "again.bin", &bytes.to_string(), &sum])?;
    Ok(
        json!({"articles": p.provider.ids.len(), "per_connection": 5, "requests": asked.len(), "connections": connections, "download_seconds": seconds}),
    )
}

/// One article is damaged and one is gone, until the provider repairs them.
pub fn usenet_damaged(lab: &Lab) -> Outcome<Value> {
    let bytes = 12 << 20;
    let (p, _) = posting(lab, bytes)?;
    let _node = p.owner.serve()?;
    p.reader.run(&["usenet", "on"])?;
    let ids = p.provider.ids.clone();
    let args = ["download", &p.index.index, "1", "--output", &p.reader.output().to_string_lossy()].map(String::from);
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let short = |e: String| e.rsplit("failed: ").next().unwrap_or_default().to_string();
    p.provider.faults(|f| f.damaged = [ids[6].clone()].into());
    let damaged = short(p.reader.refused(&args)?);
    p.provider.faults(|f| {
        f.damaged.clear();
        f.missing = [ids[11].clone()].into();
    });
    p.provider.asked();
    let missing = short(p.reader.refused(&args)?);
    let second = p.provider.asked();
    check!(!second.contains(&ids[0]), "verified articles were asked for again: {second:?}");
    p.provider.faults(|f| f.missing.clear());
    p.reader.download(&p.index.index, 1, &p.source, 100)?;
    let third = p.provider.asked();
    let total = second.len() + third.len();
    check!(
        sh(&format!("find {} -name '*.usenet'", p.reader.profile().display()))?.is_empty(),
        "staging files are left"
    );
    Ok(json!({"articles": ids.len(), "damaged": damaged, "missing": missing, "asked_after_first_error": total}))
}
