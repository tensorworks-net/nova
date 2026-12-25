//! Networks that misbehave, and what real nodes make of them. Each scenario needs a network and mount namespace of
//! its own, which `lab.sh` provides, and either returns measurements or says what went wrong.
use crate::{
    bridges, check,
    lab::{converge, field, round, sh, text, wait, Contents, Host, Lab, Node, Outcome, Published, Traffic},
};
use serde_json::{json, Value};
use std::{
    net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Arc,
    },
    thread::sleep,
    time::{Duration, Instant},
};

pub struct Scenario {
    pub name: &'static str,
    pub run: fn(&Lab) -> Outcome<Value>,
}

macro_rules! scenarios {
    ($($name:ident: $run:expr),* $(,)?) => {
        pub const ALL: &[Scenario] = &[$(Scenario { name: stringify!($name), run: $run }),*];
    };
}

scenarios! {
    lan: |lab| link(lab, "", 8 << 20),
    broadcast_only: |lab| filtered(lab, "ip daddr 224.0.0.0/4"),
    multicast_only: |lab| filtered(lab, "ip daddr { 10.77.0.255, 255.255.255.255 }"),
    loss_2: |lab| link(lab, "loss 2%", 8 << 20),
    loss_10: |lab| link(lab, "loss 10%", 4 << 20),
    loss_15: |lab| link(lab, "loss 15%", 2 << 20),
    loss_20: |lab| link(lab, "loss 20%", 1 << 20),
    loss_25: |lab| link(lab, "loss 25%", 1 << 20),
    loss_bursts: |lab| link(lab, "loss gemodel 3% 25% 90% 0.5%", 4 << 20),
    wifi: |lab| link(lab, "delay 8ms 7ms distribution normal loss 1% rate 40mbit", 16 << 20),
    mobile: |lab| link(lab, "delay 60ms 30ms loss 1% rate 6mbit", 4 << 20),
    satellite: |lab| link(lab, "delay 300ms 15ms loss 0.5% rate 20mbit", 8 << 20),
    far_side: |lab| link(lab, "delay 600ms 40ms", 2 << 20),
    dial_up: |lab| link(lab, "delay 100ms rate 64kbit", 128 << 10),
    slow_line: |lab| link(lab, "delay 30ms rate 512kbit", 2 << 20),
    uneven_line: uneven_line,
    crowded_line: crowded_line,
    disorder: |lab| link(lab, "delay 20ms 12ms reorder 25% 50% duplicate 5%", 8 << 20),
    corrupt: |lab| link(lab, "corrupt 1%", 4 << 20),
    words_slow_line: |lab| compressed(lab, "delay 30ms rate 10mbit", 12 << 20, Contents::Words, 1.0),
    words_mobile: |lab| compressed(lab, "delay 60ms 30ms loss 1% rate 6mbit", 4 << 20, Contents::Words, 1.0),
    words_gigabit: |lab| compressed(lab, "delay 500us rate 1gbit", 160 << 20, Contents::Words, 1.0),
    words_slow_sender: |lab| compressed(lab, "delay 500us rate 1gbit", 64 << 20, Contents::Words, 0.15),
    words_local: |lab| compressed(lab, "", 256 << 20, Contents::Words, 1.0),
    mixed_line: |lab| compressed(lab, "delay 15ms rate 20mbit", 24 << 20, Contents::Mixed, 1.0),
    random_line: |lab| compressed(lab, "delay 15ms rate 50mbit", 48 << 20, Contents::Random, 1.0),
    many_records: |lab| many_records(lab, "delay 25ms rate 50mbit"),
    many_records_lossy: |lab| many_records(lab, "delay 25ms loss 5% rate 50mbit"),
    compressed_copies: compressed_copies,
    small_packets: small_packets,
    partition: partition,
    flapping: flapping,
    deaf: deaf,
    readdressed: readdressed,
    roaming: roaming,
    two_networks: two_networks,
    asleep: asleep,
    holder_crash: |lab| holder_gone(lab, Gone::Crash),
    holder_frozen: |lab| holder_gone(lab, Gone::Freeze),
    holder_unplugged: |lab| holder_gone(lab, Gone::Unplug),
    silent_firewall: silent_firewall,
    slow_holder: slow_holder,
    reader_crash: reader_crash,
    publisher_crash: publisher_crash,
    disk_full: disk_full,
    clock_ahead: |lab| clock(lab, "+400d", "+0"),
    clock_behind: |lab| clock(lab, "-4000d", "+0"),
    reader_clock_behind: |lab| clock(lab, "+0", "-4000d"),
    twins: twins,
    forked_history: forked_history,
    private_index: private_index,
    light_search: light_search,
    seed_outage: seed_outage,
    behind_nat: behind_nat,
    hostile_datagrams: hostile_datagrams,
    hoarded_connections: hoarded_connections,
    power_restored: power_restored,
    churn: churn,
    many_indexes: many_indexes,
    newcomer: newcomer,
    idle: |lab| idle(lab, 12, 1),
    idle_many: |lab| idle(lab, 6, 40),
    torrent_only: bridges::torrent_only,
    torrent_dead: bridges::torrent_dead,
    usenet: bridges::usenet,
    usenet_drops: bridges::usenet_drops,
    usenet_damaged: bridges::usenet_damaged,
}

/// One publisher and followers that have the index but not its file.
struct Swarm<'a> {
    lab: &'a Lab,
    owner: Host<'a>,
    readers: Vec<Host<'a>>,
    /// The owner's node, then those of the readers.
    nodes: Vec<Node>,
    index: Published,
    source: PathBuf,
}

impl<'a> Swarm<'a> {
    fn new(lab: &'a Lab, readers: usize, bytes: usize) -> Outcome<Self> {
        let (owner, readers) = (lab.host()?, lab.hosts(readers)?);
        Self::with(lab, owner, readers, bytes)
    }
    fn with(lab: &'a Lab, owner: Host<'a>, readers: Vec<Host<'a>>, bytes: usize) -> Outcome<Self> {
        let source = lab.payload("data.bin", bytes)?;
        let index = owner.publish("Archive", &[&source])?;
        let mut nodes = vec![owner.serve()?];
        let jobs = readers
            .iter()
            .map(|r| r.start(&["follow", &index.index, "--trust", &index.signer]))
            .collect::<Outcome<Vec<_>>>()?;
        jobs.into_iter().try_for_each(|j| j.finish(90).map(drop))?;
        for r in &readers {
            nodes.push(r.serve()?);
        }
        Ok(Self { lab, owner, readers, nodes, index, source })
    }
    fn readers(&self) -> Vec<&Host<'a>> {
        self.readers.iter().collect()
    }
    /// Publish a change and wait until every reader has it.
    fn spread(&mut self, limit: u64) -> Outcome<(f64, f64)> {
        self.index = self.owner.update(&self.index)?;
        converge(&self.readers(), &self.index.index, self.index.seq, limit)
    }
    fn fetch(&self, reader: usize, limit: u64) -> Outcome<f64> {
        self.readers[reader].download(&self.index.index, 1, &self.source, limit)
    }
    fn healthy(&mut self) -> Outcome<()> {
        for (i, node) in self.nodes.iter_mut().enumerate() {
            check!(node.alive(), "node {i} exited: {}", node.log());
            check!(!node.log().contains("panicked"), "node {i} panicked: {}", node.log());
        }
        Ok(())
    }
}

