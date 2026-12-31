//! Run the real client and server with disposable credentials and loopback discovery.
use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader},
    net::UdpSocket,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

fn cli(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nova"));
    cmd.env("NOVA_KEYSTORE", "0")
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/dev/null")
        .env("NOVA_DATA_DIR", dir)
        .stdin(Stdio::null());
    cmd
}

fn run(cmd: &mut Command) -> Value {
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{cmd:?}: {}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
impl Server {
    fn start(cmd: &mut Command) -> Self {
        let mut server = Self(cmd.arg("serve").stdout(Stdio::piped()).spawn().unwrap());
        let mut msg = String::new();
        BufReader::new(server.0.stdout.as_mut().unwrap()).read_line(&mut msg).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&msg).unwrap()["ready"], true);
        server
    }
    fn wait(mut self) {
        eventually(|| self.0.try_wait().unwrap().is_some_and(|s| s.success()));
    }
}
fn eventually(mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < Duration::from_secs(25), "timed out");
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn private_service_recovers_jobs_and_identity() {
    #[cfg(unix)]
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    #[cfg(windows)]
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let profile = root.join("reader");
    let owner = root.join("writer");
    let key = root.join("master");
    run(cli(&profile).arg("init-service-key").arg(&key));
    assert!(!cli(&profile).arg("init-service-key").arg(&key).output().unwrap().status.success());
    let admin = || {
        let mut cmd = cli(&owner);
        cmd.arg("--master-key-file").arg(&key);
        cmd
    };
    let public = run(admin().args(["keygen", "test"]))["public_key"].as_str().unwrap().to_owned();
    let local = run(admin().args(["create", "Test"]))["id"].as_str().unwrap().to_owned();
    let input = root.join("fixture.txt");
    fs::write(&input, b"durable queue").unwrap();
    run(admin().args(["add", &local]).arg(&input));
    let version = run(admin().args(["publish", &local, "test"]))["id"].as_str().unwrap().to_owned();
    let addr = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let publish =
        || Server::start(admin().args(["--no-internet", "--no-lan", "--seed-port", &addr.port().to_string()]));
    let provider = publish();
    let start = || {
        Server::start(cli(&profile).arg("--master-key-file").arg(&key).args([
            "--no-internet",
            "--no-lan",
            "--bootstrap",
            &addr.to_string(),
        ]))
    };
    let server = start();
    let remote = |args: &[&str]| run(cli(&profile).arg("--remote").args(args));
    let health = remote(&["health"]);
    assert_eq!(health["pid"], server.0.id());
    assert_eq!(health["ready"], true);
    assert!(health["workers"].as_object().unwrap().values().all(|v| v == true));
    assert_eq!(fs::read(profile.join("peer.key")).unwrap()[..4], *b"NVK1");
    assert!(!cli(&profile).arg("indexes").output().unwrap().status.success());
    assert!(!cli(&profile).args(["--remote", "keys"]).output().unwrap().status.success());
    assert!(!cli(&profile).arg("--master-key-file").arg(&key).arg("serve").output().unwrap().status.success());
    assert_eq!(remote(&["compression", "off"])["compression"], false);
    eventually(|| !remote(&["peers"])["peers"].as_array().unwrap().is_empty());
    remote(&["follow", &version, "--trust", &public]);
    run(cli(&owner).arg("stop"));
    provider.wait();
    let id = remote(&["download", &version, "1", "--paused"])["queued"].to_string();
    assert_eq!(remote(&["queue"])["jobs"][0]["paused"], true);
    remote(&["download", &version, "1"]);
    eventually(|| remote(&["queue"])["jobs"].as_array().unwrap().iter().any(|j| j["active"] == true));
    drop(server); // Abrupt stop. An old socket and queue are still on disk.
    let other = root.join("wrong");
    run(cli(&profile).arg("init-service-key").arg(&other));
    assert!(!cli(&profile).arg("--master-key-file").arg(other).arg("serve").output().unwrap().status.success());
    let provider = publish();
    let server = start();
    assert_eq!(remote(&["health"])["peer_id"], health["peer_id"]);
    eventually(|| remote(&["queue"])["jobs"].as_array().unwrap().len() == 1);
    assert_eq!(fs::read(profile.join("downloads/fixture.txt")).unwrap(), b"durable queue");
    assert_eq!(remote(&["queue"])["jobs"][0]["paused"], true);
    remote(&["queue", "cancel", &id]);
    let dest = root.join("alternative");
    let second = remote(&["download", &version, "1", "--paused", "-o", dest.to_str().unwrap()])["queued"].to_string();
    remote(&["queue", "pause", &second]);
    remote(&["queue", "resume", &second]);
    eventually(|| remote(&["queue"])["jobs"].as_array().unwrap().is_empty());
    assert_eq!(fs::read(dest.join("fixture.txt")).unwrap(), b"durable queue");
    remote(&["stop"]);
    server.wait();
    assert!(!cli(&profile).arg("health").output().unwrap().status.success());
    run(cli(&owner).arg("stop"));
    provider.wait();
}

#[cfg(unix)]
#[test]
fn service_rejects_readable_key_and_exits_on_sigterm() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let profile = tmp.path().join("profile");
    let key = tmp.path().join("credential");
    run(cli(&profile).arg("init-service-key").arg(&key));
    let serve = || {
        let mut cmd = cli(&profile);
        cmd.arg("--master-key-file").arg(&key).args(["--no-lan", "--no-internet", "--bootstrap", "127.0.0.1:43897"]);
        cmd
    };
    fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!serve().arg("keys").output().unwrap().status.success());
    assert!(!profile.exists());
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    let server = Server::start(&mut serve());
    assert!(Command::new("kill").args(["-TERM", &server.0.id().to_string()]).status().unwrap().success());
    server.wait();
    assert!(!profile.join("control/socket").exists());
    fs::write(profile.join("peer.key"), b"invalid").unwrap();
    let bad = serve().arg("serve").output().unwrap();
    assert!(!bad.status.success());
    assert_eq!(fs::read(profile.join("peer.key")).unwrap(), b"invalid");
}
