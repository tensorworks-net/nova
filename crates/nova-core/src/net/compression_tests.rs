//! What goes over the wire, between real peers on one device.
use super::*;
use crate::files::{encoded, hash_bytes, RANGE_BYTES};
use crate::{extensions, Nova};
use std::sync::atomic::Ordering::Relaxed;

const MIB: usize = RANGE_BYTES as usize;

fn text(len: usize) -> Vec<u8> {
    (0..).flat_map(|i: u64| format!("line {i} of {}\n", i * i % 977).into_bytes()).take(len).collect()
}
fn noise(len: usize) -> Vec<u8> {
    let mut data = vec![0; len];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut data);
    data
}

/// One request as a peer sends it, and the codec and payload of the reply.
fn ask(channel: &mut Channel, key: &Hash, start: u64, length: u64, body: &[u8]) -> (u8, Vec<u8>) {
    let request = [key.as_slice(), &start.to_be_bytes(), &length.to_be_bytes(), body].concat();
    channel.send(&request, None).unwrap();
    let mut prefix = [0; 4];
    channel.recv(&mut prefix, None).unwrap();
    let len = u32::from_be_bytes([0, prefix[1], prefix[2], prefix[3]]) as usize;
    let mut payload = vec![0; len];
    channel.recv(&mut payload, None).unwrap();
    (prefix[0], payload)
}

fn node() -> (tempfile::TempDir, Nova) {
    let dir = tempfile::tempdir().unwrap();
    let node = Nova::open(dir.path()).unwrap();
    (dir, node)
}
fn channel(node: &Nova, server: &Server) -> Channel {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, server.port));
    connect_for(&node.files, addr.into(), None).unwrap().channel
}
const ZSTD: u64 = (compression::ACCEPTED as u64) << 56;

#[test]
fn readers_choose_whether_and_the_sender_chooses_when() {
    let (_dir, node) = node();
    let (data, random) = (text(MIB), noise(MIB));
    let (soft, _) = node.files.import_bytes(&data).unwrap();
    let (hard, _) = node.files.import_bytes(&random).unwrap();
    let server = node.serve_direct().unwrap();
    let mut line = channel(&node, &server);
    let proof = encoded(&data).unwrap();
    let whole = RANGE_BYTES;

    assert_eq!(ask(&mut line, &soft, 0, whole, &[]), (0, proof.clone()), "nothing was accepted");
    // Codecs that this device does not have
    assert_eq!(ask(&mut line, &soft, 0, whole | 0xfe << 56, &[]).0, 0);
    let (codec, packed) = ask(&mut line, &soft, 0, whole | ZSTD, &[]);
    assert!(codec == compression::ZSTD && packed.len() < proof.len() / 4);
    assert_eq!(compression::unpack(codec, packed.clone(), MAX_ENCODED).unwrap(), proof);
    assert!(compression::unpack(codec, packed, 1000).is_err(), "no more than was asked for");
    assert_eq!(ask(&mut line, &hard, 0, whole | ZSTD, &[]), (0, encoded(&random).unwrap()), "nothing to gain");
    let (codec, packed) = ask(&mut line, &soft, 0, ZSTD, &[]);
    assert_eq!(codec, compression::ZSTD, "whole objects too");
    assert_eq!(compression::unpack(codec, packed, MAX_ENCODED + 8).unwrap()[8..], proof);
    // A line of terabytes per second
    assert_eq!(ask(&mut line, &soft, 0, whole | ZSTD | 255 << 48, &[]).0, 0);
    assert_eq!(ask(&mut line, &soft, 0, whole | ZSTD | 80 << 48, &[]).0, compression::ZSTD, "1 MB/s");
    node.set_compression(false).unwrap();
    assert_eq!(ask(&mut line, &soft, 0, whole | ZSTD, &[]).0, 0, "this side has it off");
}

#[test]
fn any_mix_of_settings_delivers_the_same_bytes() {
    for (sends, takes) in [(true, true), (true, false), (false, true), (false, false)] {
        let ((_a, holder), (_b, reader)) = (node(), node());
        let data = text(3 * MIB + 4321);
        let (root, size) = holder.files.import_bytes(&data).unwrap();
        holder.set_compression(sends).unwrap();
        reader.set_compression(takes).unwrap();
        let server = holder.serve_direct().unwrap();
        let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, server.port));
        let mut fetcher = Fetcher::new(reader.files.clone(), vec![peer.into()]);
        let path = reader.files.fetch(&mut fetcher, &root, size, &mut |_| ()).unwrap();
        assert!(std::fs::read(path).unwrap() == data, "{sends} {takes}");
    }
}