/// How long one plain TCP connection takes for as many bytes, as a measure of the line. Gives up after `limit` seconds.
fn plain(from: &Host, to: &Host, bytes: usize, limit: u64) -> Outcome<Option<f64>> {
    use std::io::{Read, Write};
    let ip = from.ip;
    let sender = from.inside(move || {
        let listener = std::net::TcpListener::bind((ip, 9100)).unwrap();
        std::thread::spawn(move || listener.accept().unwrap().0.write_all(&vec![7; bytes]));
    })?;
    sender.join().map_err(|_| "the plain sender failed")?;
    let begun = Instant::now();
    let reader = to.inside(move || {
        let until = begun + Duration::from_secs(limit);
        let mut line = loop {
            match TcpStream::connect_timeout(&(ip, 9100).into(), Duration::from_secs(3)) {
                Ok(line) => break line,
                Err(_) if Instant::now() < until => (),
                Err(_) => return None,
            }
        };
        line.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let (mut buf, mut left) = (vec![0; 65536], bytes);
        while left > 0 && Instant::now() < until {
            left -= line.read(&mut buf).unwrap_or(0);
        }
        (left == 0).then(|| round(begun.elapsed().as_secs_f64()))
    })?;
    reader.join().map_err(|_| "the plain reader failed".into())
}

/// Follow an index and return the seconds and tries it took.
fn follow(reader: &Host, index: &Published) -> Outcome<(f64, u32)> {
    let begun = Instant::now();
    let mut tries = 0;
    // A person would try again.
    loop {
        tries += 1;
        match reader.follow(index) {
            Ok(_) => return Ok((round(begun.elapsed().as_secs_f64()), tries)),
            Err(e) => check!(tries < 4, "follow failed {tries} times: {e}"),
        }
    }
}

/// A reader at the end of a bad link follows, downloads, searches and keeps up.
fn link(lab: &Lab, netem: &str, bytes: usize) -> Outcome<Value> {
    let (owner, mut reader) = (lab.host()?, lab.host()?);
    if !netem.is_empty() {
        reader.shape(netem)?;
    }
    if netem.contains("600ms") {
        // Finding and checking a peer takes about six round trips.
        reader = reader.flags(&["--no-internet", "--wait", "12"]);
    }
    let source = lab.payload("data.bin", bytes)?;
    let index = owner.publish("Archive", &[&source])?;
    let _owner = owner.serve()?;
    let (followed, tries) = follow(&reader, &index)?;
    let plain = plain(&owner, &reader, bytes, 100)?;
    let before = reader.traffic()?;
    let mut downloads = 1;
    let begun = Instant::now();
    loop {
        match reader.download(&index.index, 1, &source, 170) {
            Ok(_) => break,
            Err(e) => check!(downloads < 4, "download failed {downloads} times: {e}"),
        }
        downloads += 1;
    }
    let downloaded = round(begun.elapsed().as_secs_f64());
    let received = reader.traffic()?.since(before).tcp_in;
    let _reader = reader.serve()?;
    let next = owner.update(&index)?;
    let (_, updated) = converge(&[&reader], &index.index, next.seq, 100)?;
    let hits = reader.run(&["search", "update"])?;
    check!(hits["hits"].as_array().is_some_and(|h| h.len() == 1), "search misses the update: {hits}");
    Ok(json!({
        "link": netem, "bytes": bytes, "follow_seconds": followed, "follow_tries": tries,
        "plain_seconds": plain, "download_seconds": downloaded, "download_tries": downloads,
        "overhead": round(received as f64 / bytes as f64 - 1.0), "update_seconds": updated,
    }))
}

/// Download the same file with compression and without, in turns.
fn compressed(lab: &Lab, netem: &str, bytes: usize, contents: Contents, processor: f64) -> Outcome<Value> {
    let (owner, readers) = (lab.host()?, lab.hosts(2)?);
    readers[1].run(&["compression", "off"])?;
    let source = lab.contents("data.bin", bytes, contents)?;
    let index = owner.publish("Archive", &[&source])?;
    let node = owner.serve()?;
    for r in &readers {
        r.follow(&index)?;
        if !netem.is_empty() {
            r.shape(netem)?;
        }
    }
    let _slow = (processor < 1.0).then(|| node.throttle(processor));
    let (mut seconds, mut received, mut cpu) = ([vec![], vec![]], [0; 2], [0.0; 2]);
    let rounds = if netem.is_empty() || netem.contains("gbit") { 3 } else { 1 };
    for _ in 0..rounds {
        for (i, r) in readers.iter().enumerate() {
            let (before, used) = (r.traffic()?, node.cpu());
            seconds[i].push(r.download(&index.index, 1, &source, 100)?);
            received[i] = r.traffic()?.since(before).tcp_in;
            cpu[i] += node.cpu() - used;
            r.evict(bytes as u64)?;
        }
    }
    let best = seconds.map(|all| all.into_iter().fold(f64::MAX, f64::min));
    let [on, off] = best;
    // Every download first waits about three seconds for peers to answer.
    check!(on <= off * 1.1 + 0.3, "{on} s compressed and {off} s not");
    let share = round(received[0] as f64 / received[1] as f64);
    match contents {
        _ if !netem.contains("mbit") => check!(share < 1.03, "{share} of the bytes"),
        Contents::Words => check!(share < 0.5 && on < 3.5 + (off - 3.0) * 0.6, "{share} of the bytes in {best:?} s"),
        Contents::Mixed => check!(share < 0.8 && on < off, "{share} of the bytes in {best:?} s"),
        Contents::Random => check!((0.97..1.03).contains(&share), "{share} of the bytes"),
    }
    Ok(json!({"link": netem, "bytes": bytes, "processor": processor, "seconds": on, "seconds_without": off,
        "received": share, "sender_cpu": round(cpu[0] / rounds as f64), "sender_cpu_without": round(cpu[1] / rounds as f64)}))
}

/// Follow an index of many small files over a distance, and download them all.
fn many_records(lab: &Lab, netem: &str) -> Outcome<Value> {
    let (owner, reader) = (lab.host()?, lab.host()?);
    let folder = lab.root.path().join("notes");
    std::fs::create_dir_all(&folder).map_err(text)?;
    let files = (0..1000).map(|i| {
        let path = folder.join(format!("note {i} of the year.txt"));
        std::fs::write(&path, format!("Note {i}\n{}", "Nothing much happened today. ".repeat(i % 90)))
            .map(|_| path)
            .map_err(text)
    });
    let files = files.collect::<Outcome<Vec<_>>>()?;
    let bundle = lab.root.path().join("bundle");
    std::fs::create_dir_all(&bundle).map_err(text)?;
    for path in &files[..300] {
        std::fs::copy(path, bundle.join(path.file_name().unwrap())).map_err(text)?;
    }
    let mut paths: Vec<_> = files.iter().map(PathBuf::as_path).collect();
    paths.push(&bundle);
    let index = owner.publish("Notes", &paths)?;
    let _node = owner.serve()?;
    reader.shape(netem)?;
    let before = reader.traffic()?;
    let (followed, tries) = follow(&reader, &index)?;
    let begun = Instant::now();
    let out = reader.output();
    let got = reader.start(&["download", &index.index, "1001", "--output", &out.to_string_lossy()])?.finish(100)?;
    let downloaded = round(begun.elapsed().as_secs_f64());
    let paths = got["paths"].as_array().ok_or("no paths")?;
    check!(paths.len() == 300, "{} files", paths.len());
    for path in paths {
        let path = PathBuf::from(path.as_str().ok_or("no path")?);
        check!(crate::lab::same(&path, &folder.join(path.file_name().unwrap()))?, "{} differs", path.display());
    }
    // One by one, each record takes a round trip of 50 ms and each file four.
    check!(followed < 30.0 && downloaded < 45.0, "{followed} s to follow and {downloaded} s to download");
    let received = reader.traffic()?.since(before).tcp_in;
    Ok(json!({"link": netem, "records": 1001, "follow_seconds": followed, "follow_tries": tries, "files": 300,
        "download_seconds": downloaded, "received": received}))
}

