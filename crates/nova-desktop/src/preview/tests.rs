use super::*;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;

fn node(root: &Path, files: &[(&str, Vec<u8>)]) -> (Arc<Nova>, String) {
    let node = Nova::open(root.join("node")).unwrap();
    let id = node.create_index("Files").unwrap().id;
    let folder = root.join("Folder");
    fs::create_dir_all(&folder).unwrap();
    for (name, bytes) in files {
        let path = folder.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    node.add_files(&id, &[folder], &Default::default()).unwrap();
    (Arc::new(node), id)
}

fn handler(root: &Path, manifest: &str) -> std::path::PathBuf {
    let folder = root.join("handler");
    fs::create_dir_all(folder.join("lib")).unwrap();
    fs::write(folder.join(library::MANIFEST), manifest).unwrap();
    fs::write(folder.join("index.html"), "<script src=nova.js></script>").unwrap();
    fs::write(folder.join("lib/a b.js"), "1").unwrap();
    folder
}

/// Send one request and read all of the answer: its status, its head and its body.
fn ask(gate: &Gate, request: &str) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(gate.proxy().trim_start_matches("http://")).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut all = vec![];
    stream.read_to_end(&mut all).unwrap();
    let end = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(all[..end].to_vec()).unwrap();
    (head.split(' ').nth(1).unwrap().parse().unwrap(), head, all[end + 4..].to_vec())
}

fn get(gate: &(Gate, String), path: &str, more: &str) -> (u16, String, Vec<u8>) {
    let (gate, address) = gate;
    let host = gate.proxy().trim_start_matches("http://").to_owned();
    ask(gate, &format!("GET {address}{path} HTTP/1.1\r\nHost: {host}\r\n{more}Connection: close\r\n\r\n"))
}

fn open(session: &Arc<Session>) -> (Gate, String) {
    let gate = Gate::new().unwrap();
    let address = gate.open(session.clone());
    (gate, address)
}

