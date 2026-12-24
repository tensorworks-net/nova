//! Experiments with real CLI processes on private loopback or network namespaces.
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

type Outcome<T> = Result<T, String>;

macro_rules! ensure {
    ($ok:expr, $($why:tt)+) => { if !$ok { return Err(format!($($why)+)); } };
}
fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// A CLI binary and a directory of profiles.
pub struct Lab {
    cli: PathBuf,
    root: tempfile::TempDir,
}

/// A running node, terminated when dropped.
pub struct Node {
    child: Child,
    pub id: String,
}
impl Drop for Node {
    fn drop(&mut self) {
        #[cfg(unix)]
        // SAFETY: the child has not been waited for, so its process ID cannot have been reused.
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGTERM);
        }
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Lab {
    pub fn new(cli: &Path) -> Outcome<Self> {
        let cli = cli.canonicalize().map_err(|e| format!("{}: {e}. Build nova-cli first.", cli.display()))?;
        Ok(Self { cli, root: tempfile::tempdir().map_err(text)? })
    }

    fn command(&self, namespace: Option<&str>, profile: &str, args: &[&str]) -> Command {
        let mut command = match namespace {
            Some(name) => {
                let mut c = Command::new("ip");
                c.args(["netns", "exec", name]).arg(&self.cli);
                c
            }
            None => Command::new(&self.cli),
        };
        for (key, _) in std::env::vars_os().filter(|(k, _)| k.to_string_lossy().starts_with("NOVA_")) {
            command.env_remove(key);
        }
        command.args([OsStr::new("--data-dir"), self.root.path().join(profile).as_os_str(), OsStr::new("--no-lan")]);
        command.args(args).stdin(Stdio::null());
        command
    }

    fn call(&self, namespace: Option<&str>, profile: &str, args: &[&str], limit: u64) -> Outcome<Value> {
        let mut child = self
            .command(namespace, profile, args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(text)?;
        let read = |mut from: Box<dyn Read + Send>| {
            std::thread::spawn(move || {
                let mut bytes = vec![];
                let _ = from.read_to_end(&mut bytes);
                bytes
            })
        };
        let out = read(Box::new(child.stdout.take().unwrap()));
        let err = read(Box::new(child.stderr.take().unwrap()));
        let until = Instant::now() + Duration::from_secs(limit);
        let status = loop {
            if let Some(status) = child.try_wait().map_err(text)? {
                break status;
            }
            if Instant::now() >= until {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{args:?} took over {limit} s"));
            }
            sleep(Duration::from_millis(10));
        };
        let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
        ensure!(status.success(), "{args:?} failed: {}", String::from_utf8_lossy(&err));
        serde_json::from_slice(&out).map_err(|e| format!("{args:?}: {e}"))
    }

    fn run(&self, profile: &str, args: &[&str]) -> Outcome<Value> {
        self.call(None, profile, args, 30)
    }

    fn serve(&self, namespace: Option<&str>, profile: &str, args: &[&str]) -> Outcome<Node> {
        let args = [args, &["serve"]].concat();
        let child = self.command(namespace, profile, &args).stdout(Stdio::piped()).spawn().map_err(text)?;
        let mut node = Node { child, id: String::new() };
        let mut line = String::new();
        BufReader::new(node.child.stdout.as_mut().unwrap()).read_line(&mut line).map_err(text)?;
        let ready: Value = serde_json::from_str(&line).map_err(|e| format!("{profile} did not start: {e}"))?;
        node.id = field(&ready, "peer_id")?;
        Ok(node)
    }

    /// Publish one file from a new index and return the version.
    fn publish(&self, profile: &str, name: &str, payload: &[u8]) -> Outcome<Value> {
        self.publish_from(profile, name, &mut &*payload)
    }
    fn publish_from(&self, profile: &str, name: &str, payload: &mut dyn Read) -> Outcome<Value> {
        let source = self.root.path().join("payload.bin");
        std::io::copy(payload, &mut fs::File::create(&source).map_err(text)?).map_err(text)?;
        self.run(profile, &["keygen", "owner", "--unprotected"])?;
        let index = field(&self.run(profile, &["create", name])?, "id")?;
        self.call(None, profile, &["add", &index, &source.to_string_lossy()], 300)?;
        self.call(None, profile, &["publish", &index, "owner"], 300)
    }
}

fn field(value: &Value, name: &str) -> Outcome<String> {
    value[name].as_str().map(String::from).ok_or_else(|| format!("no {name} in {value}"))
}
fn restored(result: &Value, payload: &[u8]) -> Outcome<()> {
    let path = result["paths"][0].as_str().ok_or_else(|| format!("no download path in {result}"))?;
    ensure!(fs::read(path).map_err(text)? == payload, "{path} differs from the source");
    Ok(())
}
fn peer_ids(result: &Value) -> Outcome<Vec<String>> {
    result["peers"].as_array().ok_or("no peers")?.iter().map(|p| field(p, "id")).collect()
}

/// Three members of a preservation group lose the publisher, then each other.
pub fn groups(cli: &Path, mut emit: impl FnMut(Value)) -> Outcome<()> {
    let lab = Lab::new(cli)?;
    let payload: Vec<u8> = (0..9u8).flat_map(|i| vec![i; 1 << 20]).collect();
    let version = lab.publish("0", "Group", &payload)?;
    let (id, signer) = (field(&version, "id")?, field(&version, "signer")?);
    let port = |i: usize| (49_000 + i).to_string();
    let publisher = lab.serve(None, "0", &["--seed-port", &port(0)])?;
    let names = ["1", "2", "3"];
    let roster = names
        .iter()
        .map(|name| field(&lab.run(name, &["peer-id"])?, "peer_id"))
        .collect::<Outcome<Vec<_>>>()?
        .join(",");
    for name in names {
        let domain = format!("rack-{name}");
        #[rustfmt::skip]
        let s = lab.run(name, &["--bootstrap", "127.0.0.1:49000", "--wait", "2", "replicate", &id, "--trust", &signer, "--full",
            "--group", "internal", "--domain", &domain, "--member", &roster, "--target", "2"])?;
        ensure!(s["chunks_held"] == 9 && s["group"]["members"] == 1, "unexpected first pass: {s}");
    }
    drop(publisher);
    let mut nodes = vec![];
    for i in 1..=3 {
        let others: Vec<String> = (1..=3).filter(|o| *o != i).map(|o| format!("127.0.0.1:{}", port(o))).collect();
        let own = port(i);
        let mut args = vec!["--seed-port", &own];
        others.iter().for_each(|o| args.extend(["--bootstrap", o]));
        nodes.push(lab.serve(None, names[i - 1], &args)?);
    }
    let mut settle = |members: &[&str], expected: u64| -> Outcome<()> {
        let until = Instant::now() + Duration::from_secs(110);
        loop {
            let states = members
                .iter()
                .map(|name| Ok(lab.run(name, &["replication", "status"])?["datasets"][0].clone()))
                .collect::<Outcome<Vec<_>>>()?;
            let ready = states.iter().all(|s| {
                s["checked_at"].as_u64().is_some_and(|t| t > 0)
                    && s["group"]["members"] == members.len()
                    && s["metadata_held"] == 1
                    && s["failed"] == 0
            });
            let held: Vec<_> = states.iter().map(|s| s["chunks_held"].as_u64().unwrap_or(0)).collect();
            if ready && held.iter().sum::<u64>() == expected {
                let domains: Vec<_> = states.iter().map(|s| s["group"]["domains"].clone()).collect();
                emit(json!({"members": members.len(), "chunks": held, "domains": domains}));
                return Ok(());
            }
            ensure!(Instant::now() < until, "group did not settle: {states:?}");
            sleep(Duration::from_secs(1));
        }
    };
    settle(&names, 18)?;
    drop(nodes.remove(0));
    settle(&names[1..], 18)?;
    drop(nodes.remove(0));
    let last = ["--bootstrap", "127.0.0.1:49003"];
    lab.run("4", &[&last[..], &["fetch", &id, "--light", "--trust", &signer]].concat())?;
    let target = lab.root.path().join("restored");
    let index = field(&version, "index_id")?;
    let result =
        lab.run("4", &[&last[..], &["download", &index, "1", "--output", &target.to_string_lossy()]].concat())?;
    restored(&result, &payload)?;
    emit(json!({"restored_bytes": payload.len(), "survivors": nodes.len(), "publisher": false}));
    Ok(())
}

/// Sizes of the repair experiment.
#[derive(clap::Args, Clone, Debug)]
pub struct Repair {
    #[arg(long, default_value_t = 4)]
    pub members: usize,
    #[arg(long, default_value_t = 3)]
    pub target: usize,
    /// Megabytes in the index, one part each.
    #[arg(long, default_value_t = 2000)]
    pub megabytes: usize,
    /// The first member announces its departure and goes when it is told it may, instead of failing.
    #[arg(long)]
    pub leave: bool,
    /// Announced once the group has settled and before anything fails, to slow the disk from outside.
    #[arg(long)]
    pub ready_file: Option<PathBuf>,
}

struct Noise<'a> {
    rng: &'a mut crate::rng::Rng,
    /// Words of eight bytes
    left: usize,
}
impl Read for Noise<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = (buffer.len() / 8).min(self.left);
        buffer.as_chunks_mut().0.iter_mut().take(count).for_each(|b| *b = self.rng.next_u64().to_le_bytes());
        self.left -= count;
        Ok(count * 8)
    }
}

