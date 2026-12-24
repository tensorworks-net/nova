//! A read-only Bitswap 1.2 provider for the exact raw CIDs advertised on
//! Amino. Never expose arbitrary files, catalog pages, or private stores.
use super::*;
use asynchronous_codec::Framed;
use futures::{SinkExt, StreamExt};
use prost::Message;

pub(super) const PROTOCOL: StreamProtocol = StreamProtocol::new("/ipfs/bitswap/1.2.0");
pub(super) const DESCRIPTOR: &[u8] = b"Nova public index discovery v2\nTransport: /nova/blocks/2.0.0\nIndex: CIDv1 raw BLAKE3-256 of the signed genesis manifest\nVersion: CIDv1 raw BLAKE3-256 of the signed version manifest\n";
const PREFIX: [u8; 4] = [1, 0x55, 0x1e, 32];
const MAX: usize = 128 * 1024;

#[derive(Message)]
struct Request {
    #[prost(message, optional, tag = "1")]
    wants: Option<Wants>,
}
#[derive(Message)]
struct Wants {
    #[prost(message, repeated, tag = "1")]
    entries: Vec<Entry>,
}
#[derive(Message)]
struct Entry {
    #[prost(bytes, tag = "1")]
    cid: Vec<u8>,
    #[prost(bool, tag = "3")]
    cancel: bool,
    #[prost(int32, tag = "4")]
    kind: i32,
    #[prost(bool, tag = "5")]
    negative: bool,
}
#[derive(Message)]
struct Reply {
    #[prost(message, repeated, tag = "3")]
    blocks: Vec<Block>,
    #[prost(message, repeated, tag = "4")]
    presence: Vec<Presence>,
}
#[derive(Message)]
struct Block {
    #[prost(bytes, tag = "1")]
    prefix: Vec<u8>,
    #[prost(bytes, tag = "2")]
    data: Vec<u8>,
}
#[derive(Message, PartialEq)]
struct Presence {
    #[prost(bytes, tag = "1")]
    cid: Vec<u8>,
    #[prost(int32, tag = "2")]
    missing: i32,
}

fn block(files: &FileStore, cid: &[u8]) -> Option<Vec<u8>> {
    let hash: Hash = cid.strip_prefix(&PREFIX)?.try_into().ok()?;
    if hash == crate::files::hash_bytes(DESCRIPTOR) {
        return Some(DESCRIPTOR.to_vec());
    }
    if !files.heads.snapshot().versions.values().any(|v| hash == v.dataset || hash == v.hash)
        || files.size(&hash).ok()?? > MAX as u64
    {
        return None;
    }
    let bytes = files.get(&hash).ok()??;
    let manifest = crate::index::Manifest::decode(&bytes).ok()?;
    files.admits(&manifest).ok()?;
    (crate::files::hash_bytes(&bytes) == hash).then_some(bytes)
}

fn answer(files: &FileStore, request: Request) -> Option<Reply> {
    if files.peering.is_some() || crate::access::private_only(files.base()) {
        return None;
    }
    let mut reply = Reply::default();
    let mut seen = HashSet::new();
    for entry in request.wants?.entries.into_iter().take(32) {
        if entry.cancel || entry.cid.len() > 100 || !seen.insert(entry.cid.clone()) {
            continue;
        }
        match block(files, &entry.cid) {
            Some(data) if entry.kind == 0 => reply.blocks.push(Block { prefix: PREFIX.to_vec(), data }),
            Some(_) if entry.kind == 1 => reply.presence.push(Presence { cid: entry.cid, missing: 0 }),
            None if entry.negative => reply.presence.push(Presence { cid: entry.cid, missing: 1 }),
            _ => (),
        }
        if reply.encoded_len() >= MAX {
            break;
        }
    }
    (!reply.blocks.is_empty() || !reply.presence.is_empty()).then_some(reply)
}

pub(super) async fn serve(
    files: FileStore,
    mut control: libp2p_stream::Control,
    peer: PeerId,
    stream: libp2p::swarm::Stream,
) {
    // Bitswap uses a separate outbound stream for responses.
    let work = async {
        let mut requests = Framed::new(stream, prost_codec::Codec::<Request>::new(MAX));
        let mut replies = None;
        while let Some(Ok(request)) = requests.next().await {
            let store = files.clone();
            let Ok(Some(response)) = tokio::task::spawn_blocking(move || answer(&store, request)).await else {
                continue;
            };
            let limits = crate::throttle::Limits::of(files.base());
            let wait = limits.up().spend(response.encoded_len());
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
            if replies.is_none() {
                let Ok(stream) = control.open_stream(peer, PROTOCOL).await else { break };
                replies = Some(Framed::new(stream, prost_codec::Codec::<Reply>::new(2 * MAX)));
            }
            if replies.as_mut().unwrap().send(response).await.is_err() {
                break;
            }
        }
        if let Some(mut replies) = replies {
            let _ = replies.close().await;
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(15), work).await;
}

#[cfg(test)]
pub(super) async fn check_provider(mut control: libp2p_stream::Control, peer: PeerId, version: Hash, unlisted: Hash) {
    let mut incoming = control.accept(PROTOCOL).unwrap();
    let stream = control.open_stream(peer, PROTOCOL).await.unwrap();
    let mut client = Framed::new(stream, prost_codec::Codec::<Request>::new(MAX));
    let entries = [crate::files::hash_bytes(DESCRIPTOR), version, unlisted]
        .into_iter()
        .map(|hash| Entry { cid: [PREFIX.as_slice(), &hash].concat(), negative: true, ..Default::default() })
        .collect();
    client.send(Request { wants: Some(Wants { entries }) }).await.unwrap();
    let (from, stream) = incoming.next().await.unwrap();
    assert_eq!(from, peer);
    let reply = Framed::new(stream, prost_codec::Codec::<Reply>::new(MAX)).next().await.unwrap().unwrap();
    assert_eq!(reply.blocks.len(), 2);
    assert_eq!(reply.blocks[0].data, DESCRIPTOR);
    assert_eq!(reply.blocks[1].prefix, PREFIX);
    assert_eq!(crate::files::hash_bytes(&reply.blocks[1].data), version);
    assert_eq!(reply.presence, [Presence { cid: [PREFIX.as_slice(), &unlisted].concat(), missing: 1 }]);
}