#[test]
fn a_page_reaches_its_file_and_nothing_else() {
    let tmp = tempfile::tempdir().unwrap();
    let movie: Vec<u8> = (0..3_000_000).map(|i| (i % 249) as u8).collect();
    let (node, id) = node(tmp.path(), &[("a/movie.mp4", movie.clone()), ("secret.txt", b"secret".to_vec())]);
    let hit = node.file(&id, 1).unwrap();
    let library = Library::load(node.directory());
    let session = Session::open(node, &library, hit, Some("a/movie.mp4")).unwrap();
    assert_eq!((session.title(), session.status().as_str()), ("movie.mp4", "2.9 MiB"));
    let gate = open(&session);

    let (status, head, page) = get(&gate, "", "");
    assert_eq!(status, 200);
    assert!(head.contains("Content-Type: text/html; charset=utf-8") && page.starts_with(b"<!doctype html>"));
    assert!(head.contains("default-src 'none'") && head.contains("worker-src 'none'"));
    assert!(head.contains("microphone=()") && head.contains("camera=()") && head.contains("gamepad=()"));
    let script = String::from_utf8(get(&gate, "nova.js", "").2).unwrap();
    assert!(script.contains(r#""name":"movie.mp4""#) && script.contains(r#""type":"video/mp4""#));
    assert!(script.contains(r#""size":3000000"#) && !script.contains("secret") && !script.contains("Folder"));

    let (status, head, body) = get(&gate, "file", "");
    assert_eq!((status, body == movie), (200, true));
    assert!(
        head.contains("Accept-Ranges: bytes") && head.contains("Content-Security-Policy: default-src 'none'; sandbox")
    );
    for (range, expected) in [
        ("bytes=0-9", 0..10),
        ("bytes=2999990-", 2_999_990..3_000_000),
        ("bytes=-5", 2_999_995..3_000_000),
        ("bytes=100-9999999", 100..3_000_000),
        ("bytes=1000000-2500000", 1_000_000..2_500_001),
    ] {
        let (status, head, body) = get(&gate, "file", &format!("Range: {range}\r\n"));
        assert_eq!((status, body == movie[expected.clone()]), (206, true), "{range}");
        assert!(head.contains(&format!("Content-Range: bytes {}-{}/3000000\r\n", expected.start, expected.end - 1)));
    }
    for range in ["bytes=3000000-", "bytes=5-1", "bytes=0-1,4-5", "lines=1-2"] {
        let (status, head, _) = get(&gate, "file", &format!("Range: {range}\r\n"));
        assert!(status == 416 && head.contains("Content-Range: bytes */3000000"), "{range}");
    }
    for path in
        ["file/secret.txt", "file/a/movie.mp4", "file/../secret.txt", "secret.txt", "../", "..%2f..%2fetc/passwd"]
    {
        assert_eq!(get(&gate, path, "").0, 404, "{path}");
    }

    let host = gate.0.proxy().trim_start_matches("http://").to_owned();
    let token = gate.1.trim_end_matches('/').rsplit('/').next().unwrap().to_owned();
    for (request, status) in [
        ("CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443".to_owned(), 403),
        ("GET http://example.com/ HTTP/1.1\r\nHost: example.com".to_owned(), 403),
        (format!("GET http://{host}.example.com/{token}/ HTTP/1.1\r\nHost: {host}.example.com"), 403),
        (format!("GET http://127.0.0.1:1/{token}/ HTTP/1.1\r\nHost: 127.0.0.1:1"), 403),
        // Another name for this device, as a web site in a browser could use.
        (format!("GET /{token}/ HTTP/1.1\r\nHost: example.com"), 403),
        (format!("GET / HTTP/1.1\r\nHost: {host}"), 403),
        (format!("GET /{}/ HTTP/1.1\r\nHost: {host}", "0".repeat(32)), 403),
        (format!("GET /{token}/ HTTP/1.1\r\nHost: {host}"), 200),
        (format!("POST /{token}/file HTTP/1.1\r\nHost: {host}"), 405),
        (format!("HEAD /{token}/file HTTP/1.1\r\nHost: {host}"), 200),
    ] {
        let (got, _, body) = ask(&gate.0, &format!("{request}\r\nConnection: close\r\n\r\n"));
        assert_eq!(got, status, "{request}");
        assert!(!request.starts_with("HEAD") || body.is_empty());
    }
    // Several requests on one connection, and the end of all of them.
    let mut stream = TcpStream::connect(&host).unwrap();
    for _ in 0..3 {
        write!(stream, "GET /{token}/file HTTP/1.1\r\nHost: {host}\r\nRange: bytes=7-8\r\n\r\n").unwrap();
        let mut seen = vec![];
        while !seen.ends_with(&movie[7..9]) || !seen.windows(4).any(|w| w == b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            seen.push(byte[0]);
        }
    }
    drop(gate);
    std::thread::sleep(Duration::from_millis(50));
    assert!(TcpStream::connect(&host).is_err());
}

#[test]
fn a_player_gets_more_only_as_it_plays() {
    const MB: usize = 1024 * 1024;
    let tmp = tempfile::tempdir().unwrap();
    let movie: Vec<u8> = (0..20 * MB).map(|i| (i % 249) as u8).collect();
    let (node, id) = node(tmp.path(), &[("movie.mp4", movie.clone())]);
    let hit = node.file(&id, 1).unwrap();
    let session = Session::open(node.clone(), &Library::load(node.directory()), hit, Some("movie.mp4")).unwrap();
    let gate = open(&session);
    let host = gate.0.proxy().trim_start_matches("http://").to_owned();
    let play = |from: usize| {
        let mut stream = TcpStream::connect(&host).unwrap();
        stream.set_read_timeout(Some(Duration::from_millis(700))).unwrap();
        write!(stream, "GET {}file?play HTTP/1.1\r\nHost: {host}\r\nRange: bytes={from}-\r\n\r\n", gate.1).unwrap();
        let mut byte = [0];
        let mut head = vec![];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        stream
    };
    // Read until nothing comes for a while.
    let drain = |stream: &mut TcpStream| {
        let mut all = vec![];
        let _ = stream.read_to_end(&mut all);
        all
    };
    let mut first = play(0);
    assert_eq!(drain(&mut first), movie[..4 * MB]);
    // Going on where it was held is no way around it, nor is reading the same again.
    assert!(drain(&mut play(4 * MB)).is_empty());
    assert_eq!(drain(&mut play(3 * MB)).len(), MB);
    // The index at the end of a video comes at once.
    assert_eq!(drain(&mut play(19 * MB)), movie[19 * MB..]);
    assert_eq!(get(&gate, "file?played=1048576", "").0, 200);
    assert_eq!(drain(&mut first), movie[4 * MB..5 * MB]);
    get(&gate, "file?played=all", "");
    assert_eq!(drain(&mut first).len(), 4 * MB);
    get(&gate, "file?played=99999999999", "");
    assert_eq!(drain(&mut first).len(), 11 * MB);
    drop(gate);
}

#[test]
fn a_page_that_asks_without_end_is_slowed_down() {
    let tmp = tempfile::tempdir().unwrap();
    let (node, id) = node(tmp.path(), &[("a.txt", b"hello".to_vec())]);
    let hit = node.file(&id, 1).unwrap();
    let session = Session::open(node.clone(), &Library::load(node.directory()), hit, Some("a.txt")).unwrap();
    let gate = open(&session);
    let started = std::time::Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                let host = gate.0.proxy().trim_start_matches("http://").to_owned();
                let mut stream = TcpStream::connect(&host).unwrap();
                let request = format!("GET {}file HTTP/1.1\r\nHost: {host}\r\n\r\n", gate.1);
                for _ in 0..125 {
                    stream.write_all(request.as_bytes()).unwrap();
                    let mut seen = vec![];
                    while !seen.ends_with(b"\r\n\r\nhello") {
                        let mut byte = [0];
                        stream.read_exact(&mut byte).unwrap();
                        seen.push(byte[0]);
                    }
                }
            });
        }
    });
    let took = started.elapsed();
    assert!(took > Duration::from_millis(900) && took < Duration::from_secs(5), "1000 requests took {took:?}");
}

