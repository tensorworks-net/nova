use super::{encode_into, PieceHashes, Torrent, TorrentFile, Value};
use crate::{files::Hash, merkle, protocol::MAX_BLOCK, torrent::MAX_INFO_SIZE};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Debug)]
pub struct Piece {
    pub root: Hash,
    pub height: u8,
    pub size: u32,
}

struct Tree<'a> {
    unit: u64,
    layers: &'a BTreeMap<Vec<u8>, Value>,
    used: HashSet<Hash>,
    files: Vec<TorrentFile>,
    pieces: Vec<Piece>,
    path_bytes: usize,
}

impl Tree<'_> {
    fn visit(&mut self, path: &str, value: &Value) -> Result<(), String> {
        let Value::Dict(children) = value else { return Err("Invalid v2 file tree".into()) };
        if let Some(properties) = children.get(b"".as_slice()) {
            if children.len() != 1 || path.is_empty() {
                return Err("Ambiguous v2 file tree".into());
            }
            return self.file(path, properties);
        }
        if children.is_empty() {
            return Err("Empty v2 directory".into());
        }
        for (component, child) in children {
            let component = std::str::from_utf8(component).map_err(|_| "Non-UTF-8 v2 file path")?;
            if matches!(component, "." | "..") || component.contains(['/', '\\', '\0']) {
                return Err("Invalid v2 path component".into());
            }
            let sep = if path.is_empty() { "" } else { "/" };
            if path.len() + sep.len() + component.len() > 4096 {
                return Err("Oversized v2 path".into());
            }
            self.visit(&format!("{path}{sep}{component}"), child)?;
        }
        Ok(())
    }

    fn file(&mut self, path: &str, properties: &Value) -> Result<(), String> {
        let length =
            properties.get("length").and_then(Value::as_int).filter(|n| *n >= 0).ok_or("Invalid v2 file length")?
                as u64;
        if properties.get("symlink path").is_some()
            || properties.get("attr").and_then(Value::as_str).is_some_and(|s| s.contains(['l', 'p']))
        {
            return Err("Unsupported v2 symlink or padding entry".into());
        }
        self.path_bytes += path.len();
        let count = length.div_ceil(self.unit);
        // Shared piece layers can expand far beyond the input size.
        if self.path_bytes > MAX_INFO_SIZE as usize || count + self.pieces.len() as u64 > MAX_INFO_SIZE / 32 {
            return Err("Oversized v2 file or piece table".into());
        }
        self.files.push(TorrentFile { path: path.into(), length, padding: false });
        let root = properties.get("pieces root");
        if length == 0 {
            return if root.is_none() { Ok(()) } else { Err("Empty v2 file has a pieces root".into()) };
        }
        let root: Hash =
            root.and_then(Value::as_bytes).and_then(|h| h.try_into().ok()).ok_or("Invalid v2 pieces root")?;
        if count == 1 {
            let height = length.div_ceil(merkle::LEAF).next_power_of_two().ilog2() as u8;
            self.pieces.push(Piece { root, height, size: length as u32 });
            return Ok(());
        }
        let layer = self.layers.get(root.as_slice()).and_then(Value::as_bytes).ok_or("Missing v2 piece layer")?;
        let height = (self.unit / merkle::LEAF).ilog2() as u8;
        if layer.len() as u64 != count * 32
            || (self.used.insert(root) && merkle::layer_root(layer, height) != Some(root))
        {
            return Err("Invalid v2 piece layer or file root".into());
        }
        for (i, &root) in layer.as_chunks::<32>().0.iter().enumerate() {
            let size = (length - i as u64 * self.unit).min(self.unit) as u32;
            self.pieces.push(Piece { root, height, size });
        }
        Ok(())
    }
}

pub(super) fn parse(info: &Value, root: &Value) -> Result<Torrent, String> {
    if info.get("meta version").and_then(Value::as_int) != Some(2) {
        return Err("Expected v2 torrent meta version 2".into());
    }
    let unit = info.get("piece length").and_then(Value::as_int).ok_or("Missing v2 piece length")? as u64;
    if !(merkle::LEAF..=MAX_BLOCK).contains(&unit) || !unit.is_power_of_two() {
        return Err("V2 piece length must be a power of two from 16 KiB to 64 MiB".into());
    }
    let Some(layers @ Value::Dict(entries)) = root.get("piece layers") else {
        return Err("Missing v2 piece layers".into());
    };
    let mut tree =
        Tree { unit, layers: entries, used: HashSet::new(), files: Vec::new(), pieces: Vec::new(), path_bytes: 0 };
    tree.visit("", info.get("file tree").ok_or("Missing v2 file tree")?)?;
    if tree.used.len() != entries.len() {
        return Err("Unreferenced v2 piece layer".into());
    }

    let mut descriptor = b"d4:info".to_vec();
    let start = descriptor.len();
    encode_into(info, &mut descriptor);
    let infohash = Sha256::digest(&descriptor[start..]).to_vec();
    descriptor.extend_from_slice(b"12:piece layers");
    encode_into(layers, &mut descriptor);
    descriptor.push(b'e');
    if descriptor.len() as u64 > MAX_INFO_SIZE {
        return Err("Oversized v2 verification data".into());
    }
    let name = info.get("name").and_then(Value::as_str).unwrap_or("torrent");
    Ok(Torrent {
        name: name.into(),
        infohash,
        info: descriptor,
        piece_length: unit,
        pieces: PieceHashes::Merkle(tree.pieces),
        private: super::private(info)?,
        folder: !matches!(tree.files.as_slice(), [file] if file.path == name),
        files: tree.files,
        trackers: super::trackers(root)?,
    })
}