/// How long a group that is busy verifying takes to replace the copies of a member that goes.
pub fn repair(cli: &Path, options: Repair, mut emit: impl FnMut(Value)) -> Outcome<()> {
    let Repair { members, target, megabytes, leave, ready_file } = options;
    let lab = Lab::new(cli)?;
    let mut rng = crate::rng::Rng::new(9);
    let mut noise = Noise { rng: &mut rng, left: megabytes << 17 };
    let version = lab.publish_from("0", "Repair", &mut BufReader::new(&mut noise))?;
    let (id, signer, index) = (field(&version, "id")?, field(&version, "signer")?, field(&version, "index_id")?);
    let port = |i: usize| (49_000 + i).to_string();
    let publisher = lab.serve(None, "0", &["--seed-port", &port(0)])?;
    let names: Vec<String> = (1..=members).map(|i| i.to_string()).collect();
    let ids = names.iter().map(|n| field(&lab.run(n, &["peer-id"])?, "peer_id")).collect::<Outcome<Vec<_>>>()?;
    let (roster, target) = (ids.join(","), target.to_string());
    std::thread::scope(|s| {
        let joins: Vec<_> = names
            .iter()
            .map(|name| {
                let (lab, id, signer, roster, target) = (&lab, &id, &signer, &roster, &target);
                s.spawn(move || {
                    let domain = format!("rack-{name}");
                    #[rustfmt::skip]
                    let args = ["--bootstrap", "127.0.0.1:49000", "--wait", "2", "replicate", id, "--trust", signer, "--full",
                        "--group", "internal", "--domain", &domain, "--member", roster, "--target", target];
                    lab.call(None, name, &args, 600)
                })
            })
            .collect();
        joins.into_iter().try_for_each(|j| j.join().map_err(|_| "a member panicked")?.map(drop))
    })?;
    drop(publisher);
    let mut nodes = vec![];
    for i in 1..=members {
        let own = port(i);
        let others: Vec<String> = (1..=members).filter(|o| *o != i).map(|o| format!("127.0.0.1:{}", port(o))).collect();
        let mut args = vec!["--seed-port", &own];
        others.iter().for_each(|o| args.extend(["--bootstrap", o]));
        nodes.push(lab.serve(None, &names[i - 1], &args)?);
    }
    // Complete parts on disk by how many of the given members have them
    let pool = |name: &str| lab.root.path().join(name).join("replicas").join(&index);
    let copies = |from: usize| -> Vec<usize> {
        let mut parts = std::collections::BTreeMap::new();
        for (i, name) in names.iter().enumerate() {
            for entry in fs::read_dir(pool(name)).into_iter().flatten().flatten() {
                let key = entry.file_name().to_string_lossy().into_owned();
                if key.starts_with('r') && entry.metadata().is_ok_and(|m| m.len() > 1 << 20) {
                    *parts.entry(key).or_insert(0) += usize::from(i >= from);
                }
            }
        }
        parts.into_values().collect()
    };
    let target: usize = target.parse().map_err(text)?;
    let wait = |what: &str, limit: u64, done: &mut dyn FnMut() -> Outcome<bool>| -> Outcome<f64> {
        let begun = Instant::now();
        while !done()? {
            ensure!(begun.elapsed().as_secs() < limit, "{what} took over {limit} s");
            sleep(Duration::from_millis(500));
        }
        Ok(begun.elapsed().as_secs_f64())
    };
    let settled = wait("settling", 1500, &mut || {
        let c = copies(0);
        Ok(c.len() == megabytes && c.iter().all(|n| *n == target))
    })?;
    emit(json!({"settled_seconds": settled, "parts": megabytes, "members": members, "target": target}));
    if let Some(file) = ready_file {
        fs::write(file, []).map_err(text)?;
        sleep(Duration::from_secs(5));
    }
    // A full recheck is due at once, as it nearly always is where one takes hours.
    for name in &names {
        let path = pool(name).join("policy.json");
        let mut status: Value = serde_json::from_slice(&fs::read(&path).map_err(text)?).map_err(text)?;
        status["checked_at"] = json!(1);
        fs::write(path, status.to_string()).map_err(text)?;
    }
    sleep(Duration::from_secs(20));
    let begun = Instant::now();
    let mut fewest = usize::MAX;
    if leave {
        lab.run(&names[0], &["replication", "leave", &index])?;
        wait("leaving", 1500, &mut || {
            fewest = fewest.min(copies(0).into_iter().min().unwrap_or(0));
            let s = lab.run(&names[0], &["replication", "status"])?["datasets"][0].clone();
            let g = &s["group"];
            Ok(g["leaving"] == true
                && g["retained_chunks"] == 0
                && s["checked_at"].as_u64() > Some(1)
                && s["failed"] == 0)
        })?;
        emit(json!({"left_seconds": begun.elapsed().as_secs_f64(), "fewest_copies": fewest}));
    }
    drop(nodes.remove(0));
    let mut half = None;
    wait("repair", 1500, &mut || {
        let c = copies(1);
        let missing: usize =
            c.iter().map(|n| target.saturating_sub(*n)).sum::<usize>() + (megabytes - c.len()) * target;
        let most = megabytes * target / members / 2;
        if half.is_none() && missing <= most {
            half = Some(begun.elapsed().as_secs_f64());
        }
        fewest = fewest.min(c.into_iter().min().unwrap_or(0));
        Ok(missing == 0)
    })?;
    emit(
        json!({"leave": leave, "half_seconds": half, "repaired_seconds": begun.elapsed().as_secs_f64(), "fewest_copies": fewest}),
    );
    Ok(())
}