/// A volunteer keeps compressed copies and serves them alone, also to a reader that wants them plain.
fn compressed_copies(lab: &Lab) -> Outcome<Value> {
    let bytes = 24 << 20;
    let (owner, volunteers, readers) = (lab.host()?, lab.hosts(2)?, lab.hosts(2)?);
    let source = lab.contents("data.bin", bytes, Contents::Words)?;
    let index = owner.publish("Archive", &[&source])?;
    let node = owner.serve()?;
    volunteers[1].run(&["compression", "off"])?;
    readers[1].run(&["compression", "off"])?;
    let mut used = vec![];
    for v in &volunteers {
        let kept = v.run(&["replicate", &index.index, "--trust", &index.signer, "--full"])?;
        check!(kept["chunks_held"] == kept["chunks_total"] && kept["failed"] == 0, "volunteer: {kept}");
        used.push(kept["used"].as_u64().ok_or("no size")?);
    }
    check!(used[0] * 2 < used[1], "{used:?} bytes");
    for r in &readers {
        r.follow(&index)?;
        r.shape("delay 15ms rate 20mbit")?;
    }
    drop(node);
    let volunteer = volunteers[0].serve()?;
    let (mut seconds, mut cpu) = (vec![], vec![]);
    for r in &readers {
        let before = volunteer.cpu();
        seconds.push(r.download(&index.index, 1, &source, 100)?);
        cpu.push(round(volunteer.cpu() - before));
    }
    check!(seconds[0] < 3.5 + (seconds[1] - 3.0) * 0.6, "{seconds:?} s");
    Ok(json!({"bytes": bytes, "used": used[0], "used_plain": used[1], "seconds": seconds[0],
        "seconds_plain": seconds[1], "cpu": cpu[0], "cpu_plain": cpu[1]}))
}

/// Discovery with one of its two channels filtered by every switch port.
fn filtered(lab: &Lab, rule: &str) -> Outcome<Value> {
    let (owner, readers) = (lab.host()?, lab.hosts(2)?);
    for h in readers.iter().chain([&owner]) {
        h.block(rule)?;
    }
    let mut s = Swarm::with(lab, owner, readers, 2 << 20)?;
    let downloaded = s.fetch(0, 60)?;
    let (first, last) = s.spread(60)?;
    Ok(json!({"dropped": rule, "download_seconds": downloaded, "update_seconds": [first, last]}))
}

fn small_packets(lab: &Lab) -> Outcome<Value> {
    let (owner, reader) = (lab.host()?, lab.host()?);
    // A tunnel in the path that says nothing when a packet is too big.
    sh(&format!("ip -n {} link set eth0 mtu 576; ip link set {} mtu 576", reader.name, reader.port()))?;
    reader.sh("sysctl -qw net.ipv4.tcp_mtu_probing=1")?;
    owner.sh("sysctl -qw net.ipv4.tcp_mtu_probing=1")?;
    let mut s = Swarm::with(lab, owner, vec![reader], 4 << 20)?;
    let downloaded = s.fetch(0, 60)?;
    let (_, updated) = s.spread(60)?;
    Ok(json!({"mtu": 576, "download_seconds": downloaded, "update_seconds": updated}))
}

/// Three hosts lose sight of the publisher, serve each other, and catch up once the network heals.
fn partition(lab: &Lab) -> Outcome<Value> {
    let mut s = Swarm::new(lab, 5, 4 << 20)?;
    s.fetch(2, 60)?;
    lab.network("island")?;
    for r in &s.readers[2..] {
        r.plug("island")?;
    }
    s.index = s.owner.update(&s.index)?;
    let (_, near) = converge(&[&s.readers[0], &s.readers[1]], &s.index.index, s.index.seq, 60)?;
    sleep(Duration::from_secs(12));
    // The publisher is out of reach, but a neighbor has the file.
    let inside = s.fetch(3, 60)?;
    for r in &s.readers[2..] {
        check!(r.seq(&s.index.index)? == Some(0), "an update crossed the partition");
        r.plug("lan")?;
    }
    let (first, last) = converge(&s.readers(), &s.index.index, s.index.seq, 100)?;
    s.healthy()?;
    Ok(json!({"near_seconds": near, "download_inside_seconds": inside, "healed_seconds": [first, last]}))
}

/// The reader's cable has a loose contact.
fn flapping(lab: &Lab) -> Outcome<Value> {
    let bytes = 12 << 20;
    let mut s = Swarm::new(lab, 1, bytes)?;
    s.readers[0].shape("rate 8mbit")?;
    let before = s.readers[0].traffic()?;
    let begun = Instant::now();
    let mut job = s.readers[0].start_download(&s.index.index, 1)?;
    let (mut cuts, mut tries) = (0, 1);
    loop {
        sleep(Duration::from_secs(3));
        if job.done() {
            match s.readers[0].compare(job, &s.source, 5) {
                Ok(()) => break,
                Err(e) => check!(tries < 6, "gave up after {tries} tries: {e}"),
            }
            tries += 1;
            job = s.readers[0].start_download(&s.index.index, 1)?;
        }
        check!(begun.elapsed().as_secs() < 150, "no end after {cuts} cuts");
        if cuts < 5 {
            cuts += 1;
            sh(&format!("ip link set {} down; sleep 2; ip link set {0} up", s.readers[0].port()))?;
        }
    }
    let seconds = round(begun.elapsed().as_secs_f64());
    let received = s.readers[0].traffic()?.since(before).tcp_in;
    let (_, updated) = s.spread(60)?;
    s.healthy()?;
    Ok(
        json!({"cuts": cuts, "tries": tries, "download_seconds": seconds, "overhead": round(received as f64 / bytes as f64 - 1.0), "update_seconds": updated}),
    )
}

/// The publisher's access point swallows multicast and broadcast, so it never hears an announcement.
fn deaf(lab: &Lab) -> Outcome<Value> {
    let (owner, reader) = (lab.host()?, lab.host()?);
    owner.block("iifname eth0 ip daddr { 224.0.0.0/4, 10.77.0.255, 255.255.255.255 }")?;
    let mut s = Swarm::with(lab, owner, vec![reader], 2 << 20)?;
    let downloaded = s.fetch(0, 60)?;
    let (_, updated) = s.spread(130)?;
    Ok(json!({"download_seconds": downloaded, "update_seconds": updated}))
}