/// Answers every request with the same bytes.
fn liar(reply: Vec<u8>) -> SocketAddr {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        let dir = tempfile::tempdir().unwrap();
        let identity = Nova::open(dir.path()).unwrap().serve_direct().unwrap().identity.clone();
        for stream in listener.incoming().flatten() {
            let mut channel = Channel::accept(Wire::Tcp(stream)).unwrap();
            let session = channel.id();
            channel.send(&identity.proof(Role::Server, &session), None).unwrap();
            channel.recv(&mut [0; PROOF], None).unwrap();
            while channel.recv(&mut [0; 48], None).is_ok() && channel.send(&reply, None).is_ok() {}
        }
    });
    addr
}

#[test]
fn bad_payloads_are_refused_and_other_peers_asked() {
    let ((_a, holder), (_b, reader)) = (node(), node());
    let data = text(MIB);
    let (root, size) = holder.files.import_bytes(&data).unwrap();
    let server = holder.serve_direct().unwrap();
    let good = SocketAddr::from((Ipv4Addr::LOCALHOST, server.port));
    let reply = |codec: u8, payload: &[u8]| {
        [((u32::from(codec) << 24) | payload.len() as u32).to_be_bytes().as_slice(), payload].concat()
    };
    let bomb = zstd::bulk::compress(&vec![0; 256 * MIB], 1).unwrap();
    assert!(bomb.len() < MIB);
    let wrong = zstd::bulk::compress(&encoded(&text(MIB - 1)).unwrap(), 3).unwrap();
    let whole = zstd::bulk::compress(&encoded(&data).unwrap(), 3).unwrap();
    let cut = &whole[..whole.len() / 2];
    let unsized_frame = zstd::stream::encode_all(encoded(&data).unwrap().as_slice(), 3).unwrap();
    for (name, bad) in [
        ("a bomb", reply(1, &bomb)),
        ("other contents", reply(1, &wrong)),
        ("a cut frame", reply(1, cut)),
        ("no frame", reply(1, b"plain")),
        ("an unknown size", reply(1, &unsized_frame)),
        ("more than a frame", reply(1, &[whole.as_slice(), &whole].concat())),
        ("an unknown codec", reply(9, &whole)),
        ("too long", vec![0, 255, 255, 255]),
    ] {
        let peer = Endpoint::from(liar(bad));
        let mut fetcher = Fetcher::new(reader.files.clone(), vec![peer]);
        assert!(fetcher.chunk(&root, size, 0).is_err(), "{name}");
        assert!(fetcher.connections.is_empty(), "{name}");
        fetcher.set_sources(vec![peer, good.into()]);
        assert!(fetcher.chunk(&root, size, 0).unwrap().1 == data, "{name}");
    }
}

fn objects(node: &Nova, n: usize, of: impl Fn(usize) -> Vec<u8>) -> Vec<(Hash, Vec<u8>)> {
    let object = |i| {
        let data = of(i);
        (node.files.import_bytes(&data).unwrap().0, data)
    };
    (0..n).map(object).collect()
}
fn record(i: usize) -> Vec<u8> {
    format!("{{\"name\":\"record {i}\",\"kind\":\"example\",\"text\":\"{}\"}}", "some words ".repeat(i % 40))
        .into_bytes()
}

#[test]
fn small_objects_travel_together() {
    let ((_a, holder), (_b, other), (_c, reader)) = (node(), node(), node());
    let all = objects(&holder, 3000, record);
    let server = holder.serve_direct().unwrap();
    // The first peer has every third one, and then nobody has the last.
    for (_, data) in all.iter().step_by(3) {
        other.files.import_bytes(data).unwrap();
    }
    let second = other.serve_direct().unwrap();
    let missing = hash_bytes(b"nobody has this");
    let at = |server: &Server| Endpoint::from(SocketAddr::from((Ipv4Addr::LOCALHOST, server.port)));
    let mut fetcher = Fetcher::new(reader.files.clone(), vec![at(&second), at(&server)]);
    let names = all.iter().map(|(hash, _)| *hash).chain([missing]);
    fetcher.read_ahead(names.map(|hash| (hash, 500)));
    let before = crate::scale::BATCH.load(Relaxed);
    for (hash, data) in &all {
        assert_eq!(fetcher.block(hash).as_ref(), Ok(data));
        assert!(fetcher.last_source.is_some());
    }
    assert!(fetcher.block(&missing).is_err());
    let requests = crate::scale::BATCH.load(Relaxed) - before;
    assert!((2..60).contains(&requests), "{requests} requests for 3,000 objects at two peers");
    assert!(fetcher.ahead.ready.is_empty());
}

