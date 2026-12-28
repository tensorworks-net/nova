//! Only the HTTP file URL is publisher-supplied. Daemon endpoints, peer
//! addresses, credentials and output locations always come from the reader.
use super::{err, Locator};
use crate::torrent::swarm::public;
use reqwest::blocking::{Client, ClientBuilder, Response};
use serde_json::json;
use std::{
    env,
    fs::{self, File},
    io::Read,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

type Input = Box<dyn Read>;
type Check<'a> = dyn Fn() -> Result<(), String> + 'a;

fn setting(name: &str) -> Result<String, String> {
    env::var(name).ok().filter(|v| !v.is_empty()).ok_or_else(|| format!("Set {name} to use this bridge"))
}
fn client() -> ClientBuilder {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
}

fn response(r: Response, size: u64) -> Result<Input, String> {
    if r.status() != reqwest::StatusCode::OK || r.content_length().is_some_and(|n| n != size) {
        return Err(format!("Mirror returned {} or a different file size", r.status()));
    }
    Ok(Box::new(r))
}

fn loopback(port: &str) -> Result<String, String> {
    let port = setting(port)?.parse::<u16>().map_err(err)?;
    if port == 0 {
        return Err("Invalid local client port".into());
    }
    Ok(format!("http://127.0.0.1:{port}"))
}

pub(super) fn open(
    loc: &Locator<'_>,
    size: u64,
    check: &Check<'_>,
    route: &crate::ConnectionSettings,
    address: &mut Option<String>,
) -> Result<Input, String> {
    if route.restricted() && !matches!(loc, Locator::Web(_) | Locator::G2(_)) {
        return Err("External download clients cannot honor Nova’s connection settings. This bridge is blocked.".into());
    }
    match loc {
        Locator::Web(url) => {
            *address = Some(url.origin().ascii_serialization());
            if route.restricted() {
                if crate::torrent::swarm::proxy_tracker(url.as_str()).is_none() {
                    return Err("Only public web mirrors are allowed.".into());
                }
                let http = route.http_blocking(client())?.build().map_err(err)?;
                check()?;
                return response(http.get(url.clone()).send().map_err(err)?, size);
            }
            // Resolve once and pin the selected public address. No redirects,
            // credentials, proxies, local DNS overrides or automatic discovery.
            let peer = url
                .socket_addrs(|| None)
                .map_err(err)?
                .into_iter()
                .find(|p| public(*p))
                .ok_or("HTTP mirrors must resolve to a public address")?;
            let host = url.host_str().ok_or("Missing host")?;
            let http = client().resolve(host, peer).build().map_err(err)?;
            check()?;
            response(http.get(url.clone()).send().map_err(err)?, size)
        }
        Locator::Ipfs(cid) => {
            let base = loopback("NOVA_KUBO_PORT")?;
            let req = client().build().map_err(err)?.post(format!("{base}/api/v0/cat?arg={cid}"));
            response(req.send().map_err(err)?, size)
        }
        Locator::G2(hash) => {
            let peers = setting("NOVA_G2_PEERS")?;
            let http = route.http_blocking(client())?.build().map_err(err)?;
            for endpoint in peers.split(',').take(16) {
                check()?;
                let peer = endpoint.trim().parse::<SocketAddr>().map_err(err)?;
                if !public(peer) {
                    return Err("Expected a public Gnutella2 peer".into());
                }
                if let Ok(input) = g2(&http, peer, hash, size) {
                    *address = Some(peer.to_string());
                    return Ok(input);
                }
            }
            Err("No configured Gnutella2 source returned the requested file".into())
        }
        Locator::Ed2k { hash, size: declared } => {
            if *declared != size {
                return Err("ED2K length disagrees with the file".into());
            }
            let name = format!("nova-{}.bin", hash.to_ascii_lowercase());
            let inbox = inbox("NOVA_AMULE_INCOMING")?;
            let path = inbox.join(&name);
            queued(&inbox, &path, size, check, || {
                // Construct the one permitted command. Do not forward the link
                // name, optional source fields, server links or user commands.
                let program = PathBuf::from(setting("NOVA_AMULECMD")?);
                if !program.is_absolute() || !program.is_file() {
                    return Err("Expected absolute amulecmd path".into());
                }
                let mut cmd = Command::new(program);
                cmd.arg("-c").arg(format!("Add ed2k://|file|{name}|{size}|{hash}|/"));
                execute(cmd, check)
            })
        }
        Locator::Dc(tth) => {
            let base = loopback("NOVA_AIRDC_PORT")?;
            let dir = inbox("NOVA_AIRDC_INBOX")?;
            let name = format!("nova-{tth}.bin");
            let target = dir.join(&name);
            queued(&dir, &target, size, check, || {
                let req = client()
                    .build()
                    .map_err(err)?
                    .post(format!("{base}/api/v1/queue/bundles/file"))
                    .basic_auth(setting("NOVA_AIRDC_USER")?, Some(setting("NOVA_AIRDC_PASSWORD")?));
                let body = dc_request(tth, &dir, &name, size)?;
                submit(req.json(&body).send().map_err(err)?)
            })
        }
        Locator::Soulseek { user, path } => {
            // slskd returns a local file. Reading it is not a live connection to the user.
            let base = loopback("NOVA_SLSKD_PORT")?;
            let dir = inbox("NOVA_SLSKD_DOWNLOADS")?;
            let sub = format!("nova-{}", blake3::hash(format!("{user}\0{path}\0{size}").as_bytes()).to_hex());
            let target = dir.join(&sub).join(path.rsplit('/').next().ok_or("Missing filename")?);
            queued(&dir, &target, size, check, || {
                let req = client()
                    .build()
                    .map_err(err)?
                    .post(format!("{base}/api/v0/transfers/downloads/batches"))
                    .header("X-API-Key", setting("NOVA_SLSKD_API_KEY")?);
                let body = json!({"username":user,"files":[{"filename":path.replace('/',"\\"),"size":size}],
                    "options":{"destination":sub}});
                submit(req.json(&body).send().map_err(err)?)
            })
        }
    }
}

fn g2(http: &Client, peer: SocketAddr, hash: &str, size: u64) -> Result<Input, String> {
    let r = http
        .get(format!("http://{peer}/uri-res/N2R?urn:sha1:{hash}"))
        .header("User-Agent", "Nova/0.1")
        .header("Range", "bytes=0-")
        .send()
        .map_err(err)?;
    if r.status() == reqwest::StatusCode::PARTIAL_CONTENT
        && r.headers().get("Content-Range").is_some_and(|v| v == format!("bytes 0-{}/{size}", size - 1).as_str())
    {
        return Ok(Box::new(r));
    }
    response(r, size)
}

fn dc_request(tth: &str, dir: &Path, name: &str, size: u64) -> Result<serde_json::Value, String> {
    let directory = dir.to_str().ok_or("Invalid AirDC++ directory")?;
    let mut body = json!({"target_directory":format!("{}{}",directory,std::path::MAIN_SEPARATOR),
        "target_name":name,"tth":tth,"size":size});
    // The user hint, when supplied, refers to an already connected hub.
    if let Ok(cid) = env::var("NOVA_AIRDC_CID") {
        if !super::base32(&cid, 24) {
            return Err("Invalid AirDC++ user CID".into());
        }
        body["user"] = json!({"cid":cid,"hub_url":setting("NOVA_AIRDC_HUB")?});
    }
    Ok(body)
}

fn submit(r: Response) -> Result<(), String> {
    if !r.status().is_success() {
        return Err(format!("Local client rejected the transfer ({})", r.status()));
    }
    Ok(())
}

fn execute(mut cmd: Command, check: &Check<'_>) -> Result<(), String> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(err)?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().map_err(err)? {
            return if status.success() { Ok(()) } else { Err("amulecmd rejected the transfer".into()) };
        }
        if let Err(e) = check().and_then(|_| {
            if start.elapsed() > Duration::from_secs(20) {
                Err("amulecmd timeout".into())
            } else {
                Ok(())
            }
        }) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn inbox(var: &str) -> Result<PathBuf, String> {
    let dir = PathBuf::from(setting(var)?);
    if !dir.is_absolute() || !dir.is_dir() {
        return Err(format!("{var} must be an existing absolute directory"));
    }
    Ok(dir)
}

// Never scan the client's library. Read only the exact expected output
// under the configured inbox. Client files remain under client ownership.
fn queued(
    dir: &Path,
    path: &Path,
    size: u64,
    check: &Check<'_>,
    submit: impl FnOnce() -> Result<(), String>,
) -> Result<Input, String> {
    let start = Instant::now();
    let mut enqueue = Some(submit);
    let base = dir.canonicalize().map_err(err)?;
    loop {
        check()?;
        if let Some(parent) = path.parent().filter(|p| *p != dir) {
            if parent.is_symlink() || (parent.exists() && !parent.canonicalize().map_err(err)?.starts_with(&base)) {
                return Err("Invalid queue output directory".into());
            }
        }
        if path.is_symlink() {
            return Err("Refusing a linked queue output".into());
        }
        if path.try_exists().map_err(err)? {
            let meta = fs::metadata(path).map_err(err)?;
            if !meta.is_file() || meta.len() > size || !path.canonicalize().map_err(err)?.starts_with(&base) {
                return Err("Invalid queue output".into());
            }
            if meta.len() == size {
                return Ok(Box::new(File::open(path).map_err(err)?));
            }
        } else if let Some(add) = enqueue.take() {
            add()?
        }
        if start.elapsed() >= Duration::from_secs(120) {
            return Err("File is still unavailable. Check the local client and retry once complete.".into());
        }
        thread::sleep(Duration::from_millis(500))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };
    #[test]
    fn g2_uses_only_an_exact_urn_and_checks_ranges() {
        let hash = data_encoding::BASE32_NOPAD.encode(&[3; 20]);
        for from in [0, 1] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let peer = listener.local_addr().unwrap();
            let serve = thread::spawn(move || {
                let (mut conn, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&conn);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                for header in reader.lines() {
                    if header.unwrap().is_empty() {
                        break;
                    }
                }
                write!(conn,"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes {from}-2/3\r\nConnection: close\r\n\r\nabc").unwrap();
                line
            });
            let result = g2(&client().build().unwrap(), peer, &hash, 3);
            assert_eq!(serve.join().unwrap(), format!("GET /uri-res/N2R?urn:sha1:{hash} HTTP/1.1\r\n"));
            if from == 0 {
                let mut bytes = Vec::new();
                result.unwrap().read_to_end(&mut bytes).unwrap();
                assert_eq!(bytes, b"abc");
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn queue_cannot_read_outside_inbox() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("inbox");
        fs::create_dir(&target).unwrap();
        let path = target.join("out");
        fs::write(tmp.path().join("secret"), "abc").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("secret"), &path).unwrap();
        assert!(queued(&target, &path, 3, &|| Ok(()), || panic!()).is_err());
    }
}