/// The publisher gets another address while it runs.
fn readdressed(lab: &Lab) -> Outcome<Value> {
    let mut s = Swarm::new(lab, 2, 2 << 20)?;
    s.owner.readdress(Ipv4Addr::new(10, 77, 0, 200))?;
    let (first, last) = s.spread(100)?;
    let downloaded = s.fetch(0, 60)?;
    s.healthy()?;
    Ok(json!({"update_seconds": [first, last], "download_seconds": downloaded}))
}

/// The line carries a hundred times more towards the reader than away from it.
fn uneven_line(lab: &Lab) -> Outcome<Value> {
    let bytes = 8 << 20;
    let mut s = Swarm::new(lab, 1, bytes)?;
    let r = &s.readers[0];
    r.shape("delay 20ms rate 20mbit")?;
    sh(&format!("tc -n {} qdisc replace dev eth0 root netem delay 20ms rate 200kbit", r.name))?;
    let before = r.traffic()?;
    let downloaded = s.fetch(0, 100)?;
    let sent = s.readers[0].traffic()?.since(before).tcp_out;
    let (_, updated) = s.spread(60)?;
    Ok(json!({"bytes": bytes, "download_seconds": downloaded, "sent": sent, "update_seconds": updated}))
}

/// Four other downloads fill the reader's line.
fn crowded_line(lab: &Lab) -> Outcome<Value> {
    use std::io::{Read, Write};
    let bytes = 4 << 20;
    let mut s = Swarm::new(lab, 1, bytes)?;
    let other = lab.host()?;
    let ip = s.readers[0].ip;
    s.readers[0].shape("delay 15ms rate 16mbit")?;
    let stop = Arc::<AtomicBool>::default();
    let (enough, done) = (stop.clone(), stop.clone());
    let sink = s.readers[0].inside(move || {
        let listener = std::net::TcpListener::bind((ip, 9000)).unwrap();
        for mut line in (0..4).map(|_| listener.accept().unwrap().0) {
            std::thread::spawn(move || {
                let mut buf = vec![0; 65536];
                while line.read(&mut buf).is_ok_and(|n| n > 0) {}
            });
        }
        while !enough.load(Relaxed) {
            sleep(Duration::from_millis(50));
        }
    })?;
    sleep(Duration::from_millis(300));
    let source = other.inside(move || {
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let mut line = TcpStream::connect((ip, 9000)).unwrap();
                    line.set_write_timeout(Some(Duration::from_secs(1))).unwrap();
                    while !done.load(Relaxed) {
                        let _ = line.write(&[0; 16384]);
                    }
                });
            }
        })
    })?;
    sleep(Duration::from_secs(2));
    let plain = plain(&s.owner, &s.readers[0], bytes, 100)?;
    let downloaded = s.fetch(0, 100);
    let updated = s.spread(60);
    stop.store(true, Relaxed);
    let _ = (source.join(), sink.join());
    Ok(json!({"bytes": bytes, "download_seconds": downloaded?, "plain_seconds": plain, "update_seconds": updated?.1}))
}

/// The reader gets another address in the middle of a download, as a phone does.
fn roaming(lab: &Lab) -> Outcome<Value> {
    let bytes = 24 << 20;
    let mut s = Swarm::new(lab, 1, bytes)?;
    s.readers[0].shape("rate 24mbit")?;
    let before = s.readers[0].traffic()?;
    let begun = Instant::now();
    let job = s.readers[0].start_download(&s.index.index, 1)?;
    sleep(Duration::from_secs(6));
    s.readers[0].readdress(Ipv4Addr::new(10, 77, 0, 201))?;
    s.readers[0].compare(job, &s.source, 100)?;
    let seconds = round(begun.elapsed().as_secs_f64());
    let received = s.readers[0].traffic()?.since(before).tcp_in;
    let (_, updated) = s.spread(60)?;
    s.healthy()?;
    Ok(
        json!({"download_seconds": seconds, "overhead": round(received as f64 / bytes as f64 - 1.0), "update_seconds": updated}),
    )
}

/// Two networks share nothing but one node with a card in each.
fn two_networks(lab: &Lab) -> Outcome<Value> {
    lab.network("home")?;
    let mut s = Swarm::new(lab, 1, 4 << 20)?;
    s.fetch(0, 60)?;
    let middle = &s.readers[0];
    s.nodes.pop().unwrap().crash();
    sh(&format!(
        "ip link add w1 type veth peer name eth1 netns {0}
        ip link set w1 master home up
        ip -n {0} addr add 192.168.9.200/24 broadcast + dev eth1
        ip -n {0} link set eth1 up
        ip netns exec {0} ethtool -K eth1 tso off gso off gro off; ethtool -K w1 tso off gso off gro off",
        middle.name
    ))?;
    s.nodes.push(middle.serve()?);
    let far = lab.host_on("home", [192, 168, 9])?;
    let begun = Instant::now();
    far.follow(&s.index)?;
    let followed = round(begun.elapsed().as_secs_f64());
    let downloaded = far.download(&s.index.index, 1, &s.source, 60)?;
    s.nodes.push(far.serve()?);
    s.readers.push(far);
    let (first, last) = s.spread(100)?;
    s.healthy()?;
    Ok(json!({"follow_seconds": followed, "download_seconds": downloaded, "update_seconds": [first, last]}))
}

/// A laptop sleeps through an update.
fn asleep(lab: &Lab) -> Outcome<Value> {
    let mut s = Swarm::new(lab, 2, 1 << 20)?;
    s.nodes[1].signal(libc::SIGSTOP);
    s.readers[0].block("meta l4proto { tcp, udp }")?;
    s.index = s.owner.update(&s.index)?;
    converge(&[&s.readers[1]], &s.index.index, s.index.seq, 60)?;
    sleep(Duration::from_secs(20));
    s.readers[0].unblock()?;
    s.nodes[1].signal(libc::SIGCONT);
    let (_, awake) = converge(&s.readers(), &s.index.index, s.index.seq, 100)?;
    s.healthy()?;
    Ok(json!({"asleep_seconds": 20, "update_seconds": awake}))
}

#[derive(Clone, Copy)]
enum Gone {
    Crash,
    Freeze,
    Unplug,
}

/// One of two holders goes in the middle of a download.
fn holder_gone(lab: &Lab, how: Gone) -> Outcome<Value> {
    let bytes = 24 << 20;
    let mut s = Swarm::new(lab, 2, bytes)?;
    s.fetch(0, 60)?;
    let whole = {
        s.readers[1].shape("rate 24mbit")?;
        let seconds = s.fetch(1, 100)?;
        s.readers[1].evict(bytes as u64)?;
        seconds
    };
    let before = s.readers[1].traffic()?;
    let begun = Instant::now();
    let job = s.readers[1].start_download(&s.index.index, 1)?;
    sleep(Duration::from_secs(6));
    match how {
        Gone::Crash => s.nodes.remove(0).crash(),
        Gone::Freeze => s.nodes[0].signal(libc::SIGSTOP),
        Gone::Unplug => sh(&format!("ip link set {} down", s.owner.port())).map(drop)?,
    }
    s.readers[1].compare(job, &s.source, 100)?;
    let seconds = round(begun.elapsed().as_secs_f64());
    let received = s.readers[1].traffic()?.since(before).tcp_in;
    Ok(
        json!({"undisturbed_seconds": whole, "download_seconds": seconds, "overhead": round(received as f64 / bytes as f64 - 1.0)}),
    )
}

