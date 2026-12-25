//! Virtual networks for real `nova-cli` processes. Every host has a network namespace of its own, and bridges in the
//! namespace of the lab join them. The kernel supplies the faults: netem for the links and nftables for firewalls.
use serde_json::{json, Value};
use std::{
    cell::Cell,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::Ipv4Addr,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread::sleep,
    time::{Duration, Instant},
};

pub type Outcome<T> = Result<T, String>;

#[macro_export]
macro_rules! check {
    ($ok:expr, $($why:tt)+) => {{
        let ok: bool = $ok;
        if !ok {
            return Err(format!($($why)+));
        }
    }};
}

pub fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

pub fn field(value: &Value, name: &str) -> Outcome<String> {
    value[name].as_str().map(String::from).ok_or_else(|| format!("no {name} in {value}"))
}

/// Run a shell script in the namespace of the lab.
pub fn sh(script: &str) -> Outcome<String> {
    let out = Command::new("sh").args(["-ec", script]).stdin(Stdio::null()).output().map_err(text)?;
    check!(out.status.success(), "{script}: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Poll until the condition holds, and return the seconds it took.
pub fn wait(what: &str, limit: u64, mut ready: impl FnMut() -> Outcome<bool>) -> Outcome<f64> {
    let begun = Instant::now();
    while !ready()? {
        check!(begun.elapsed().as_secs() < limit, "{what} took over {limit} s");
        sleep(Duration::from_millis(200));
    }
    Ok(round(begun.elapsed().as_secs_f64()))
}

pub fn round(n: f64) -> f64 {
    (n * 100.0).round() / 100.0
}

/// Bytes at the IP layer, as the host itself counted them.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct Traffic {
    pub udp_out: u64,
    pub udp_in: u64,
    pub tcp_out: u64,
    pub tcp_in: u64,
}
impl Traffic {
    pub fn since(self, old: Self) -> Self {
        Self {
            udp_out: self.udp_out - old.udp_out,
            udp_in: self.udp_in - old.udp_in,
            tcp_out: self.tcp_out - old.tcp_out,
            tcp_in: self.tcp_in - old.tcp_in,
        }
    }
    pub fn sent(self) -> u64 {
        self.udp_out + self.tcp_out
    }
    /// Averages per second over hosts.
    pub fn rates(all: &[Self], seconds: f64) -> Value {
        let mean = |f: fn(&Self) -> u64| {
            (all.iter().map(f).sum::<u64>() as f64 / all.len().max(1) as f64 / seconds).round() as u64
        };
        json!({"udp_out": mean(|t| t.udp_out), "udp_in": mean(|t| t.udp_in), "tcp_out": mean(|t| t.tcp_out), "tcp_in": mean(|t| t.tcp_in)})
    }
}

pub struct Lab {
    cli: PathBuf,
    pub root: tempfile::TempDir,
    hosts: Cell<u8>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        // A small disk of a scenario would keep the folder from being removed.
        let _ = sh(&format!("umount -ql {}/* 2>&1 || true", self.root.path().display()));
    }
}

/// An index as its publisher knows it.
#[derive(Clone, Debug)]
pub struct Published {
    /// The ID in the publisher's own profile.
    pub local: String,
    pub index: String,
    pub version: String,
    pub signer: String,
    pub seq: u64,
}

pub struct Host<'a> {
    lab: &'a Lab,
    pub name: String,
    pub ip: Ipv4Addr,
    flags: Vec<String>,
    env: Vec<(String, String)>,
    /// A command in front of the CLI, such as faketime.
    wrap: Vec<String>,
    profile: PathBuf,
}

/// Signal a command and what it started. Faketime runs the CLI as a child of its own.
fn send(child: &Child, signal: i32) {
    // SAFETY: the child leads its process group and has not been waited for, so the ID cannot have been reused.
    unsafe {
        libc::kill(-(child.id() as i32), signal);
    }
}

fn end(child: &mut Child) {
    if matches!(child.try_wait(), Ok(None)) {
        send(child, libc::SIGKILL);
    }
    let _ = child.wait();
}

