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
fn seeding_is_automatic_and_resumes_after_bridge_and_privacy_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let call = |args: &[&str]| run(dir, 1, args);
    let index = call(&["create", "Music"]);
    let id = index["id"].as_str().unwrap();
    let bt = call(&["bittorrent", "on"]);
    let options = bt["extensions"][0]["options"].as_array().unwrap();
    assert_eq!(options.len(), 1);
    assert_eq!(options[0]["id"], "forward");
    assert!(!cli(dir, 1).args(["bittorrent", "off", "--seed"]).output().unwrap().status.success());

    let settings = dir.join("profile/settings.json");
    let mut legacy: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    legacy["extensions"]["bittorrent"]["options"]["seed"] = Value::Bool(false);
    fs::write(&settings, legacy.to_string()).unwrap();
    let sample = dir.join("sample.txt");
    let output = dir.join("sample.torrent");
    fs::write(&sample, "existing data").unwrap();
    let torrent = call(&["create-torrent", sample.to_str().unwrap(), output.to_str().unwrap(), "--seed", id]);
    let hash = torrent["infohash"].as_str().unwrap();
    assert_eq!(call(&["seeding"])[0]["infohash"], hash);
    for (command, suspend, resume) in [("private-only", "on", "off"), ("bittorrent", "off", "on")] {
        assert_eq!(call(&["seeding"])[0]["state"], "Waiting");
        call(&[command, suspend]);
        assert_eq!(call(&["seeding"])[0]["state"], "Disabled");
        call(&[command, resume]);
    }
    assert_eq!(call(&["seeding"])[0]["state"], "Waiting");
    call(&["seeding", "--stop", hash]);
    assert_eq!(call(&["seeding"]), serde_json::json!([]));
    assert!(sample.is_file());
}

#[test]
fn deleting_a_torrent_transfer_withdraws_the_seed_but_clearing_history_keeps_it() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let call = |args: &[&str]| run(dir, 1, args);
    let index = call(&["create", "Music"]);
    let id = index["id"].as_str().unwrap();
    call(&["bittorrent", "on", "--dht", "off", "--local-discovery", "off"]);
    let sample = dir.join("sample.txt");
    let output = dir.join("sample.torrent");
    fs::write(&sample, "existing data").unwrap();
    let torrent = call(&["create-torrent", sample.to_str().unwrap(), output.to_str().unwrap(), "--seed", id]);
    let hash = torrent["infohash"].as_str().unwrap();
    let out = dir.join("downloads");
    let download = || call(&["download-torrent", output.to_str().unwrap(), "--output", out.to_str().unwrap()]);
    download();
    assert_eq!(call(&["seeding"])[0]["infohash"], hash);
    call(&["history", "--clear"]);
    assert_eq!(call(&["seeding"])[0]["infohash"], hash);
    fs::remove_file(out.join("sample.txt")).unwrap();
    download();
    let path = out.join("sample.txt");
    call(&["history", "--delete", path.to_str().unwrap(), "--delete-files"]);
    assert!(!path.exists());
    assert_eq!(call(&["seeding"]), serde_json::json!([]));
    assert!(sample.is_file());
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
    assert!(!root.exists());
    assert_eq!(fs::read(dir.join("recovered/sample")).unwrap(), b"abc");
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