/// A holder can be heard but its firewall drops every connection without an answer.
fn silent_firewall(lab: &Lab) -> Outcome<Value> {
    let s = Swarm::new(lab, 2, 8 << 20)?;
    s.fetch(0, 60)?;
    s.owner.block("tcp flags syn tcp dport != 0 iifname eth0")?;
    let seconds = s.fetch(1, 60)?;
    let fresh = s.lab.host()?;
    let begun = Instant::now();
    fresh.follow(&s.index)?;
    Ok(json!({"download_seconds": seconds, "follow_seconds": round(begun.elapsed().as_secs_f64())}))
}

/// One holder has a hundredth of the other's bandwidth.
fn slow_holder(lab: &Lab) -> Outcome<Value> {
    let bytes = 32 << 20;
    let s = Swarm::new(lab, 2, bytes)?;
    s.fetch(0, 60)?;
    s.owner.shape("rate 1mbit")?;
    s.readers[0].shape("rate 100mbit")?;
    let seconds = s.fetch(1, 100)?;
    let ideal = round(bytes as f64 * 8.0 / 100e6);
    Ok(json!({"download_seconds": seconds, "fast_holder_alone_seconds": ideal}))
}

/// A download that is killed goes on where it was.
fn reader_crash(lab: &Lab) -> Outcome<Value> {
    let bytes = 24 << 20;
    let s = Swarm::new(lab, 1, bytes)?;
    let r = &s.readers[0];
    r.shape("rate 24mbit")?;
    let before = r.traffic()?;
    let saved = || -> Outcome<u64> {
        let files = std::fs::read_dir(r.profile().join("files")).map_err(text)?.flatten();
        let parts = files.filter(|f| f.path().extension().is_some_and(|e| e == "download"));
        Ok(parts.filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum())
    };
    let mut kept = vec![];
    for _ in 0..3 {
        let mut job = r.start_download(&s.index.index, 1)?;
        sleep(Duration::from_millis(5500));
        check!(!job.done(), "the download was too fast to interrupt");
        job.kill();
        kept.push([saved()?, r.traffic()?.since(before).tcp_in]);
    }
    let last = r.download(&s.index.index, 1, &s.source, 60)?;
    let received = r.traffic()?.since(before).tcp_in;
    let overhead = round(received as f64 / bytes as f64 - 1.0);
    // Each kill may lose the four ranges on their way, and what TCP had buffered.
    let mut had = [0; 2];
    for now in &kept {
        let (saved, got) = (now[0].saturating_sub(had[0]), now[1] - had[1]);
        check!(saved > 0 && got < saved + (6 << 20), "saved and received at each kill: {kept:?}");
        had = *now;
    }
    Ok(json!({"kills": 3, "saved_and_received": kept, "last_seconds": last, "overhead": overhead}))
}

/// The publisher loses power again and again while it adds files and publishes.
fn publisher_crash(lab: &Lab) -> Outcome<Value> {
    let mut s = Swarm::new(lab, 1, 1 << 20)?;
    let mut finished = 0;
    for i in 0..24u64 {
        let path = lab.payload(&format!("extra-{i}.bin"), 200_000 + i as usize)?;
        let mut job = if i % 2 == 0 {
            s.owner.start(&["add", &s.index.local, &path.to_string_lossy()])?
        } else {
            s.owner.start(&["publish", &s.index.local, "owner"])?
        };
        sleep(Duration::from_millis(4 + i * 5));
        finished += u64::from(job.done());
        job.kill();
        if i % 8 == 7 {
            s.nodes.remove(0).crash();
            s.nodes.insert(0, s.owner.serve()?);
        }
    }
    let now = s.owner.update(&s.index)?;
    let (_, seconds) = converge(&s.readers(), &now.index, now.seq, 60)?;
    let versions = s.readers[0].run(&["versions", &now.index])?;
    let count = versions.as_array().map_or(0, Vec::len) as u64;
    check!(count == now.seq + 1, "{count} versions up to number {}", now.seq);
    s.healthy()?;
    Ok(json!({"kills": 24, "finished_first": finished, "versions": count, "update_seconds": seconds}))
}

/// The disk of the reader is too small, then grows.
fn disk_full(lab: &Lab) -> Outcome<Value> {
    let (owner, mut reader) = (lab.host()?, lab.host()?);
    let small = lab.root.path().join("small");
    sh(&format!("mkdir {0}; mount -t tmpfs -o size=24m tmpfs {0}", small.display()))?;
    reader.set_profile(&small);
    let mut s = Swarm::with(lab, owner, vec![reader], 40 << 20)?;
    let job = s.readers[0].start_download(&s.index.index, 1)?;
    let begun = Instant::now();
    let error = match job.finish(60) {
        Err(e) => e,
        Ok(v) => return Err(format!("40 MB fit in 24: {v}")),
    };
    let refused = round(begun.elapsed().as_secs_f64());
    s.healthy()?;
    sh(&format!("mount -o remount,size=200m {}", small.display()))?;
    let downloaded = s.fetch(0, 60)?;
    let (_, updated) = s.spread(60)?;
    let error = error.rsplit("failed: ").next().unwrap_or_default().to_string();
    Ok(json!({"error": error, "error_seconds": refused, "download_seconds": downloaded, "update_seconds": updated}))
}

/// Machines disagree about the date by years.
fn clock(lab: &Lab, publisher: &str, others: &str) -> Outcome<Value> {
    let wrap = |by: &str| -> Vec<String> {
        ["env", "FAKETIME_DONT_FAKE_MONOTONIC=1", "faketime", "-f", by].map(String::from).to_vec()
    };
    let of = |by: &str| -> Outcome<Host<'_>> {
        let command = wrap(by);
        let command: Vec<_> = command.iter().map(String::as_str).collect();
        Ok(lab.host()?.wrap(&command))
    };
    let mut s = Swarm::with(lab, of(publisher)?, vec![of(others)?, lab.host()?], 2 << 20)?;
    let downloaded = s.fetch(0, 60)?;
    let (first, last) = s.spread(60)?;
    let second = s.spread(60)?;
    let _ = s.readers[0].run(&["versions", &s.index.index])?;
    s.healthy()?;
    Ok(
        json!({"publisher": publisher, "reader": others, "download_seconds": downloaded, "update_seconds": [first, last, second.1]}),
    )
}

/// A profile was copied to a second machine, so two nodes claim one identity.
fn twins(lab: &Lab) -> Outcome<Value> {
    let mut s = Swarm::new(lab, 2, 4 << 20)?;
    let twin = lab.host()?;
    sh(&format!("cp -a {}/. {}/", s.owner.profile().display(), twin.profile().display()))?;
    let mut copy = twin.serve()?;
    check!(copy.id == s.nodes[0].id, "the copy has an identity of its own");
    sleep(Duration::from_secs(10));
    let first = s.fetch(0, 60)?;
    drop(s.nodes.remove(0));
    let second = s.fetch(1, 60)?;
    check!(copy.alive(), "the copy exited: {}", copy.log());
    Ok(json!({"both_seconds": first, "copy_alone_seconds": second}))
}