/// How many of 24 members a reader learns from one seed as it waits longer.
pub fn seed_sample(cli: &Path, mut emit: impl FnMut(Value)) -> Outcome<()> {
    let lab = Lab::new(cli)?;
    let flags = ["--bootstrap", "127.0.0.1:48001"];
    let seed = lab.serve(None, "seed", &["--seed-port", "48001"])?;
    let nodes = (0..24).map(|i| lab.serve(None, &i.to_string(), &flags)).collect::<Outcome<Vec<_>>>()?;
    let members: BTreeSet<_> = nodes.iter().map(|n| n.id.clone()).collect();
    ensure!(members.len() == 24, "duplicate peer IDs");
    sleep(Duration::from_secs(3));
    for wait in [1u64, 3, 9, 21] {
        let seconds = wait.to_string();
        let args = [&flags[..], &["--wait", &seconds, "peers"]].concat();
        let ids = peer_ids(&lab.call(None, "reader", &args, wait + 15)?)?;
        let mut seen: BTreeSet<_> = ids.iter().cloned().collect();
        ensure!(seen.len() == ids.len() && seen.remove(&seed.id), "bad peer list: {ids:?}");
        ensure!(!seen.is_empty() && seen.is_subset(&members), "unknown peers: {seen:?}");
        emit(
            json!({"case": "sample", "wait_seconds": wait, "members": members.len(), "observed": seen.len(), "lan": false}),
        );
    }
    Ok(())
}