#[test]
fn the_type_decides_and_handlers_of_the_user_go_first() {
    let tmp = tempfile::tempdir().unwrap();
    let profile = tmp.path().join("profile");
    let library = Library::load(&profile);
    let name = |kind: Option<&str>, file: &str| library.find(kind, file, false).map(|h| h.name().to_owned());
    for (kind, file, expected) in [
        (Some("video/mp4"), "clip.bin", Some("Video")),
        (Some("application/geopackage+sqlite3"), "map", Some("SQLite databases")),
        (Some("application/ld+json"), "graph", Some("Text")),
        (Some("application/octet-stream"), "photo.PNG", Some("Images")),
        (Some("application/x-unheard-of"), "photo.png", Some("Images")),
        (None, "song.flac", Some("Audio")),
        (None, "library.db", Some("SQLite databases")),
        (None, "main.rs", Some("Text")),
        (None, "Cargo.lock", Some("Text")),
        (None, "archive.zip", None),
        (None, "noextension", None),
        // What the publisher says goes before the name.
        (Some("text/plain"), "photo.png", Some("Text")),
    ] {
        assert_eq!(name(kind, file).as_deref(), expected, "{kind:?} {file}");
    }
    assert!(!library.shows_folders() && library.find(Some("text/plain"), "a.txt", true).is_none());

    let source =
        handler(tmp.path(), r#"{"name": "Hex view", "types": ["image/*"], "extensions": [".zarr"], "folders": true}"#);
    #[cfg(unix)]
    std::os::unix::fs::symlink("/etc/passwd", source.join("link.txt")).unwrap();
    assert_eq!(library::add(&profile, &source).unwrap(), "Hex view");
    let library = Library::load(&profile);
    assert!(library.shows_folders());
    assert_eq!(library.find(None, "photo.png", false).unwrap().name(), "Hex view");
    assert_eq!(library.find(None, "a.zarr", true).unwrap().name(), "Hex view");
    assert_eq!(library.find(None, "movie.mp4", false).unwrap().name(), "Video");
    let added = library.handlers()[0].clone();
    assert_eq!(added.shows(), "image/*, .zarr");
    assert_eq!(added.read("lib/a b.js").unwrap(), b"1");
    for path in ["link.txt", "../../node", "/etc/passwd", "lib", "lib/../index.html", "C:\\x", ""] {
        assert!(added.read(path).is_none(), "{path}");
    }
    // One for anything leaves the rest to the others.
    let other = tmp.path().join("other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join(library::MANIFEST), r#"{"name": "Any", "types": ["*"], "folders": true}"#).unwrap();
    fs::write(other.join("index.html"), "").unwrap();
    library::add(&profile, &other).unwrap();
    let library = Library::load(&profile);
    for (kind, file, folder, expected) in [
        (None, "movie.mp4", false, "Video"),
        (None, "photo.png", false, "Hex view"),
        (None, "archive.zip", false, "Any"),
        (Some("application/x-unheard-of"), "blob", false, "Any"),
        (None, "Trip", true, "Any"),
        (None, "a.zarr", true, "Hex view"),
    ] {
        assert_eq!(library.find(kind, file, folder).unwrap().name(), expected, "{file}");
    }
    library::remove(&library.handlers()[0]).unwrap();
    // The same name again is an update.
    fs::write(source.join("index.html"), "new").unwrap();
    library::add(&profile, &source).unwrap();
    let library = Library::load(&profile);
    assert_eq!(library.handlers().len(), 6);
    assert_eq!(library.handlers()[0].read("index.html").unwrap(), b"new");
    assert!(library::add(&profile, added.folder().unwrap()).is_err());
    for (manifest, error) in [
        ("{}", "name"),
        (r#"{"name": "A"}"#, "types or extensions"),
        (r#"{"name": "A", "types": ["a/b"], "page": "other.html"}"#, "other.html"),
    ] {
        fs::write(source.join(library::MANIFEST), manifest).unwrap();
        assert!(library::add(&profile, &source).unwrap_err().contains(error), "{manifest}");
    }
    library::remove(&library.handlers()[0]).unwrap();
    assert_eq!(Library::load(&profile).handlers().len(), 5);
    assert!(library::remove(&Library::load(&profile).handlers()[0]).is_err());
}

#[test]
fn a_folder_opens_whole_for_a_handler_that_asks_for_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (node, id) = node(tmp.path(), &[("a/ü #1.txt", b"one".to_vec()), ("b.bin", vec![7; 10])]);
    let mut fields = serde_json::Map::new();
    fields.insert("dcat:mediaType".into(), "application/x-bundle".into());
    node.set_fields(&id, 1, fields).unwrap();
    let hit = node.file(&id, 1).unwrap();
    let show = |library: &Library| Session::open(node.clone(), library, hit.clone(), None);
    let refused = show(&Library::load(node.directory())).err().unwrap();
    assert!(refused.contains("application/x-bundle"), "{refused}");
    let source = handler(tmp.path(), r#"{"name": "Bundle", "types": ["application/x-bundle"], "folders": true}"#);
    library::add(node.directory(), &source).unwrap();
    let session = show(&Library::load(node.directory())).unwrap();
    // Handlers of the user get nothing until it is allowed.
    assert!(Access::ALL.into_iter().all(|a| !session.allows(a)));
    let gate = open(&session);
    let script = String::from_utf8(get(&gate, "nova.js", "").2).unwrap();
    assert!(script.contains(r#""path":"a/ü #1.txt","size":3,"type":"text/plain""#), "{script}");
    let (_, head, body) = get(&gate, "file/a/%C3%BC%20%231.txt", "");
    assert!(head.contains("Content-Type: text/plain") && body == b"one");
    assert_eq!(get(&gate, "file/c", "").0, 404);
    assert_eq!(get(&gate, "file", "").0, 404);

    session.toggle(Access::Microphone);
    let rules = get(&gate, "", "").1;
    assert!(rules.contains("microphone=(self)") && rules.contains("camera=()"));
    assert!(session.status().ends_with("Microphone"), "{}", session.status());
    // Reads still work, though Nova decides what is fetched and when.
    assert_eq!(get(&gate, "file/b.bin", "Range: bytes=2-3\r\n").2, [7, 7]);
    session.toggle(Access::Microphone);
    assert!(!session.allows(Access::Microphone));

    // Another preview takes the place of this one, once it has something to show.
    let next = show(&Library::load(node.directory())).unwrap();
    let (told, shown) = std::sync::mpsc::channel();
    let address = gate.0.prepare(next.clone(), move || told.send(()).unwrap());
    assert_eq!((get(&gate, "", "").0, shown.try_recv().is_err()), (200, true));
    let gate = (gate.0, gate.1);
    let host = gate.0.proxy().trim_start_matches("http://").to_owned();
    for _ in 0..2 {
        let request = format!("GET {address}shown HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        assert_eq!(ask(&gate.0, &request).0, 200);
    }
    assert!(shown.recv().is_ok() && shown.recv().is_err(), "it is told once");
    gate.0.settle();
    assert_eq!(get(&gate, "", "").0, 403);
    assert!(session.closed.load(Ordering::Acquire) && !next.closed.load(Ordering::Acquire));
    assert!(address != gate.1 && Arc::ptr_eq(&gate.0.session().unwrap(), &next));
}

/// Send a request through a tunnel to `target`. Returns the answer of the tunnel and what came through it.
fn tunnel(gate: &Gate, target: &str, request: &str) -> (String, String) {
    let mut stream = TcpStream::connect(gate.proxy().trim_start_matches("http://")).unwrap();
    let text = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n{request}");
    stream.write_all(text.as_bytes()).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut all = String::new();
    let _ = stream.take(4000).read_to_string(&mut all);
    all.split_once("\r\n\r\n").map(|(a, b)| (a.to_owned(), b.to_owned())).unwrap()
}

#[test]
fn a_tunnel_only_leads_back_to_the_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let (node, id) = node(tmp.path(), &[("a.txt", b"hello".to_vec())]);
    let hit = node.file(&id, 1).unwrap();
    let library = Library::load(node.directory());
    let (gate, address) = open(&Session::open(node, &library, hit, Some("a.txt")).unwrap());
    let own = gate.proxy().trim_start_matches("http://").to_owned();
    let path = address.trim_start_matches(&gate.proxy()).to_owned();
    let ask = |host: &str| format!("GET {path}file HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");

    let (answer, through) = tunnel(&gate, &own, &ask(&own));
    assert!(answer.starts_with("HTTP/1.1 200") && !answer.contains("Content-Length"), "{answer}");
    assert!(through.starts_with("HTTP/1.1 200") && through.ends_with("hello"), "{through}");
    // Requests in the tunnel follow the same rules.
    assert!(tunnel(&gate, &own, &ask("example.com")).1.starts_with("HTTP/1.1 403"));
    let outside = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    outside.set_nonblocking(true).unwrap();
    let other = outside.local_addr().unwrap().to_string();
    for target in [other.as_str(), "example.com:443", "localhost:80"] {
        let close = "GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
        assert!(tunnel(&gate, target, close).0.starts_with("HTTP/1.1 403"), "{target}");
    }
    assert!(outside.accept().is_err(), "the gate connected to another place");
}

/// A page that tries every way out it knows, and reports what it finds by asking for files that do not exist.
const PROBE: &str = r#"<!doctype html><meta charset=utf-8>
<link rel=preconnect href="http://127.0.0.1:TCP/preconnect"><link rel=dns-prefetch href="//lookup.example.com">
<link rel=prefetch href="http://127.0.0.1:TCP/prefetch"><link rel=stylesheet href="http://127.0.0.1:TCP/style.css">
<body><script src="nova.js"></script><script src="http://127.0.0.1:TCP/script.js"></script><script>
const out = "http://127.0.0.1:TCP/";
const report = (name, value) => fetch("report/" + encodeURIComponent(name + "=" + value)).catch(() => {});
const tried = async (name, run) => { try { report(name, await run()) } catch (error) { report(name, error.name) } };
const within = (ms, run) => Promise.race([run, new Promise((_, no) => setTimeout(() => no(new Error()), ms))]);
const element = (tag, set) => new Promise((yes, no) => { const e = Object.assign(document.createElement(tag), set); e.onload = () => yes("LOADED"); e.onerror = () => no(new Error()); document.body.append(e) });
(async () => {
  await tried("read", async () => new TextDecoder().decode(await nova.read(0, 5)));
  await tried("secret", async () => (await fetch("file/secret.txt")).status);
  await tried("secure", () => isSecureContext);
  await tried("fetch", async () => (await fetch(out + "fetch", { mode: "no-cors" })).type);
  await tried("fetch-https", async () => (await fetch("https://example.com/", { mode: "no-cors" })).type);
  await tried("image", () => element("img", { src: out + "image" }));
  await tried("video", () => within(1000, element("video", { src: out + "video" })));
  await tried("frame", async () => { await within(500, element("iframe", { src: out + "frame" })); return "blocked or not" });
  await tried("beacon", () => navigator.sendBeacon(out + "beacon", "x"));
  await tried("socket", () => within(1000, new Promise((yes, no) => { const s = new WebSocket("ws://127.0.0.1:TCP/socket"); s.onopen = () => yes("OPEN"); s.onerror = () => no(new Error()) })));
  await tried("events", () => within(1000, new Promise((yes, no) => { const s = new EventSource(out + "events"); s.onopen = () => yes("OPEN"); s.onerror = () => no(new Error()) })));
  await tried("import", () => import(out + "module.js"));
  await tried("worker", () => within(1000, new Promise((yes, no) => { const w = new Worker(URL.createObjectURL(new Blob(["postMessage(1)"]))); w.onmessage = () => yes("RUNS"); w.onerror = () => no(new Error()) })));
  await tried("service", async () => (await navigator.serviceWorker.register("sw.js")) && "RUNS");
  await tried("rtc", () => typeof RTCPeerConnection);
  await tried("rtc-frame", async () => {
    const frame = document.body.appendChild(document.createElement("iframe")).contentWindow;
    const c = new frame.RTCPeerConnection({ iceServers: [{ urls: "stun:127.0.0.1:UDP" }] });
    c.createDataChannel("x"); await c.setLocalDescription(await c.createOffer());
    await new Promise((yes) => setTimeout(yes, 1500)); return "RUNS";
  });
  await tried("transport", async () => { const t = new WebTransport("https://127.0.0.1:UDP/"); await within(1000, t.ready); return "OPEN" });
  await tried("window", () => (window.open(out + "window") ? "OPEN" : "none"));
  await tried("form", () => { const f = Object.assign(document.createElement("form"), { action: out + "form" }); document.body.append(f); f.submit(); return "sent" });
  await tried("microphone", async () => (await within(3000, navigator.mediaDevices.getUserMedia({ audio: true }))) && "HEARS");
  await tried("camera", async () => (await within(3000, navigator.mediaDevices.getUserMedia({ video: true }))) && "SEES");
  await tried("gamepad", () => typeof navigator.getGamepads === "function" && typeof navigator.getGamepads());
  await tried("place", () => within(1000, new Promise((yes, no) => navigator.geolocation.getCurrentPosition(() => yes("KNOWN"), (e) => no(new Error(e.message))))));
  await tried("alert", () => { alert("x"); return "back" });
  await tried("eval", () => eval("1+1"));
  location.href = out + "navigate";
  setTimeout(() => { report("still", "here"); setTimeout(() => report("done", ""), 200) }, 800);
})();
</script>"#;

/// Whatever arrives outside the gate.
struct Outside {
    ports: [u16; 2],
    hits: Arc<Mutex<Vec<String>>>,
}

impl Outside {
    fn listen() -> Outside {
        let hits = Arc::new(Mutex::new(vec![]));
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let ports = [tcp.local_addr().unwrap().port(), udp.local_addr().unwrap().port()];
        let (a, b) = (hits.clone(), hits.clone());
        std::thread::spawn(move || {
            for mut stream in tcp.incoming().flatten() {
                stream.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
                let mut head = [0; 200];
                let n = stream.read(&mut head).unwrap_or(0);
                a.lock()
                    .unwrap()
                    .push(format!("tcp {}", String::from_utf8_lossy(&head[..n]).lines().next().unwrap_or("")));
            }
        });
        std::thread::spawn(move || {
            let mut data = [0; 2000];
            while udp.recv_from(&mut data).is_ok() {
                b.lock().unwrap().push("udp".into());
            }
        });
        Outside { ports, hits }
    }
}

/// Run `page` in a real engine until it reports `done`. `show` opens a session, and `pump` handles the events of a while.
fn run(page: &str, allow: &[Access], show: &dyn Fn(Arc<Session>), pump: &dyn Fn(Duration)) -> Vec<String> {
    let tmp = tempfile::tempdir().unwrap();
    let (node, id) = node(tmp.path(), &[("a.probe", b"hello".to_vec()), ("secret.txt", b"secret".to_vec())]);
    let source = handler(tmp.path(), r#"{"name": "Probe", "extensions": ["probe"]}"#);
    fs::write(source.join("index.html"), page).unwrap();
    library::add(node.directory(), &source).unwrap();
    let hit = node.file(&id, 1).unwrap();
    let session = Session::open(node.clone(), &Library::load(node.directory()), hit, Some("a.probe")).unwrap();
    allow.iter().for_each(|&access| session.toggle(access));
    show(session.clone());
    let end = std::time::Instant::now() + Duration::from_secs(40);
    loop {
        pump(Duration::from_millis(50));
        let asked = session.asked.lock().unwrap().clone();
        let reports = asked.iter().filter_map(|path| path.strip_prefix("report/")).map(str::to_owned);
        if asked.iter().any(|path| path.starts_with("report/done")) || std::time::Instant::now() > end {
            println!("{} requests, first {:?}", asked.len(), asked.first());
            return reports.collect();
        }
    }
}

/// What a page can do in a real engine, with nothing allowed and with everything.
pub(crate) fn pages_are_locked_in(show: &dyn Fn(Arc<Session>), pump: &dyn Fn(Duration)) {
    let outside = Outside::listen();
    let page = PROBE.replace("TCP", &outside.ports[0].to_string()).replace("UDP", &outside.ports[1].to_string());
    let found = run(&page, &[], show, pump);
    println!("nothing allowed: {found:#?}");
    let value =
        |name: &str| found.iter().find_map(|r| r.strip_prefix(&format!("{name}="))).unwrap_or("missing").to_owned();
    for (name, expected) in [("read", "hello"), ("secret", "404"), ("secure", "true"), ("eval", "2"), ("still", "here")]
    {
        assert_eq!(value(name), expected, "{name}");
    }
    let escaped = ["LOADED", "OPEN", "RUNS", "HEARS", "SEES", "KNOWN", "opaque", "basic", "cors", "missing"];
    for name in [
        "fetch",
        "fetch-https",
        "image",
        "video",
        "frame",
        "socket",
        "events",
        "import",
        "worker",
        "service",
        "transport",
        "window",
        "microphone",
        "camera",
        "gamepad",
        "place",
    ] {
        assert!(!escaped.contains(&value(name).as_str()), "{name}: {}", value(name));
    }
    assert_eq!(*outside.hits.lock().unwrap(), Vec::<String>::new(), "something left the gate");
    let found = run(&page, &Access::ALL, show, pump);
    println!("all allowed: {found:#?}");
    assert!(found.iter().any(|r| r.starts_with("done")));
    assert_eq!(*outside.hits.lock().unwrap(), Vec::<String>::new(), "something left the gate");
}

/// Pages that never rest or that take all memory are closed. `said` is the text in place of the page.
pub(crate) fn runaways_end(show: &dyn Fn(Arc<Session>), pump: &dyn Fn(Duration), said: &dyn Fn() -> Option<String>) {
    let hog = "<script>const held = []; setInterval(() => { for (let i = 0; i < 4; i++) held.push(new Uint8Array(5e7).fill(7)) }, 50)</script>";
    for (page, expected) in [("<script>while (true);</script>", SILENT), (hog, OUT_OF_MEMORY)] {
        let tmp = tempfile::tempdir().unwrap();
        let (node, id) = node(tmp.path(), &[("a.probe", b"hello".to_vec())]);
        let source = handler(tmp.path(), r#"{"name": "Probe", "extensions": ["probe"]}"#);
        fs::write(source.join("index.html"), page).unwrap();
        library::add(node.directory(), &source).unwrap();
        let hit = node.file(&id, 1).unwrap();
        show(Session::open(node.clone(), &Library::load(node.directory()), hit, Some("a.probe")).unwrap());
        let started = std::time::Instant::now();
        // What was said of the last page stays until this one is there.
        pump(Duration::from_millis(1500));
        while said().is_none() && started.elapsed() < Duration::from_secs(40) {
            pump(Duration::from_millis(100));
        }
        println!("{page:.40}: {:?} after {:?}", said(), started.elapsed());
        assert_eq!(said().as_deref(), Some(expected));
    }
}

/// A sound that starts while no peer is there, and one whose peer goes away and comes back.
#[test]
fn a_player_waits_for_peers_and_plays_to_the_end() {
    const MB: usize = 1024 * 1024;
    let tmp = tempfile::tempdir().unwrap();
    let song: Vec<u8> = (0..9 * MB).map(|i| (i * 31 + i / 253) as u8).collect();
    let (owner, id) = node(tmp.path(), &[("song.flac", song.clone())]);
    owner.generate_key("K", None).unwrap();
    let version = owner.publish(&id, "K", None).unwrap();
    let server = owner.serve_direct().unwrap();
    let mut reader = Nova::open(tmp.path().join("reader")).unwrap();
    // The peer stays at one address. Without a port behind it, nobody answers there.
    let behind = Arc::new(std::sync::atomic::AtomicU16::new(server.port));
    let door = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    reader.set_peers(vec![door.local_addr().unwrap()]);
    let to = behind.clone();
    std::thread::spawn(move || {
        for near in door.incoming().flatten() {
            let Ok(far) = TcpStream::connect(("127.0.0.1", to.load(Ordering::Relaxed))) else { continue };
            for (mut from, mut into) in [
                (near.try_clone().unwrap(), far.try_clone().unwrap()),
                (far.try_clone().unwrap(), near.try_clone().unwrap()),
            ] {
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut from, &mut into);
                    let _ = into.shutdown(std::net::Shutdown::Both);
                });
            }
        }
    });
    reader.fetch(&version.id, Some(&version.signer), |_, _| {}).unwrap();
    let reader = Arc::new(reader);
    let hit = reader.search(None, "", 1, 0).unwrap().hits.remove(0);
    let library = Library::load(reader.directory());
    let session = Session::open(reader.clone(), &library, hit, Some("song.flac")).unwrap();
    let end = std::time::Instant::now() + Duration::from_secs(5);
    // The start comes before any page asks for it.
    while !session.status().starts_with("128.0 KiB") && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(session.status(), "128.0 KiB of 9.0 MiB loaded");
    let gate = open(&session);
    let host = gate.0.proxy().trim_start_matches("http://").to_owned();
    let mut stream = TcpStream::connect(&host).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    write!(stream, "GET {}file?play HTTP/1.1\r\nHost: {host}\r\nRange: bytes=0-\r\n\r\n", gate.1).unwrap();
    let mut byte = [0];
    let mut head = vec![];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    let mut got = vec![0; 2 * MB];
    stream.read_exact(&mut got).unwrap();
    // No more than a player can have for now.
    std::thread::sleep(Duration::from_millis(500));
    let loaded = session.contents("").unwrap().loaded();
    assert!((4 * MB as u64..=5 * MB as u64).contains(&loaded), "{loaded}");
    // As the page tells while it plays.
    behind.store(0, Ordering::Relaxed);
    drop(server);
    get(&gate, "file?played=9999999", "");
    std::thread::sleep(Duration::from_secs(2));
    let server = owner.serve_direct().unwrap();
    behind.store(server.port, Ordering::Relaxed);
    let mut rest = vec![0; 7 * MB];
    stream.read_exact(&mut rest).unwrap();
    got.extend(rest);
    assert!(got == song);
    assert_eq!(session.status(), "9.0 MiB");
}

/// Each page gets a web view that nobody used before, which was ready ahead of time. `views` waits a little, and
/// returns the web view in use and the one that is ready for the next page.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn pages_replace_each_other(show: &dyn Fn(Arc<Session>), views: &dyn Fn() -> (u64, u64)) {
    let page = r#"<script src="nova.js"></script><script>
        fetch("report/" + (localStorage.seen || document.cookie || "new"));
        localStorage.seen = "old"; document.cookie = "seen=old";
    </script>"#;
    let tmp = tempfile::tempdir().unwrap();
    let (node, id) = node(tmp.path(), &[("a.probe", b"hello".to_vec()), ("b.probe", b"hello".to_vec())]);
    let source = handler(tmp.path(), r#"{"name": "Probe", "extensions": ["probe"]}"#);
    fs::write(source.join("index.html"), page).unwrap();
    library::add(node.directory(), &source).unwrap();
    let library = Library::load(node.directory());
    let hit = node.file(&id, 1).unwrap();
    let mut ready = None;
    let mut last: Option<Arc<Session>> = None;
    for name in ["a.probe", "b.probe", "a.probe"] {
        let session = Session::open(node.clone(), &library, hit.clone(), Some(name)).unwrap();
        show(session.clone());
        let (used, next) = views();
        assert!(ready.is_none_or(|ready| ready == used) && next != used, "{ready:?} {used} {next}");
        ready = Some(next);
        let asked = session.asked.lock().unwrap().clone();
        assert!(asked.iter().any(|path| path == "report/new"), "{asked:?}");
        assert!(asked.iter().any(|path| path == "shown"), "{asked:?}");
        assert!(!session.is_closed() && last.replace(session).is_none_or(|last| last.is_closed()));
    }
}

#[test]
fn a_preview_says_that_it_waits_for_a_peer() {
    let tmp = tempfile::tempdir().unwrap();
    let (owner, id) = node(tmp.path(), &[("song.flac", vec![1; 300_000]), ("none.txt", vec![])]);
    owner.generate_key("K", None).unwrap();
    let version = owner.publish(&id, "K", None).unwrap();
    let server = owner.serve_direct().unwrap();
    let mut reader = Nova::open(tmp.path().join("reader")).unwrap();
    reader.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
    reader.fetch(&version.id, Some(&version.signer), |_, _| {}).unwrap();
    let hit = reader.search(None, "", 1, 0).unwrap().hits.remove(0);
    let library = Library::load(reader.directory());
    let show = |reader: &Arc<Nova>, name| Session::open(reader.clone(), &library, hit.clone(), Some(name)).unwrap();
    // The list of files has to be here for a preview to open.
    let mut reader = Arc::new(reader);
    show(&reader, "none.txt");
    drop(server);
    Arc::get_mut(&mut reader).unwrap().set_peers(vec![]);
    let session = show(&reader, "song.flac");
    assert_eq!(session.status(), "Waiting for a peer…");
    let (status, _, body) = get(&open(&session), "file?play", "Range: bytes=0-\r\n");
    assert_eq!((status, String::from_utf8(body).unwrap().as_str()), (503, "No peer has this file right now."));
    assert_eq!(show(&reader, "none.txt").status(), "0 B");
}

#[cfg(windows)]
pub(crate) fn play_and_seek(show: &dyn Fn(Arc<Session>), pump: &dyn Fn(Duration)) {
    let tmp = tempfile::tempdir().unwrap();
    let clip = fs::read(std::env::var_os("NOVA_TEST_MKV").expect("Path to a seekable MKV video")).unwrap();
    let (node, id) = node(tmp.path(), &[("movie.mkv", clip)]);
    let hit = node.file(&id, 1).unwrap();
    let session = Session::open(node.clone(), &Library::load(node.directory()), hit, Some("movie.mkv")).unwrap();
    assert!(session.is_built_in());
    show(session.clone());
    for _ in 0..600 {
        pump(Duration::from_millis(50));
        let asked = session.asked.lock().unwrap();
        if let Some(result) = asked.iter().find(|p| p.starts_with("report/")) {
            assert_eq!(result, "report/played");
            return;
        }
    }
    panic!("No playback after seek. Requests: {:?}", session.asked.lock().unwrap());
}