/// A publisher restores an old backup and signs a second version 2.
fn forked_history(lab: &Lab) -> Outcome<Value> {
    let mut s = Swarm::new(lab, 2, 1 << 20)?;
    let backup = lab.root.path().join("backup");
    drop(s.nodes.remove(0));
    sh(&format!("cp -a {} {}", s.owner.profile().display(), backup.display()))?;
    s.nodes.insert(0, s.owner.serve()?);
    s.spread(60)?;
    let kept = s.index.clone();
    drop(s.nodes.remove(0));
    sh(&format!("rm -rf {0}; cp -a {1} {0}", s.owner.profile().display(), backup.display()))?;
    let other = lab.payload("other.txt", 333)?;
    s.owner.run(&["add", &kept.local, &other.to_string_lossy()])?;
    // Without its followers in reach, the publisher cannot know.
    let fork = s.owner.sign(&kept.local)?;
    check!(fork.seq == kept.seq && fork.version != kept.version, "no fork: {fork:?}");
    s.nodes.insert(0, s.owner.serve()?);
    sleep(Duration::from_secs(20));
    let mut heads = vec![];
    for r in &s.readers {
        let all = r.run(&["indexes"])?;
        heads.push(field(&all["followed"][0], "version")?);
    }
    check!(heads.iter().all(|h| *h == kept.version), "followers moved to the fork: {heads:?}");
    let next = s.owner.update(&fork)?;
    sleep(Duration::from_secs(20));
    let after: Vec<_> = s.readers.iter().map(|r| r.seq(&kept.index)).collect::<Outcome<_>>()?;
    s.healthy()?;
    let told = s.nodes[1].log().contains("fork") || s.nodes[1].log().contains("history");
    Ok(json!({"kept_first": true, "fork_seq": next.seq, "followers_at": after, "told": told}))
}

/// Outsiders learn nothing about a private index, and storage peers cannot read it.
fn private_index(lab: &Lab) -> Outcome<Value> {
    let (owner, member, storage, outsider) = (lab.host()?, lab.host()?, lab.host()?, lab.host()?);
    let source = lab.payload("secret-plan.bin", 3 << 20)?;
    let index = owner.publish_with("Hidden", &[&source], &["--private", "--encrypted"])?;
    let _owner = owner.serve()?;
    let invite = field(&owner.run(&["invite", &index.local])?, "invite")?;
    let limited = field(&owner.run(&["invite", &index.local, "--storage-only"])?, "invite")?;
    let refusal = outsider.refused(&["follow", &index.index, "--trust", &index.signer])?;
    member.feed(&["follow", "-", "--trust", &index.signer], &invite)?;
    let downloaded = member.download(&index.index, 1, &source, 60)?;
    let kept = storage.feed(&["replicate", "-", "--trust", &index.signer, "--full"], &limited)?;
    check!(kept["chunks_held"] == kept["chunks_total"] && kept["failed"] == 0, "storage peer: {kept}");
    let blind = storage.run(&["search", "secret"])?;
    check!(blind["hits"].as_array().is_none_or(Vec::is_empty), "a storage peer reads names: {blind}");
    check!(sh(&format!("grep -rl secret-plan {} || true", storage.profile().display()))?.is_empty(), "names on disk");
    let mut nodes = vec![member.serve()?, storage.serve()?, outsider.serve()?];
    let next = owner.update(&index)?;
    let (_, updated) = converge(&[&member], &index.index, next.seq, 60)?;
    // The owner goes, and the storage peer alone still serves members.
    drop(_owner);
    drop(nodes.remove(0));
    member.evict(3 << 20)?;
    let restored = member.download(&index.index, 1, &source, 60);
    let refusal = refusal.rsplit("failed: ").next().unwrap_or_default().to_string();
    Ok(json!({"outsider": refusal, "download_seconds": downloaded, "update_seconds": updated,
        "from_storage_peer_seconds": restored?}))
}

/// Readers without any partitions search through whoever is there.
fn light_search(lab: &Lab) -> Outcome<Value> {
    let owner = lab.host()?;
    let folder = lab.root.path().join("many");
    std::fs::create_dir_all(&folder).map_err(text)?;
    let words = ["amber", "basalt", "cedar", "dune", "ember", "fjord", "grove"];
    let files: Vec<_> = (0..700)
        .map(|i| {
            let path = folder.join(format!("{} report {i}.txt", words[i % words.len()]));
            std::fs::write(&path, format!("{i}")).map(|_| path).map_err(text)
        })
        .collect::<Outcome<_>>()?;
    let files: Vec<_> = files.iter().map(PathBuf::as_path).collect();
    let index = owner.publish("Reports", &files)?;
    let first = owner.serve()?;
    let (full, light) = (lab.host()?, lab.host()?);
    full.follow(&index)?;
    let _full = full.serve()?;
    light.run(&["follow", &index.index, "--trust", &index.signer, "--light"])?;
    let count = |mode: &str, query: &str| -> Outcome<(usize, Value, f64)> {
        let begun = Instant::now();
        let page = light.run(&["search", query, "--index", &index.index, mode, "--limit", "500"])?;
        Ok((page["hits"].as_array().map_or(0, Vec::len), page["complete"].clone(), begun.elapsed().as_secs_f64() - 3.0))
    };
    let (found, complete, seconds) = count("--distributed", "cedar")?;
    // Only --verify may call a remote answer complete.
    check!(found == 100 && complete == false, "distributed: {found}, complete {complete}");
    let (verified, complete, _) = count("--verify", "cedar")?;
    check!(verified == 100 && complete == true, "verify: {verified}, complete {complete}");
    let (prefix, ..) = count("--distributed", "report")?;
    check!(prefix == 500, "a common word: {prefix}");
    let (none, complete, _) = count("--distributed", "zeppelin")?;
    check!(none == 0, "nothing: {none}, complete {complete}");
    first.crash();
    let (left, complete, slower) = count("--verify", "dune")?;
    check!(left == 100 && complete == true, "without the publisher: {left}, complete {complete}");
    drop(_full);
    let alone = light.run(&["search", "ember", "--index", &index.index, "--distributed"])?;
    check!(alone["complete"] == false, "nobody is there, yet: {alone}");
    Ok(
        json!({"files": 700, "search_seconds": round(seconds), "after_crash_seconds": round(slower), "alone_complete": alone["complete"]}),
    )
}

/// Without LAN discovery, two seeds introduce everyone, and one after the other goes away and returns.
fn seed_outage(lab: &Lab) -> Outcome<Value> {
    let seeds = (lab.host()?.flags(&["--no-lan"]), lab.host()?.flags(&["--no-lan"]));
    let (a, b) = (format!("{}:48001", seeds.0.ip), format!("{}:48001", seeds.1.ip));
    let flags = ["--no-lan", "--bootstrap", &a, "--bootstrap", &b];
    let port = ["--seed-port", "48001"];
    let mut nodes = (Some(seeds.0.serve_with(&port)?), Some(seeds.1.serve_with(&port)?));
    let owner = lab.host()?.flags(&flags);
    let readers = lab.hosts(2)?.into_iter().map(|h| h.flags(&flags)).collect();
    let mut s = Swarm::with(lab, owner, readers, 2 << 20)?;
    let both = s.spread(60)?.1;
    nodes.0.take().unwrap().crash();
    let one = s.spread(60)?.1;
    nodes.1.take().unwrap().crash();
    // Peers that know each other need no seed.
    let none = s.spread(60)?.1;
    sleep(Duration::from_secs(10));
    let lonely = lab.host()?.flags(&flags);
    lonely.refused(&["follow", &s.index.index, "--trust", &s.index.signer])?;
    nodes.0 = Some(seeds.0.serve_with(&port)?);
    let back = wait("following through the returned seed", 60, || Ok(lonely.follow(&s.index).is_ok()))?;
    s.healthy()?;
    Ok(
        json!({"update_seconds": {"two_seeds": both, "one_seed": one, "no_seed": none}, "follow_after_return_seconds": back}),
    )
}