/// Two routed subnets with one seed between them. `routed.sh` creates the namespaces.
pub fn routed(cli: &Path, mut emit: impl FnMut(Value)) -> Outcome<()> {
    let lab = Lab::new(cli)?;
    let (a, b) = (["--bootstrap", "192.0.2.1:48001"], ["--bootstrap", "198.51.100.1:48001"]);
    let (near, far) = (Some("publisher"), Some("reader"));
    let payload: Vec<u8> = (0..=255u8).cycle().take(1 << 21).collect();
    let version = lab.publish("publisher", "Routed", &payload)?;
    let (id, signer, index) = (field(&version, "id")?, field(&version, "signer")?, field(&version, "index_id")?);
    let intro = lab.serve(None, "seed", &["--seed-port", "48001"])?;
    let owner = lab.serve(near, "publisher", &a)?;
    let fetch = |profile: &str, folder: &str| -> Outcome<()> {
        let done = lab.call(far, profile, &[&b[..], &["fetch", &id, "--trust", &signer, "--light"]].concat(), 30)?;
        ensure!(done["status"] == "done", "fetch did not finish: {done}");
        let target = lab.root.path().join(folder).to_string_lossy().into_owned();
        let args = [&b[..], &["download", &index, "1", "--output", &target]].concat();
        restored(&lab.call(far, profile, &args, 30)?, &payload)
    };
    let contacts = |profile: &str, expected: BTreeSet<String>| -> Outcome<usize> {
        let ids: BTreeSet<_> =
            peer_ids(&lab.call(far, profile, &[&b[..], &["peers"]].concat(), 30)?)?.into_iter().collect();
        ensure!(ids == expected, "{profile} found {ids:?}, expected {expected:?}");
        Ok(ids.len())
    };
    sleep(Duration::from_millis(300));
    let found = contacts("reader", [intro.id.clone(), owner.id.clone()].into())?;
    fetch("reader", "out")?;
    let held = lab.run("seed", &["indexes"])?;
    ensure!(held == json!({"own": [], "followed": []}), "the seed holds indexes: {held}");
    emit(
        json!({"case": "routed", "subnets": 2, "lan": false, "contacts": found, "bytes": payload.len(), "seed_catalogs": 0}),
    );
    for (role, metadata, chunks) in [("metadata", 1, 0), ("content", 0, 2)] {
        let only = format!("--{role}-only");
        let s = lab.call(near, role, &[&a[..], &["replicate", &id, &only, "--trust", &signer]].concat(), 30)?;
        ensure!(s["metadata_held"] == metadata && s["chunks_held"] == chunks, "{role} volunteer: {s}");
    }
    drop(owner);
    let holders = [lab.serve(near, "metadata", &a)?, lab.serve(near, "content", &a)?];
    // Let the old CLI sessions expire.
    sleep(Duration::from_secs(9));
    contacts("rescue", [&intro, &holders[0], &holders[1]].map(|n| n.id.clone()).into())?;
    fetch("rescue", "recovered")?;
    emit(
        json!({"case": "recovery", "publisher": false, "volunteers": holders.len(), "bytes": payload.len(), "lan": false}),
    );
    Ok(())
}
