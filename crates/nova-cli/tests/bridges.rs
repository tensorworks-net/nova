//! No external client or public network is needed. Isolate process-local
//! client configuration in disposable CLI subprocesses.
use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

const ROOT: &str = "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85";
const CID: &str = "bafkreif2pall7dybz7vecqka3zo24irdwabwdi4wc55jznaq75q7eaavvu";
const TTH: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

fn cli(dir: &Path, port: u16) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nova-cli"));
    cmd.env("NOVA_KEYSTORE", "0")
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/dev/null")
        .env("NOVA_DATA_DIR", dir.join("profile"))
        .args(["--no-lan", "--no-internet", "--bootstrap", "127.0.0.1:43897", "--wait", "0"])
        .env("NOVA_KUBO_PORT", port.to_string())
        .env("NOVA_SLSKD_PORT", port.to_string())
        .env("NOVA_AIRDC_PORT", port.to_string())
        .env("NOVA_SLSKD_DOWNLOADS", dir)
        .env("NOVA_SLSKD_API_KEY", "fake-key")
        .env("NOVA_AIRDC_USER", "tester")
        .env("NOVA_AIRDC_PASSWORD", "example")
        .env("NOVA_AIRDC_INBOX", dir)
        .env_remove("NOVA_AIRDC_CID")
        .env("NOVA_AMULE_INCOMING", dir)
        .env("NOVA_AMULECMD", dir.join("mock-amulecmd"));
    cmd
}

fn run(dir: &Path, port: u16, args: &[&str]) -> Value {
    let out = cli(dir, port).args(args).output().unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

fn mock(
    listener: &TcpListener,
    reply: impl FnOnce(&str, &str, Value) -> &'static str + Send + 'static,
) -> thread::JoinHandle<()> {
    let listener = listener.try_clone().unwrap();
    thread::spawn(move || {
        let start = Instant::now();
        let mut stream = loop {
            if let Ok((s, _)) = listener.accept() {
                break s;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "No adapter request");
            thread::sleep(Duration::from_millis(10));
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut input = BufReader::new(&stream);
        let mut first = String::new();
        input.read_line(&mut first).unwrap();
        let mut headers = String::new();
        let mut size = 0;
        loop {
            let mut line = String::new();
            assert_ne!(input.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                size = n.trim().parse().unwrap()
            }
            headers.push_str(&line.to_ascii_lowercase());
        }
        let mut raw = vec![0; size];
        input.read_exact(&mut raw).unwrap();
        let json = if size > 0 { serde_json::from_slice(&raw).unwrap() } else { Value::Null };
        let body = reply(first.trim(), &headers, json);
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    })
}

#[test]
fn exact_import_attach_recovery_and_native_only_download() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let call = |args: &[&str]| run(dir, port, args);
    let id = call(&["create", "mirrors"])["id"].as_str().unwrap().to_string();
    let uri = format!("ipfs://{CID}");
    let root = dir.join("profile/files").join(ROOT);
    let args = ["import-source", &id, &uri, "sample", "3", ROOT];
    assert!(!cli(dir, port).args(args).output().unwrap().status.success());
    call(&["bridge", "ipfs", "on"]);
    for body in ["xyz", "ab", "abcd", "abc"] {
        let worker = mock(&listener, move |path, _, _| {
            assert_eq!(path, format!("POST /api/v0/cat?arg={CID} HTTP/1.1"));
            body
        });
        let out = cli(dir, port).args(args).output().unwrap();
        worker.join().unwrap();
        assert_eq!(out.status.success(), body == "abc", "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(root.exists(), body == "abc");
    }
    call(&["bridge", "dc", "on"]);
    let inbox = dir.to_path_buf();
    let worker = mock(&listener, move |path, headers, body| {
        assert_eq!(path, "POST /api/v1/queue/bundles/file HTTP/1.1");
        assert!(headers.contains("authorization: basic "));
        assert_eq!(body["tth"], TTH);
        assert_eq!(body["size"], 3);
        assert_eq!(Path::new(body["target_directory"].as_str().unwrap()), inbox);
        fs::write(inbox.join(body["target_name"].as_str().unwrap()), "abc").unwrap();
        "{}"
    });
    call(&["attach-source", &id, "1", &format!("urn:tree:tiger:{TTH}")]);
    worker.join().unwrap();
    call(&["bridge", "soulseek", "on"]);
    let inbox = dir.to_path_buf();
    let worker = mock(&listener, move |path, headers, body| {
        assert_eq!(path, "POST /api/v0/transfers/downloads/batches HTTP/1.1");
        assert!(headers.contains("x-api-key: fake-key"));
        assert_eq!(body["username"], "alice");
        assert_eq!(body["files"], serde_json::json!([{"filename":"folder\\sample","size":3}]));
        let sub = inbox.join(body["options"]["destination"].as_str().unwrap());
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("sample"), "abc").unwrap();
        "{}"
    });
    call(&["attach-source", &id, "1", "slsk://alice/folder/sample"]);
    worker.join().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let program = dir.join("mock-amulecmd");
        fs::write(
            &program,
            r#"#!/bin/sh
set -eu
test "$#" = 2
test "$1" = "-c"
test "$2" = "Add ed2k://|file|nova-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.bin|3|aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa|/"
printf abc > "$NOVA_AMULE_INCOMING/nova-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.bin"
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        call(&["bridge", "ed2k", "on"]);
        call(&["attach-source", &id, "1", "ed2k://|file|ignored|3|aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa|/"]);
        call(&["bridge", "ed2k", "off"]);
    }
    // The first mirror corrupts the file. Nova must try the next verified
    // mirror, and must still work after all clients are disabled.
    fs::remove_file(&root).unwrap();
    let worker = mock(&listener, |_, _, _| "xyz");
    call(&["download", &id, "1", "-o", dir.join("recovered").to_str().unwrap()]);
    worker.join().unwrap();
    assert_eq!(fs::read(&root).unwrap(), b"abc");
    for bridge in ["ipfs", "soulseek", "dc"] {
        call(&["bridge", bridge, "off"]);
    }
    call(&["download", &id, "1", "-o", dir.join("native").to_str().unwrap()]);
    assert_eq!(fs::read(dir.join("native/sample")).unwrap(), b"abc");

    // Signed fallback metadata survives publication. Readers need no
    // client configuration when native content is available.
    let node = nova_core::Nova::open(dir.join("profile")).unwrap();
    node.generate_key("test", Some("test-only")).unwrap();
    let v = node.publish(&id, "test", Some("test-only")).unwrap();
    let server = node.serve_direct().unwrap();
    let mut reader = nova_core::Nova::open(dir.join("reader")).unwrap();
    reader.set_peers(vec![std::net::SocketAddr::from(([127, 0, 0, 1], server.port))]);
    reader.fetch(&v.id, Some(&v.signer), |_, _| {}).unwrap();
    let hit = reader.file(&v.index_id, 1).unwrap();
    let bridges = hit.file.mirror_bridges();
    assert!(bridges.starts_with(&["ipfs", "dc", "soulseek"]));
    let paths = reader.download(&hit, &[], Some(&dir.join("peer")), |p| assert_eq!(p.via, "Nova")).unwrap();
    assert_eq!(fs::read(&paths[0]).unwrap(), b"abc");
}