/// Readers behind one address translator reach a publisher outside through a seed.
fn behind_nat(lab: &Lab) -> Outcome<Value> {
    lab.network("home")?;
    sh("sysctl -qw net.ipv4.ip_forward=1
        ip addr add 10.77.0.254/24 dev lan; ip addr add 192.168.9.254/24 dev home
        nft -f - <<END
        table ip nat {
            chain post {
                type nat hook postrouting priority 100;
                ip saddr 192.168.9.0/24 oifname lan masquerade
            }
        }
        table ip guard {
            chain passing {
                type filter hook forward priority 0;
                iifname lan ct state new drop
            }
        }
END")?;
    let seed = lab.host()?.flags(&["--no-lan"]);
    let _seed = seed.serve_with(&["--seed-port", "48001"])?;
    let address = format!("{}:48001", seed.ip);
    let flags = ["--no-lan", "--bootstrap", &address];
    let owner = lab.host()?.flags(&flags);
    let mut inside = vec![];
    for _ in 0..2 {
        let h = lab.host_on("home", [192, 168, 9])?.flags(&flags);
        sh(&format!("ip -n {} route add default via 192.168.9.254", h.name))?;
        inside.push(h);
    }
    let mut s = Swarm::with(lab, owner, inside, 2 << 20)?;
    let downloaded = s.fetch(0, 60)?;
    // Nobody can call these readers. They hear of an update when they next ask, within two minutes.
    let (first, last) = s.spread(150)?;
    s.healthy()?;
    Ok(json!({"download_seconds": downloaded, "update_seconds": [first, last]}))
}

/// Somebody on the LAN sends rubbish and invents thousands of peers.
fn hostile_datagrams(lab: &Lab) -> Outcome<Value> {
    let mut s = Swarm::new(lab, 1, 2 << 20)?;
    // Questions about the first version need an answer from now on.
    s.spread(60)?;
    let found = s.readers[0].run(&["peers"])?;
    let owner = found["peers"].as_array().into_iter().flatten().find(|p| p["id"] == s.nodes[0].id.as_str());
    let own: SocketAddr = owner.and_then(|p| p["addr"].as_str()?.parse().ok()).ok_or("no publisher")?;
    let quiet = s.nodes[0].memory();
    let attacker = lab.host()?;
    // Spoofed senders need a route back for the kernel to accept them.
    attacker.sh("for i in $(seq 100 249); do ip addr add 10.77.0.$i/24 dev eth0; done")?;
    let stop = Arc::<AtomicBool>::default();
    let done = stop.clone();
    // Both sockets of the node, and the topic that it answers to.
    let victims = [SocketAddr::from((s.owner.ip, 47474)), own];
    let id = blake3::Hash::from_hex(&s.index.index).map_err(text)?;
    let topic = blake3::Hash::from(blake3::derive_key("nova gossip topic v1", id.as_bytes())).to_hex();
    let sender = attacker.inside(move || {
        let sockets: Vec<_> =
            (100..250).filter_map(|i| UdpSocket::bind((Ipv4Addr::new(10, 77, 0, i), 47474)).ok()).collect();
        let mut rng = crate::rng::Rng::new(5);
        let mut sent = 0u64;
        while !done.load(Relaxed) {
            for socket in &sockets {
                let (id, n) = (rng.next_u64(), rng.next_u64());
                let head = format!("{n:016x}").repeat(4);
                let message = match n % 8 {
                    0 | 1 => format!("NOVA3 HELLO {id:016x} {}", 1 + n % 65535).into_bytes(),
                    2 => format!("NOVA3 HAVE {id:016x} {topic} {} {head}", n >> 40).into_bytes(),
                    3 => format!("NOVA3 WANT {id:016x} {topic} 0 {head}").into_bytes(),
                    4 => format!("NOVA3 PONG {id:016x} {n}").into_bytes(),
                    5 => format!("NOVA3 PING {id:016x} {n}").into_bytes(),
                    6 => format!("NOVA3 JOIN {id:016x} 7 {n}").into_bytes(),
                    _ => (0..n % 1400).map(|i| (id >> (i % 57)) as u8).collect(),
                };
                sent += u64::from(socket.send_to(&message, victims[(id % 2) as usize]).is_ok());
            }
            sleep(Duration::from_millis(5));
        }
        sent
    })?;
    let begun = Instant::now();
    let cpu = s.nodes[0].cpu();
    let answered = s.owner.traffic()?;
    sleep(Duration::from_secs(12));
    let downloaded = s.fetch(0, 60)?;
    let fresh = lab.host()?;
    fresh.follow(&s.index)?;
    let (_, updated) = s.spread(60)?;
    let seconds = begun.elapsed().as_secs_f64();
    let busy = round((s.nodes[0].cpu() - cpu) / seconds);
    let t = s.owner.traffic()?.since(answered);
    stop.store(true, Relaxed);
    let sent = sender.join().map_err(|_| "the attacker panicked")?;
    s.healthy()?;
    let grown = s.nodes[0].memory().saturating_sub(quiet);
    check!(grown < 200 << 20, "the node grew by {grown} bytes");
    Ok(json!({"datagrams_per_second": (sent as f64 / seconds) as u64, "cpu": busy, "grown_bytes": grown,
        "udp_amplification": round(t.udp_out as f64 / t.udp_in as f64), "download_seconds": downloaded, "update_seconds": updated}))
}

/// Somebody opens every connection that a node takes, and keeps them.
fn hoarded_connections(lab: &Lab) -> Outcome<Value> {
    let mut s = Swarm::new(lab, 1, 2 << 20)?;
    let found = s.readers[0].run(&["peers"])?;
    let owner = found["peers"].as_array().into_iter().flatten().find(|p| p["id"] == s.nodes[0].id.as_str());
    let port = owner.and_then(|p| p["block_port"].as_u64()).ok_or("no publisher")? as u16;
    let target = SocketAddr::from((s.owner.ip, port));
    let stop = Arc::<AtomicBool>::default();
    let mut threads = vec![];
    for _ in 0..5 {
        let done = stop.clone();
        threads.push(lab.host()?.inside(move || {
            let mut open: Vec<TcpStream> = vec![];
            while !done.load(Relaxed) {
                open.retain(|c| {
                    let _ = c.set_nonblocking(true);
                    !matches!(c.peek(&mut [0; 1]), Ok(0))
                        && !c.peek(&mut [0; 1]).is_err_and(|e| e.kind() != std::io::ErrorKind::WouldBlock)
                });
                while open.len() < 40 {
                    let Ok(c) = TcpStream::connect_timeout(&target, Duration::from_secs(1)) else { break };
                    open.push(c);
                }
                sleep(Duration::from_millis(50));
            }
        })?);
    }
    sleep(Duration::from_secs(5));
    let result = (|| {
        let downloaded = s.fetch(0, 100)?;
        let (_, updated) = s.spread(100)?;
        Ok(json!({"attackers": 5, "download_seconds": downloaded, "update_seconds": updated}))
    })();
    stop.store(true, Relaxed);
    threads.into_iter().for_each(|t| drop(t.join()));
    s.healthy()?;
    result
}

/// Every node starts in the same second.
fn power_restored(lab: &Lab) -> Outcome<Value> {
    let mut s = Swarm::new(lab, 19, 1 << 20)?;
    s.nodes.clear();
    s.index = s.owner.update(&s.index)?;
    let before: Vec<_> = s.readers.iter().map(Host::traffic).collect::<Outcome<_>>()?;
    let begun = Instant::now();
    s.nodes.push(s.owner.serve()?);
    for r in &s.readers {
        s.nodes.push(r.serve()?);
    }
    let started = round(begun.elapsed().as_secs_f64());
    let (first, last) = converge(&s.readers(), &s.index.index, s.index.seq, 100)?;
    let after = s.readers.iter().zip(before).map(|(r, b)| Ok(r.traffic()?.since(b))).collect::<Outcome<Vec<_>>>()?;
    let bytes = after.iter().map(|t| t.sent()).sum::<u64>() / after.len() as u64;
    s.healthy()?;
    Ok(json!({"nodes": 20, "start_seconds": started, "update_seconds": [first, last], "sent_bytes_per_reader": bytes}))
}

/// Holders come and go while a newcomer downloads.
fn churn(lab: &Lab) -> Outcome<Value> {
    let bytes = 24 << 20;
    let s = Swarm::new(lab, 5, bytes)?;
    for i in 0..4 {
        s.fetch(i, 60)?;
    }
    let Swarm { owner, readers, mut nodes, index, source, .. } = s;
    readers[4].shape("rate 16mbit")?;
    let begun = Instant::now();
    let mut job = readers[4].start_download(&index.index, 1)?;
    let hosts: Vec<_> = std::iter::once(&owner).chain(&readers[..4]).collect();
    let mut crashes = 0;
    while !job.done() {
        check!(begun.elapsed().as_secs() < 120, "no end after {crashes} crashes");
        // One of five is always starting anew.
        let i = crashes % hosts.len();
        nodes.remove(i).crash();
        sleep(Duration::from_millis(900));
        nodes.insert(i, hosts[i].serve()?);
        crashes += 1;
    }
    readers[4].compare(job, &source, 5)?;
    Ok(
        json!({"crashes": crashes, "download_seconds": round(begun.elapsed().as_secs_f64()), "undisturbed_seconds": round(bytes as f64 * 8.0 / 16e6)}),
    )
}

/// A follower of many indexes catches up with all of them.
fn many_indexes(lab: &Lab) -> Outcome<Value> {
    let (owner, reader) = (lab.host()?, lab.host()?);
    let source = lab.payload("note.txt", 500)?;
    let mut all = vec![];
    for i in 0..60 {
        all.push(owner.publish(&format!("Index {i}"), &[&source])?);
    }
    let _owner = owner.serve()?;
    sleep(Duration::from_secs(1));
    let begun = Instant::now();
    for chunk in all.chunks(6) {
        let jobs: Vec<_> = chunk
            .iter()
            .map(|k| reader.start(&["--wait", "2", "follow", &k.index, "--trust", &k.signer]))
            .collect::<Outcome<_>>()?;
        jobs.into_iter().try_for_each(|j| j.finish(60).map(drop))?;
    }
    let followed = round(begun.elapsed().as_secs_f64());
    // The reader is away while everything changes.
    for k in &mut all {
        *k = owner.update(k)?;
    }
    let _reader = reader.serve()?;
    let behind = || -> Outcome<usize> {
        let now = reader.run(&["indexes"])?;
        Ok(now["followed"].as_array().into_iter().flatten().filter(|k| k["seq"] != 1).count())
    };
    let half = wait("half of the updates", 200, || Ok(behind()? <= 30))?;
    let rest = wait("the other updates", 200, || Ok(behind()? == 0))?;
    Ok(json!({"indexes": 60, "follow_seconds": followed, "half_seconds": half, "all_seconds": round(half + rest)}))
}

/// Somebody returns with an old version to a network where everyone else has the new one.
fn newcomer(lab: &Lab) -> Outcome<Value> {
    let mut s = Swarm::new(lab, 24, 1 << 20)?;
    drop(s.nodes.pop());
    let late = s.readers.pop().unwrap();
    s.spread(60)?;
    sleep(Duration::from_secs(20));
    let quiet = late.traffic()?;
    let node = late.serve()?;
    let (_, updated) = converge(&[&late], &s.index.index, s.index.seq, 60)?;
    sleep(Duration::from_secs(4));
    let t = late.traffic()?.since(quiet);
    s.healthy()?;
    drop(node);
    Ok(
        json!({"nodes": 25, "update_seconds": updated, "received": t.udp_in + t.tcp_in, "sent": t.sent(), "udp_received": t.udp_in}),
    )
}

/// What a quiet network costs, and what one update adds.
fn idle(lab: &Lab, count: usize, indexes: usize) -> Outcome<Value> {
    let mut s = Swarm::new(lab, count - 1, 1 << 20)?;
    let note = lab.payload("note.txt", 500)?;
    for i in 1..indexes {
        let k = s.owner.publish(&format!("Index {i}"), &[&note])?;
        let jobs: Vec<_> = s
            .readers
            .iter()
            .map(|r| r.start(&["--wait", "2", "follow", &k.index, "--trust", &k.signer]))
            .collect::<Outcome<_>>()?;
        jobs.into_iter().try_for_each(|j| j.finish(60).map(drop))?;
    }
    sleep(Duration::from_secs(30));
    let all = |s: &Swarm| -> Outcome<Vec<Traffic>> { s.readers.iter().chain([&s.owner]).map(Host::traffic).collect() };
    let since = |s: &Swarm, old: &[Traffic]| -> Outcome<Vec<Traffic>> {
        Ok(all(s)?.into_iter().zip(old).map(|(t, o)| t.since(*o)).collect())
    };
    let cpu: f64 = s.nodes.iter().map(Node::cpu).sum();
    let (before, begun) = (all(&s)?, Instant::now());
    // Identity checks repeat every minute, so measure two of them.
    sleep(Duration::from_secs(120));
    let seconds = begun.elapsed().as_secs_f64();
    let quiet = Traffic::rates(&since(&s, &before)?, seconds);
    let cpu = (s.nodes.iter().map(Node::cpu).sum::<f64>() - cpu) / seconds / s.nodes.len() as f64;
    let (before, begun) = (all(&s)?, Instant::now());
    let (first, last) = s.spread(60)?;
    sleep(Duration::from_secs(10));
    let seconds = begun.elapsed().as_secs_f64();
    let busy = Traffic::rates(&since(&s, &before)?, 1.0);
    let memory = s.nodes.iter().map(Node::memory).sum::<u64>() / s.nodes.len() as u64;
    s.healthy()?;
    Ok(
        json!({"nodes": count, "indexes": indexes, "idle_bytes_per_second": quiet, "idle_cpu": (cpu * 1e4).round() / 1e4,
        "memory_bytes": memory, "update_seconds": [first, last],
        "update_bytes": busy, "update_window_seconds": round(seconds)}),
    )
}