#[test]
fn shared_connection_routes_web_mirrors_and_blocks_uncontrolled_clients() {
    use std::process::Stdio;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let call = |args: &[&str]| run(dir, addr.port(), args);
    let id = call(&["create", "proxy"])["id"].as_str().unwrap().to_string();
    let mut child = cli(dir, addr.port())
        .args([
            "connection",
            "--proxy-type",
            "http",
            "--proxy",
            &addr.to_string(),
            "--proxy-username",
            "user",
            "--proxy-password-stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"fake-proxy-password\n").unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success());
    assert!(!String::from_utf8_lossy(&result.stdout).contains("fake-proxy-password"));
    let saved = call(&["bittorrent"]);
    assert!(saved["connection"]["proxy_auth"].as_bool().unwrap());
    assert_eq!(saved["torrent"]["proxy"], addr.to_string());
    assert!(!saved.to_string().contains("fake-proxy-password"));
    assert!(!cli(dir, addr.port())
        .args(["connection", "--proxy", "elsewhere.invalid:1080"])
        .output()
        .unwrap()
        .status
        .success());
    call(&["bridge", "ipfs", "on"]);
    let uri = format!("ipfs://{CID}");
    let output = cli(dir, addr.port()).args(["import-source", &id, &uri, "unrouted", "3", ROOT]).output().unwrap();
    assert!(!output.status.success());
    assert!(listener.accept().is_err());
    call(&["bridge", "http", "on"]);
    let worker = mock(&listener, |request, headers, _| {
        assert_eq!(request, "GET http://example.invalid/file HTTP/1.1");
        assert!(headers.contains("proxy-authorization: basic "));
        "abc"
    });
    call(&["import-source", &id, "http://example.invalid/file", "example", "3", ROOT]);
    worker.join().unwrap();
    let worker = mock(&listener, |request, _, _| {
        assert_eq!(request, "GET http://example.invalid/list HTTP/1.1");
        "https://tracker.invalid/announce\n"
    });
    call(&["bittorrent", "--tracker-list-url", "http://example.invalid/list"]);
    worker.join().unwrap();
    let profile: Value = serde_json::from_slice(&fs::read(dir.join("profile/settings.json")).unwrap()).unwrap();
    assert_eq!(profile["torrent"]["tracker_list"][0], "https://tracker.invalid/announce");
    call(&["connection", "--proxy", "off"]);
    assert!(!fs::read_to_string(dir.join("profile/settings.json")).unwrap().contains("fake-proxy-password"));
}

#[test]
fn connection_and_torrent_limits_validate_before_saving() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let call = |args: &[&str]| run(dir, 1, args);
    let filter = dir.join("block.p2p");
    fs::write(&filter, "sample:1.1.1.1-1.1.1.2").unwrap();
    let result = call(&[
        "bittorrent",
        "--queueing",
        "on",
        "--max-active",
        "7",
        "--max-downloads",
        "4",
        "--dht",
        "off",
        "--anonymous",
        "on",
        "--require-all",
        "on",
        "--inactive-minutes",
        "45",
        "--seed-action",
        "super-seed",
        "--ban",
        "1.1.1.1",
        "--filter-path",
        filter.to_str().unwrap(),
        "--filter-trackers",
        "on",
        "--tracker",
        "https://tracker.invalid/announce",
        "--append-trackers",
        "on",
    ]);
    assert_eq!(result["torrent"]["max_active"], 7);
    assert_eq!(result["torrent"]["inactive_minutes"], 45);
    assert_eq!(result["torrent"]["seed_action"], "super-seed");
    assert_eq!(result["torrent"]["filter_trackers"], true);
    assert_eq!(result["torrent"]["dht"], false);
    assert_eq!(result["torrent"]["anonymous"], true);
    assert_eq!(call(&["bittorrent"]), result);
    for args in [
        &["bittorrent", "--seed-ratio", "NaN"][..],
        &["bittorrent", "--max-active", "65536"],
        &["connection", "--proxy", "127.0.0.1:0"],
        &["bittorrent", "--tracker", "file:///tmp"],
        &["bittorrent", "--protocol", "utp", "--proxy", "127.0.0.1:1080"],
    ] {
        assert!(!cli(dir, 1).args(args).output().unwrap().status.success());
    }
    assert_eq!(call(&["bittorrent"]), result);
    let bound = call(&["bittorrent", "--protocol", "utp", "--bind-ip", "127.0.0.1"]);
    assert_eq!(bound["torrent"]["protocol"], "utp");
    assert_eq!(bound["connection"]["bind_ip"], "127.0.0.1");
}

#[test]
fn shared_limits_migrate_and_old_options_update_the_same_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let call = |args: &[&str]| run(dir, 1, args);
    fs::create_dir(dir.join("profile")).unwrap();
    let path = dir.join("profile/settings.json");
    fs::write(&path, r#"{"torrent":{"seed_ratio":2.0,"seed_minutes":30,"seed_action":"remove"}}"#).unwrap();
    assert_eq!(call(&["seeding-limits"])["seed_ratio"], 2.);
    let values = call(&[
        "seeding-limits",
        "--ratio",
        "1.5",
        "--minutes",
        "15",
        "--inactive-minutes",
        "10",
        "--require-all",
        "on",
    ]);
    let profile: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(profile["seeding_limits"], values);
    assert!(profile["torrent"].get("seed_ratio").is_none());
    assert_eq!(profile["torrent"]["seed_action"], "remove");
    let extensions = profile["extensions"].as_object().unwrap();
    assert_eq!(extensions.keys().collect::<Vec<_>>(), ["bittorrent"], "only the default is saved");
    assert_eq!(extensions["bittorrent"]["enabled"], true);
    let bt = call(&["bittorrent"]);
    for key in ["seed_ratio", "seed_minutes", "inactive_minutes", "require_all"] {
        assert_eq!(bt["torrent"][key], values[key]);
    }
    assert!(!cli(dir, 1).args(["seeding-limits", "--ratio", "NaN"]).output().unwrap().status.success());
    assert_eq!(call(&["seeding-limits"]), values);
    call(&["bittorrent", "--seed-minutes", "0"]);
    assert_eq!(call(&["seeding-limits"])["seed_minutes"], 0);
}

#[test]
fn history_edits_require_an_explicit_download_and_keep_files_by_default() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let call = |args: &[&str]| run(dir, 1, args);
    let source = dir.join("field.txt");
    fs::write(&source, "original").unwrap();
    let id = call(&["create", "Field notes"])["id"].as_str().unwrap().to_owned();
    call(&["add", &id, source.to_str().unwrap()]);
    let old = dir.join("old");
    let new = dir.join("new");
    fs::create_dir(&new).unwrap();
    let download = || call(&["download", &id, "1", "-o", old.to_str().unwrap()]);
    download();
    let before = old.join("field.txt");
    let moved = new.join("field.txt");
    for args in [
        vec!["history", "--delete-files"],
        vec!["history", "--clear", "--delete", before.to_str().unwrap()],
        vec!["history", "--delete", source.to_str().unwrap(), "--delete-files"],
        vec!["history", "--move", before.to_str().unwrap()],
    ] {
        assert!(!cli(dir, 1).args(args).output().unwrap().status.success());
    }
    call(&["history", "--move", before.to_str().unwrap(), "--to", new.to_str().unwrap()]);
    assert!(!before.exists());
    assert_eq!(call(&["history"])[0]["path"], moved.to_str().unwrap());
    call(&["history", "--delete", moved.to_str().unwrap()]);
    assert_eq!(fs::read(&moved).unwrap(), b"original");
    download();
    call(&["history", "--delete", before.to_str().unwrap(), "--delete-files"]);
    assert!(!before.exists());
    assert_eq!(fs::read(&source).unwrap(), b"original");
    assert_eq!(call(&["history"]), serde_json::json!([]));
}
