use super::*;
use crate::{files::FileStore, net::Server};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};

const MB: usize = 1 << 20;

fn store(dir: &tempfile::TempDir, name: &str) -> FileStore {
    FileStore::open(&dir.path().join(name).join("files")).unwrap()
}
/// These tests depend on how long ranges take, so nothing may shrink them.
fn data(ranges: usize) -> Vec<u8> {
    let mut data = vec![0; ranges * MB - 5000];
    blake3::Hasher::new().finalize_xof().fill(&mut data);
    data
}
fn at(server: &Server) -> Endpoint {
    SocketAddr::from((Ipv4Addr::LOCALHOST, server.port)).into()
}

/// Download with the given view of who is online, and return the bytes and how often each range was started.
fn get(
    files: &FileStore,
    root: &Hash,
    size: usize,
    peers: &(dyn Fn() -> Vec<Endpoint> + Sync),
    mut each: impl FnMut(usize),
) -> Result<Vec<u8>, String> {
    let mut out = vec![];
    let cancel = DownloadCancel::new();
    let fetcher = |peers| Fetcher::new(files.clone(), peers);
    let events = Mutex::new(HashSet::new());
    let update = |offset, event| {
        if let Event::Received(true) = event {
            assert!(events.lock().unwrap().insert(offset), "{offset} counted twice");
        }
    };
    let lanes = Lanes { root, size: size as u64, cancel: &cancel, peers, fetcher: &fetcher, update: &update };
    lanes.run(0, false, |bytes| {
        out.extend_from_slice(bytes);
        each(out.len());
        Ok(())
    })?;
    Ok(out)
}

/// Pass data on to a server at a limited pace, in bytes per second.
fn slowed(server: &Server, pace: usize) -> Endpoint {
    metered(server, pace, Arc::default())
}

fn metered(server: &Server, pace: usize, sent: Arc<AtomicUsize>) -> Endpoint {
    use std::io::{Read, Write};
    let (listener, port) = (TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(), server.port);
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for mut near in listener.incoming().flatten() {
            let mut far = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            let (mut from, mut into) = (near.try_clone().unwrap(), far.try_clone().unwrap());
            std::thread::spawn(move || std::io::copy(&mut from, &mut into));
            let sent = sent.clone();
            std::thread::spawn(move || {
                let mut buf = vec![0; pace / 20];
                while let Ok(n @ 1..) = far.read(&mut buf) {
                    if near.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    sent.fetch_add(n, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
        }
    });
    addr.into()
}

#[test]
fn a_slow_or_silent_peer_does_not_hold_up_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = data(24);
    let holder = store(&dir, "holder");
    let (root, _) = holder.import_bytes(&bytes).unwrap();
    let server = Server::start(holder).unwrap();
    let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let peers = vec![slowed(&server, 100_000), at(&server), silent.local_addr().unwrap().into()];
    let begun = Instant::now();
    let got = get(&store(&dir, "reader"), &root, bytes.len(), &|| peers.clone(), |_| ()).unwrap();
    assert!(got == bytes);
    // One range takes the slow peer ten seconds.
    assert!(begun.elapsed() < Duration::from_secs(7), "{:?}", begun.elapsed());
}

#[test]
fn lanes_that_start_with_slow_peers_find_the_fast_one() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = data(24);
    let holder = store(&dir, "holder");
    let (root, _) = holder.import_bytes(&bytes).unwrap();
    let server = Server::start(holder).unwrap();
    let sent = Arc::new(AtomicUsize::new(0));
    let peers = vec![metered(&server, 200_000, sent.clone()), metered(&server, 200_000, sent.clone()), at(&server)];
    let got = get(&store(&dir, "reader"), &root, bytes.len(), &|| peers.clone(), |_| ()).unwrap();
    assert!(got == bytes);
    // Measure the share actually served by the slow peers, independent of host load.
    let slow = sent.load(Ordering::Relaxed);
    assert!(slow < bytes.len() / 4, "slow peers sent {slow} bytes");
}

#[test]
fn a_download_outlasts_the_restart_of_its_only_holder() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = data(20);
    let holder = store(&dir, "holder");
    let (root, _) = holder.import_bytes(&bytes).unwrap();
    let server = Mutex::new(Some(Server::start(holder.clone()).unwrap()));
    let peers = || server.lock().unwrap().iter().map(at).collect();
    let mut restarted = false;
    let got = std::thread::scope(|scope| {
        get(&store(&dir, "reader"), &root, bytes.len(), &peers, |saved| {
            if saved >= 4 * MB && !restarted {
                restarted = true;
                let old = server.lock().unwrap().take().unwrap();
                old.slots.close();
                drop(old);
                let (server, holder) = (&server, holder.clone());
                scope.spawn(move || {
                    std::thread::sleep(Duration::from_secs(1));
                    *server.lock().unwrap() = Some(Server::start(holder).unwrap());
                });
            }
        })
    });
    assert!(restarted && got.unwrap() == bytes);
}