/// A running `nova-cli serve`, terminated when dropped.
pub struct Node {
    child: Child,
    pub id: String,
    log: Arc<Mutex<String>>,
}
impl Node {
    pub fn signal(&self, signal: i32) {
        send(&self.child, signal)
    }
    /// As when the power fails.
    pub fn crash(mut self) {
        end(&mut self.child)
    }
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
    pub fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }
    /// Leave the node this part of the time to run, as on a slow processor, until the result is dropped.
    pub fn throttle(&self, part: f64) -> impl Drop {
        struct Slow(Arc<std::sync::atomic::AtomicBool>, Option<std::thread::JoinHandle<()>>);
        impl Drop for Slow {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Relaxed);
                let _ = self.1.take().unwrap().join();
            }
        }
        let (stop, pid) = (Arc::new(std::sync::atomic::AtomicBool::new(false)), self.child.id() as i32);
        let stopped = stop.clone();
        let work = std::thread::spawn(move || {
            while !stopped.load(std::sync::atomic::Ordering::Relaxed) {
                for (signal, part) in [(libc::SIGSTOP, 1. - part), (libc::SIGCONT, part)] {
                    unsafe { libc::kill(pid, signal) };
                    sleep(Duration::from_secs_f64(0.01 * part));
                }
            }
        });
        Slow(stop, Some(work))
    }
    /// Memory in use, in bytes.
    pub fn memory(&self) -> u64 {
        let status = fs::read_to_string(format!("/proc/{}/status", self.child.id())).unwrap_or_default();
        let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:")).unwrap_or_default();
        line.trim().trim_end_matches(" kB").parse::<u64>().unwrap_or(0) * 1024
    }
    /// Processor time used so far, in seconds.
    pub fn cpu(&self) -> f64 {
        let stat = fs::read_to_string(format!("/proc/{}/stat", self.child.id())).unwrap_or_default();
        let after = stat.rsplit(") ").next().unwrap_or_default();
        after.split(' ').skip(11).take(2).filter_map(|n| n.parse::<f64>().ok()).sum::<f64>() / 100.0
    }
}
impl Drop for Node {
    fn drop(&mut self) {
        if !self.alive() {
            return;
        }
        self.signal(libc::SIGCONT);
        self.signal(libc::SIGTERM);
        let until = Instant::now() + Duration::from_secs(5);
        while self.alive() {
            if Instant::now() > until {
                return end(&mut self.child);
            }
            sleep(Duration::from_millis(10));
        }
    }
}

/// A CLI command that runs in the background, killed when dropped.
pub struct Job {
    child: Child,
    args: String,
    out: Option<std::thread::JoinHandle<Vec<u8>>>,
    err: Option<std::thread::JoinHandle<Vec<u8>>>,
}
impl Job {
    pub fn done(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }
    pub fn kill(&mut self) {
        end(&mut self.child)
    }
    pub fn finish(mut self, limit: u64) -> Outcome<Value> {
        let until = Instant::now() + Duration::from_secs(limit);
        while !self.done() {
            if Instant::now() >= until {
                self.kill();
                return Err(format!("{} took over {limit} s", self.args));
            }
            sleep(Duration::from_millis(10));
        }
        let status = self.child.wait().map_err(text)?;
        let read = |t: Option<std::thread::JoinHandle<Vec<u8>>>| t.and_then(|t| t.join().ok()).unwrap_or_default();
        let (out, err) = (read(self.out.take()), read(self.err.take()));
        check!(status.success(), "{} failed: {}", self.args, String::from_utf8_lossy(&err).trim());
        serde_json::from_slice(&out).map_err(|e| format!("{}: {e}", self.args))
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        if !self.done() {
            self.kill();
        }
    }
}

const RULES: &str = "table inet lab {
    counter udp_out {}
    counter udp_in {}
    counter tcp_out {}
    counter tcp_in {}
    chain cut {}
    chain out {
        type filter hook output priority 0;
        oifname lo accept
        jump cut
        meta l4proto udp counter name udp_out
        meta l4proto tcp counter name tcp_out
    }
    chain in {
        type filter hook input priority 0;
        iifname lo accept
        jump cut
        meta l4proto udp counter name udp_in
        meta l4proto tcp counter name tcp_in
    }
}";