#[test]
fn bytes_that_come_with_the_prefix_do_not_count_for_the_pace() {
    let (_dir, reader) = node();
    // Frames hold 65,519 bytes, so most of the first reply arrives with its prefix.
    for (len, known) in [(70_000, false), (200_000, true)] {
        let peer = Endpoint::from(liar([(len as u32).to_be_bytes().as_slice(), &vec![1; len]].concat()));
        let mut fetcher = Fetcher::new(reader.files.clone(), vec![peer]);
        assert_eq!(fetcher.exchange(peer, vec![0; 48], MAX_ENCODED).unwrap().len(), len);
        assert_eq!(fetcher.connections[&peer].taker.pace() != 0, known, "{len}");
    }
}

#[test]
fn batches_stay_within_their_bounds() {
    let (_dir, node) = node();
    let big = objects(&node, 6, |i| vec![i as u8; 400_000]);
    let empty = objects(&node, 1, |_| vec![]);
    let server = node.serve_direct().unwrap();
    let mut line = channel(&node, &server);
    let list = |hashes: &[Hash]| hashes.concat();
    let hashes: Vec<_> = big.iter().chain(&empty).map(|(hash, _)| *hash).collect();
    let batch = |line: &mut Channel, body: &[u8]| ask(line, &[0; 32], BATCH, body.len() as u64, body);

    let (_, reply) = batch(&mut line, &list(&hashes));
    assert_eq!(reply.len(), 2 * 400_004, "as many as fit");
    let (_, reply) = batch(&mut line, &list(&[[7; 32], hashes[6], hashes[0]]));
    assert_eq!(reply[..8], [255, 255, 255, 255, 0, 0, 0, 0], "one is absent and one is empty");
    assert_eq!(reply.len(), 12 + 400_000);
    for length in [0u64, 31, 48, 16416] {
        let mut line = channel(&node, &server);
        line.send(&[[0; 32].as_slice(), &BATCH.to_be_bytes(), &length.to_be_bytes()].concat(), None).unwrap();
        assert!(line.recv(&mut [0; 4], None).is_err(), "{length} bytes");
    }

    // A reader asks again for what did not fit.
    let (_b, reader) = self::node();
    let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, server.port));
    let mut fetcher = Fetcher::new(reader.files.clone(), vec![peer.into()]);
    fetcher.read_ahead(hashes.iter().map(|hash| (*hash, 10)));
    for (hash, data) in big.iter().chain(&empty) {
        assert!(fetcher.block(hash).as_ref() == Ok(data));
    }
}

#[test]
fn a_false_object_in_a_batch_is_not_taken() {
    let ((_a, holder), (_b, reader)) = (node(), node());
    let all = objects(&holder, 5, record);
    let server = holder.serve_direct().unwrap();
    let mut body = vec![];
    for (_, data) in &all {
        body.extend((data.len() as u32).to_be_bytes());
        body.extend(data);
    }
    *body.last_mut().unwrap() ^= 1;
    let reply = [(body.len() as u32).to_be_bytes().as_slice(), &body].concat();
    let (bad, good) = (liar(reply), SocketAddr::from((Ipv4Addr::LOCALHOST, server.port)));
    let mut fetcher = Fetcher::new(reader.files.clone(), vec![bad.into(), good.into()]);
    fetcher.read_ahead(all.iter().map(|(hash, _)| (*hash, 100)));
    for (hash, data) in &all {
        assert_eq!(fetcher.block(hash).as_ref(), Ok(data));
    }
    assert_eq!(fetcher.peers[0], good.into(), "it is asked last from now on");
}

#[test]
fn settings_from_before_compression_have_it_on() {
    let (dir, node) = node();
    assert!(node.compression().unwrap());
    let old = serde_json::json!({"estimate_peers": false, "bandwidth": {"download": 100_000}});
    let settings: extensions::Settings = serde_json::from_value(old).unwrap();
    assert!(settings.compression && !settings.estimate_peers);
    node.set_compression(false).unwrap();
    assert!(!Nova::open(dir.path()).unwrap().compression().unwrap());
}