#[test]
fn a_file_that_nobody_has_fails_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(store(&dir, "holder")).unwrap();
    let begun = Instant::now();
    let error = get(&store(&dir, "reader"), &[7; 32], 9 * MB, &|| vec![at(&server)], |_| ()).unwrap_err();
    assert!(error.starts_with("Missing or damaged range at"), "{error}");
    assert!(get(&store(&dir, "other"), &[7; 32], MB, &Vec::new, |_| ()).is_err());
    assert!(begun.elapsed() < Duration::from_secs(1), "{:?}", begun.elapsed());
    // The retry window starts after the first failed dial. A final dial
    // can straddle its end. Windows may use the full timeout on a closed port.
    let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap();
    let third = store(&dir, "third");
    let start = Instant::now();
    assert!(get(&third, &[7; 32], MB, &|| vec![closed.into()], |_| ()).is_err());
    let elapsed = start.elapsed();
    let limit = DOUBT + 2 * crate::net::CONNECT_TIMEOUT + Duration::from_secs(4);
    assert!((DOUBT..limit).contains(&elapsed), "{elapsed:?}");
}

#[test]
fn ranges_ahead_of_a_missing_one_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = data(3);
    let holder = store(&dir, "holder");
    let (root, _) = holder.import_bytes(&bytes).unwrap();
    // The second range is damaged, which the holder says at once while the first is still on its way.
    let mut damaged = bytes.clone();
    damaged[MB + 7] ^= 1;
    std::fs::write(holder.path(&root), damaged).unwrap();
    let server = Server::start(holder).unwrap();
    let (slow, mut saved) = (slowed(&server, 1_000_000), 0);
    let begun = Instant::now();
    let error = get(&store(&dir, "reader"), &root, bytes.len(), &|| vec![slow], |n| saved = n).unwrap_err();
    assert_eq!((error.as_str(), saved), ("Missing or damaged range at 1048576", MB));
    assert!(begun.elapsed() < Duration::from_secs(5), "{:?}", begun.elapsed());
}

#[test]
fn cancelling_and_a_full_disk_end_every_lane() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = data(12);
    let holder = store(&dir, "holder");
    let (root, _) = holder.import_bytes(&bytes).unwrap();
    let server = Server::start(holder).unwrap();
    let slow = slowed(&server, 200_000);
    let files = store(&dir, "reader");
    let run = |cancel: &DownloadCancel, peer: Endpoint, save: &mut dyn FnMut(&[u8]) -> Result<(), String>| {
        let fetcher = |peers| Fetcher::new(files.clone(), peers);
        let peers = || vec![peer];
        let size = bytes.len() as u64;
        Lanes { root: &root, size, cancel, peers: &peers, fetcher: &fetcher, update: &|_, _| () }.run(0, false, save)
    };
    let begun = Instant::now();
    let cancel = DownloadCancel::new();
    let later = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        later.cancel();
    });
    assert_eq!(run(&cancel, slow, &mut |_| Ok(())).unwrap_err(), DOWNLOAD_CANCELLED);
    let full = run(&DownloadCancel::new(), at(&server), &mut |_| Err("No space left".into()));
    assert_eq!(full.unwrap_err(), "No space left");
    assert!(begun.elapsed() < Duration::from_secs(3), "{:?}", begun.elapsed());
}

#[test]
fn lanes_follow_what_the_line_can_carry() {
    let settle = |rate: fn(usize) -> f64| {
        let mut board = Board { lanes: 2, ..Default::default() };
        for _ in 0..12 {
            let n = board.lanes;
            // Pretend that the ranges of this trial arrived at the given total rate.
            let took = Duration::from_secs_f64(n as f64 / rate(n));
            for _ in 0..n {
                if let Some(trial) = &mut board.trial {
                    trial.since = Instant::now() - took;
                }
                board.tune(took);
            }
        }
        board.lanes
    };
    assert_eq!(settle(|_| 10.), LANES, "a fast line");
    assert_eq!(settle(|n| n as f64 * 0.05), MOST, "distance limits each connection");
    assert_eq!(settle(|_| 0.06), 2, "the line is full");
    assert_eq!(settle(|_| 0.01), 1, "it hardly carries one");
}

#[test]
fn pieces_survive_connections_that_keep_breaking() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let bytes = data(3);
    let holder = store(&dir, "holder");
    let (root, _) = holder.import_bytes(&bytes).unwrap();
    let server = Server::start(holder).unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let (peer, port) = (listener.local_addr().unwrap(), server.port);
    let passed = Arc::<Mutex<usize>>::default();
    let total = passed.clone();
    std::thread::spawn(move || {
        for mut near in listener.incoming().flatten() {
            let mut far = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            let (mut from, mut into) = (near.try_clone().unwrap(), far.try_clone().unwrap());
            std::thread::spawn(move || std::io::copy(&mut from, &mut into));
            let total = total.clone();
            std::thread::spawn(move || {
                let (mut buf, mut left) = (vec![0; 10_000], 300_000);
                while let Ok(n @ 1..) = far.read(&mut buf) {
                    if n > left || near.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    left -= n;
                    *total.lock().unwrap() += n;
                }
                let _ = (near.shutdown(std::net::Shutdown::Both), far.shutdown(std::net::Shutdown::Both));
            });
        }
    });
    let got = get(&store(&dir, "reader"), &root, bytes.len(), &|| vec![peer.into()], |_| ()).unwrap();
    assert!(got == bytes);
    let passed = *passed.lock().unwrap();
    assert!(passed < 2 * bytes.len(), "{passed}");
}