impl Lab {
    /// The caller has a network and mount namespace of its own.
    pub fn new(cli: &Path) -> Outcome<Self> {
        let cli = cli.canonicalize().map_err(|e| format!("{}: {e}. Build nova-cli first.", cli.display()))?;
        sh("mount -t tmpfs tmpfs /run; ip link set lo up; echo 1 > /proc/sys/net/ipv4/ip_forward")?;
        for (key, _) in std::env::vars_os().filter(|(k, _)| k.to_string_lossy().starts_with("NOVA_")) {
            std::env::remove_var(key);
        }
        let lab = Self { cli, root: tempfile::tempdir().map_err(text)?, hosts: Cell::new(0) };
        lab.network("lan")?;
        Ok(lab)
    }

    /// Add a switch.
    pub fn network(&self, name: &str) -> Outcome<()> {
        // Snooping without a querier forgets group members after some minutes.
        sh(&format!("ip link add {name} type bridge mcast_snooping 0; ip link set {name} up")).map(drop)
    }

    pub fn host(&self) -> Outcome<Host<'_>> {
        self.host_on("lan", [10, 77, 0])
    }

    /// Add a host to a switch. The profile is empty. Virtual cards pass on up to 64 KB as one packet, which would be
    /// lost or queued as a whole, so this is turned off.
    pub fn host_on(&self, network: &str, subnet: [u8; 3]) -> Outcome<Host<'_>> {
        let n = self.hosts.get() + 1;
        self.hosts.set(n);
        let name = format!("h{n}");
        let ip = Ipv4Addr::new(subnet[0], subnet[1], subnet[2], n);
        let profile = self.root.path().join(&name);
        fs::create_dir_all(&profile).map_err(text)?;
        sh(&format!(
            "ip netns add {name}
            ip link add v{n} type veth peer name eth0 netns {name}
            ip link set v{n} master {network} up
            ip -n {name} link set lo up
            ip -n {name} addr add {ip}/24 broadcast + dev eth0
            ip -n {name} link set eth0 up
            ip netns exec {name} ethtool -K eth0 tso off gso off gro off
            ethtool -K v{n} tso off gso off gro off
            ip netns exec {name} nft '{RULES}'"
        ))?;
        let flags = vec!["--no-internet".into()];
        let env = vec![("NOVA_KEYSTORE".into(), "0".into())];
        Ok(Host { lab: self, name, ip, flags, env, wrap: vec![], profile })
    }

    pub fn hosts(&self, count: usize) -> Outcome<Vec<Host<'_>>> {
        (0..count).map(|_| self.host()).collect()
    }

    /// A file outside every profile.
    pub fn contents(&self, name: &str, bytes: usize, contents: Contents) -> Outcome<PathBuf> {
        let path = self.payload(name, bytes)?;
        if contents == Contents::Random {
            return Ok(path);
        }
        let mut rng = crate::rng::Rng::new(bytes as u64);
        let word = |rng: &mut crate::rng::Rng| -> Vec<u8> {
            (0..2 + rng.below(9)).map(|_| b'a' + rng.below(26) as u8).chain(*b" ").collect()
        };
        let words: Vec<_> = (0..4000).map(|_| word(&mut rng)).collect();
        let mut data = fs::read(&path).map_err(text)?;
        for part in data.chunks_mut(1 << 20).step_by(if contents == Contents::Mixed { 2 } else { 1 }) {
            let mut at = 0;
            while at < part.len() {
                // Some words are far more common than others.
                let pick = (4000f64.powf(rng.unit()) as usize).min(words.len()) - 1;
                let n = words[pick].len().min(part.len() - at);
                part[at..at + n].copy_from_slice(&words[pick][..n]);
                at += n;
            }
        }
        fs::write(&path, data).map_err(text)?;
        Ok(path)
    }

    /// A file of random bytes outside every profile.
    pub fn payload(&self, name: &str, bytes: usize) -> Outcome<PathBuf> {
        let path = self.root.path().join("source").join(name);
        fs::create_dir_all(path.parent().unwrap()).map_err(text)?;
        let mut rng = crate::rng::Rng::new(bytes as u64 ^ name.bytes().fold(7, |h, b| h * 31 + u64::from(b)));
        let mut out = std::io::BufWriter::new(fs::File::create(&path).map_err(text)?);
        let mut left = bytes;
        while left > 0 {
            let word = rng.next_u64().to_le_bytes();
            let n = left.min(8);
            out.write_all(&word[..n]).map_err(text)?;
            left -= n;
        }
        out.flush().map_err(text)?;
        Ok(path)
    }
}

/// What a file consists of.
#[derive(Clone, Copy, PartialEq)]
pub enum Contents {
    /// Shrinks to about a third.
    Words,
    /// Every other MiB is random.
    Mixed,
    Random,
}

pub fn same(a: &Path, b: &Path) -> Outcome<bool> {
    Ok(fs::read(a).map_err(|e| format!("{}: {e}", a.display()))? == fs::read(b).map_err(text)?)
}

impl<'a> Host<'a> {
    /// Replace the flags that precede every command. A host starts with `--no-internet`.
    pub fn flags(mut self, flags: &[&str]) -> Self {
        self.flags = flags.iter().map(|f| f.to_string()).collect();
        self
    }
    pub fn env(mut self, key: &str, value: &str) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }
    pub fn wrap(mut self, command: &[&str]) -> Self {
        self.wrap = command.iter().map(|c| c.to_string()).collect();
        self
    }
    pub fn profile(&self) -> &Path {
        &self.profile
    }
    pub fn set_profile(&mut self, path: &Path) {
        self.profile = path.to_owned();
    }
    pub fn port(&self) -> String {
        format!("v{}", &self.name[1..])
    }

    /// Run a shell script in the host's network.
    pub fn sh(&self, script: &str) -> Outcome<String> {
        sh(&format!("ip netns exec {} sh -ec '{}'", self.name, script.replace('\'', "'\\''")))
    }

    /// Shape both directions of the link, as described by netem.
    pub fn shape(&self, netem: &str) -> Outcome<()> {
        sh(&format!(
            "tc -n {} qdisc replace dev eth0 root netem {netem}
            tc qdisc replace dev {} root netem {netem}",
            self.name,
            self.port()
        ))
        .map(drop)
    }

    /// Drop matching packets in both directions, without telling anyone.
    pub fn block(&self, rule: &str) -> Outcome<()> {
        sh(&format!("ip netns exec {} nft add rule inet lab cut {rule} drop", self.name)).map(drop)
    }
    pub fn unblock(&self) -> Outcome<()> {
        sh(&format!("ip netns exec {} nft flush chain inet lab cut", self.name)).map(drop)
    }
    /// Plug the host into another switch.
    pub fn plug(&self, network: &str) -> Outcome<()> {
        sh(&format!("ip link set {} master {network}", self.port())).map(drop)
    }
    pub fn readdress(&mut self, ip: Ipv4Addr) -> Outcome<()> {
        sh(&format!(
            "ip -n {0} addr flush dev eth0; ip -n {0} addr add {ip}/24 broadcast + dev eth0; ip -n {0} neigh flush all",
            self.name
        ))?;
        self.ip = ip;
        Ok(())
    }

    pub fn traffic(&self) -> Outcome<Traffic> {
        let list: Value =
            serde_json::from_str(&sh(&format!("ip netns exec {} nft -j list counters table inet lab", self.name))?)
                .map_err(text)?;
        let mut t = Traffic::default();
        for c in list["nftables"].as_array().into_iter().flatten().filter_map(|c| c.get("counter")) {
            let bytes = c["bytes"].as_u64().unwrap_or(0);
            match c["name"].as_str().unwrap_or_default() {
                "udp_out" => t.udp_out = bytes,
                "udp_in" => t.udp_in = bytes,
                "tcp_out" => t.tcp_out = bytes,
                "tcp_in" => t.tcp_in = bytes,
                _ => (),
            }
        }
        Ok(t)
    }

    /// Run code on a thread whose sockets belong to this host.
    pub fn inside<T: Send + 'static>(
        &self,
        run: impl FnOnce() -> T + Send + 'static,
    ) -> Outcome<std::thread::JoinHandle<T>> {
        use std::os::fd::AsRawFd;
        let space = fs::File::open(format!("/run/netns/{}", self.name)).map_err(text)?;
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            // SAFETY: the descriptor is open, and only this thread changes its namespace.
            let ok = unsafe { libc::setns(space.as_raw_fd(), libc::CLONE_NEWNET) } == 0;
            tx.send(ok).unwrap();
            run()
        });
        check!(rx.recv().map_err(text)?, "could not enter {}", self.name);
        Ok(thread)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new("ip");
        c.args(["netns", "exec", &self.name]).args(&self.wrap).arg(&self.lab.cli).arg("--data-dir").arg(&self.profile);
        c.args(&self.flags).args(args).envs(self.env.iter().cloned()).stdin(Stdio::null());
        c
    }

    pub fn start(&self, args: &[&str]) -> Outcome<Job> {
        self.start_with(args, None)
    }
    /// Run any other program in the host's network.
    pub fn spawn(&self, args: &[&str]) -> Outcome<Job> {
        let mut c = Command::new("ip");
        c.args(["netns", "exec", &self.name]).args(args).stdin(Stdio::null());
        self.capture(c, args, None)
    }
    fn start_with(&self, args: &[&str], input: Option<&str>) -> Outcome<Job> {
        self.capture(self.command(args), args, input)
    }
    fn capture(&self, mut command: Command, args: &[&str], input: Option<&str>) -> Outcome<Job> {
        if input.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = command.stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0).spawn().map_err(text)?;
        if let Some(input) = input {
            child.stdin.take().unwrap().write_all(input.as_bytes()).map_err(text)?;
        }
        let read = |mut from: Box<dyn Read + Send>| {
            std::thread::spawn(move || {
                let mut bytes = vec![];
                let _ = from.read_to_end(&mut bytes);
                bytes
            })
        };
        let out = Some(read(Box::new(child.stdout.take().unwrap())));
        let err = Some(read(Box::new(child.stderr.take().unwrap())));
        Ok(Job { child, args: format!("{} {}", self.name, args.join(" ")), out, err })
    }

    pub fn run(&self, args: &[&str]) -> Outcome<Value> {
        self.start(args)?.finish(60)
    }
    pub fn run_for(&self, args: &[&str], limit: u64) -> Outcome<Value> {
        self.start(args)?.finish(limit)
    }
    pub fn feed(&self, args: &[&str], input: &str) -> Outcome<Value> {
        self.start_with(args, Some(input))?.finish(60)
    }
    /// The message of a command that must fail.
    pub fn refused(&self, args: &[&str]) -> Outcome<String> {
        match self.run(args) {
            Err(e) => Ok(e),
            Ok(v) => Err(format!("{} {args:?} should have failed: {v}", self.name)),
        }
    }

    pub fn serve(&self) -> Outcome<Node> {
        self.serve_with(&[])
    }
    pub fn serve_with(&self, args: &[&str]) -> Outcome<Node> {
        let mut child = self
            .command(&[args, &["serve"]].concat())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(text)?;
        let log = Arc::<Mutex<String>>::default();
        let (seen, stderr) = (log.clone(), child.stderr.take().unwrap());
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let mut log = seen.lock().unwrap();
                log.push_str(&line);
                log.push('\n');
            }
        });
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut line).map_err(text)?;
        let mut node = Node { child, id: String::new(), log };
        let ready: Value = serde_json::from_str(&line)
            .map_err(|e| format!("{} did not start: {e}. {}", self.name, node.log().trim()))?;
        node.id = field(&ready, "peer_id")?;
        Ok(node)
    }

    /// Publish files from a new index.
    pub fn publish(&self, name: &str, files: &[&Path]) -> Outcome<Published> {
        self.publish_with(name, files, &[])
    }
    pub fn publish_with(&self, name: &str, files: &[&Path], create: &[&str]) -> Outcome<Published> {
        if !self.profile.join("keys").join("owner.json").exists() {
            self.run(&["keygen", "owner", "--unprotected"])?;
        }
        let local = field(&self.run(&[&["create", name], create].concat())?, "id")?;
        if !files.is_empty() {
            let paths: Vec<_> = files.iter().map(|p| p.to_string_lossy().into_owned()).collect();
            let paths: Vec<_> = paths.iter().map(String::as_str).collect();
            self.run_for(&[&["add", local.as_str()], &paths[..]].concat(), 300)?;
        }
        self.sign(&local)
    }
    /// Publish the next version of an index.
    pub fn sign(&self, local: &str) -> Outcome<Published> {
        let v = self.run_for(&["publish", local, "owner"], 300)?;
        Ok(Published {
            local: local.into(),
            index: field(&v, "index_id")?,
            version: field(&v, "id")?,
            signer: field(&v, "signer")?,
            seq: v["seq"].as_u64().ok_or("no seq")?,
        })
    }
    /// Add a small file and publish.
    pub fn update(&self, index: &Published) -> Outcome<Published> {
        let path = self.lab.payload(&format!("{}-update-{}.txt", self.name, index.seq + 1), 100)?;
        self.run(&["add", &index.local, &path.to_string_lossy()])?;
        self.sign(&index.local)
    }

    pub fn follow(&self, index: &Published) -> Outcome<Value> {
        self.run(&["follow", &index.index, "--trust", &index.signer])
    }
    /// The version this host has of an index that it follows.
    pub fn seq(&self, index: &str) -> Outcome<Option<u64>> {
        let all = self.run(&["indexes"])?;
        let found = all["followed"].as_array().into_iter().flatten().find(|k| k["index_id"] == index);
        Ok(found.and_then(|k| k["seq"].as_u64()))
    }
    pub fn peers(&self, seconds: u64) -> Outcome<Vec<String>> {
        let found = self.run(&["--wait", &seconds.to_string(), "peers"])?;
        found["peers"].as_array().ok_or("no peers")?.iter().map(|p| field(p, "id")).collect()
    }
    pub fn output(&self) -> PathBuf {
        self.lab.root.path().join(format!("{}-out", self.name))
    }
    pub fn start_download(&self, index: &str, file: u64) -> Outcome<Job> {
        self.start(&["download", index, &file.to_string(), "--output", &self.output().to_string_lossy()])
    }
    /// Download an entry and compare it with its source.
    pub fn download(&self, index: &str, file: u64, source: &Path, limit: u64) -> Outcome<f64> {
        let begun = Instant::now();
        self.compare(self.start_download(index, file)?, source, limit)?;
        Ok(round(begun.elapsed().as_secs_f64()))
    }
    pub fn compare(&self, job: Job, source: &Path, limit: u64) -> Outcome<()> {
        let done = job.finish(limit)?;
        let path = PathBuf::from(done["paths"][0].as_str().ok_or_else(|| format!("no path in {done}"))?);
        check!(same(&path, source)?, "{} differs from its source", path.display());
        fs::remove_file(path).map_err(text)
    }
    /// Remove what this host stored of a file, so that it has to be downloaded again.
    pub fn evict(&self, bytes: u64) -> Outcome<()> {
        for entry in fs::read_dir(self.profile.join("files")).map_err(text)?.flatten() {
            if entry.metadata().is_ok_and(|m| m.len() == bytes) {
                fs::remove_file(entry.path()).map_err(text)?;
            }
        }
        Ok(())
    }
}

/// Wait until all hosts have a version, and return the seconds it took the first and the last.
pub fn converge(hosts: &[&Host], index: &str, seq: u64, limit: u64) -> Outcome<(f64, f64)> {
    let begun = Instant::now();
    let mut left: Vec<_> = hosts.to_vec();
    let mut first = None;
    while !left.is_empty() {
        let mut behind = vec![];
        for host in left {
            if host.seq(index)? != Some(seq) {
                behind.push(host);
            }
        }
        left = behind;
        if left.len() < hosts.len() && first.is_none() {
            first = Some(begun.elapsed().as_secs_f64());
        }
        let names: Vec<_> = left.iter().map(|h| h.name.as_str()).collect();
        check!(left.is_empty() || begun.elapsed().as_secs() < limit, "{names:?} lack version {seq} after {limit} s");
        sleep(Duration::from_millis(100));
    }
    Ok((round(first.unwrap_or_default()), round(begun.elapsed().as_secs_f64())))
}
