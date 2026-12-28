mod v2;

use std::collections::BTreeMap;

use sha1::{Digest, Sha1};

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<Value>),
    Dict(BTreeMap<Vec<u8>, Value>),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Dict(d) => d.get(key.as_bytes()),
            _ => None,
        }
    }
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            _ => None,
        }
    }
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Bytes(b) => Some(b),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(self.as_bytes()?).ok()
    }
    pub fn as_list(&self) -> Option<&[Value]> {
        match self {
            Value::List(l) => Some(l),
            _ => None,
        }
    }
}

pub(crate) fn prefix(bytes: &[u8]) -> Result<(Value, usize), String> {
    decode_at(bytes, 0, 0, &mut 1_000_000)
}

pub fn decode(bytes: &[u8]) -> Result<Value, String> {
    let (value, end) = prefix(bytes)?;
    if end != bytes.len() {
        return Err("trailing bytes after the bencoded value".into());
    }
    Ok(value)
}

const MAX_DEPTH: usize = 64;

fn decode_at(bytes: &[u8], pos: usize, depth: usize, remaining: &mut usize) -> Result<(Value, usize), String> {
    *remaining = remaining.checked_sub(1).ok_or("Too many bencode values")?;
    if depth > MAX_DEPTH {
        return Err("bencode nests too deeply".into());
    }
    match bytes.get(pos) {
        None => Err("unexpected end of bencode".into()),
        Some(b'i') => {
            let end = find(bytes, pos + 1, b'e')?;
            let text = std::str::from_utf8(&bytes[pos + 1..end]).map_err(|_| "bad integer")?;
            let value = text.parse::<i64>().map_err(|_| "bad integer")?;
            Ok((Value::Int(value), end + 1))
        }
        Some(b'l') => {
            let mut items = Vec::new();
            let mut at = pos + 1;
            while bytes.get(at) != Some(&b'e') {
                let (item, next) = decode_at(bytes, at, depth + 1, remaining)?;
                items.push(item);
                at = next;
            }
            Ok((Value::List(items), at + 1))
        }
        Some(b'd') => {
            let mut dict = BTreeMap::new();
            let mut at = pos + 1;
            while bytes.get(at) != Some(&b'e') {
                let (key, next) = decode_at(bytes, at, depth + 1, remaining)?;
                let Value::Bytes(key) = key else { return Err("dictionary key is not a string".into()) };
                let (value, next) = decode_at(bytes, next, depth + 1, remaining)?;
                if dict.insert(key, value).is_some() {
                    return Err("duplicate bencode key".into());
                }
                at = next;
            }
            Ok((Value::Dict(dict), at + 1))
        }
        Some(b'0'..=b'9') => {
            let colon = find(bytes, pos, b':')?;
            let len: usize =
                std::str::from_utf8(&bytes[pos..colon]).ok().and_then(|t| t.parse().ok()).ok_or("bad string length")?;
            let start = colon + 1;
            let end = start.checked_add(len).filter(|e| *e <= bytes.len()).ok_or("string runs past the end")?;
            Ok((Value::Bytes(bytes[start..end].to_vec()), end))
        }
        Some(other) => Err(format!("unexpected byte {other:#04x} in bencode")),
    }
}

fn find(bytes: &[u8], from: usize, needle: u8) -> Result<usize, String> {
    bytes[from.min(bytes.len())..]
        .iter()
        .position(|b| *b == needle)
        .map(|i| from + i)
        .ok_or_else(|| "unterminated bencode value".to_string())
}

pub fn encode(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    encode_into(value, &mut out);
    out
}

fn encode_into(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Int(i) => {
            out.push(b'i');
            out.extend_from_slice(i.to_string().as_bytes());
            out.push(b'e');
        }
        Value::Bytes(b) => {
            out.extend_from_slice(b.len().to_string().as_bytes());
            out.push(b':');
            out.extend_from_slice(b);
        }
        Value::List(items) => {
            out.push(b'l');
            for item in items {
                encode_into(item, out);
            }
            out.push(b'e');
        }
        Value::Dict(dict) => {
            out.push(b'd');
            for (key, value) in dict {
                encode_into(&Value::Bytes(key.clone()), out);
                encode_into(value, out);
            }
            out.push(b'e');
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TorrentFile {
    pub path: String,
    pub length: u64,
    /// BEP 47 padding occupies offsets but carries no user data.
    pub padding: bool,
}

#[derive(Debug, Clone)]
pub enum PieceHashes {
    Sha1(Vec<u8>),
    Merkle(Vec<v2::Piece>),
}

#[derive(Debug, Clone)]
pub struct Torrent {
    pub name: String,
    pub infohash: Vec<u8>,
    /// V2 verification also requires the piece layers.
    pub info: Vec<u8>,
    pub piece_length: u64,
    pub pieces: PieceHashes,
    pub private: bool,
    /// False when the torrent is one file with no folder around it.
    pub folder: bool,
    pub files: Vec<TorrentFile>,
    pub trackers: Vec<String>,
}

pub fn infohash(info: &[u8]) -> [u8; 20] {
    Sha1::digest(info).into()
}

/// Hybrids use v1 file numbering.
pub fn parse_torrent(bytes: &[u8]) -> Result<Torrent, String> {
    let root = decode(bytes)?;
    let info = root.get("info").ok_or("torrent has no info dictionary")?;
    if info.get("pieces").is_none() && (info.get("file tree").is_some() || info.get("meta version").is_some()) {
        if encode(&root) != bytes {
            return Err("Noncanonical v2 metainfo".into());
        }
        return v2::parse(info, &root);
    }
    parse_layout(info, &root)
}

pub fn parse_info(bytes: &[u8]) -> Result<Torrent, String> {
    let info = decode(bytes)?;
    let parsed = parse_layout(&info, &Value::Int(0))?;
    if parsed.info != bytes {
        return Err("Noncanonical torrent dictionary".into());
    }
    Ok(parsed)
}

fn parse_layout(info: &Value, root: &Value) -> Result<Torrent, String> {
    let info_bytes = encode(info);
    if info_bytes.len() > 64 * 1024 * 1024 {
        return Err("Oversized torrent info".into());
    }
    let name = info.get("name").and_then(Value::as_str).ok_or("torrent has no name")?.to_string();
    let piece_length =
        info.get("piece length").and_then(Value::as_int).filter(|n| *n > 0).ok_or("bad piece length")? as u64;

    let files = match info.get("files").and_then(Value::as_list) {
        Some(list) => list
            .iter()
            .map(|f| {
                let length =
                    f.get("length").and_then(Value::as_int).filter(|n| *n >= 0).ok_or("bad file length")? as u64;
                let parts: Vec<&str> = f
                    .get("path")
                    .and_then(Value::as_list)
                    .ok_or("file has no path")?
                    .iter()
                    .map(|p| p.as_str().ok_or("file path is not text"))
                    .collect::<Result<_, _>>()?;
                if parts.is_empty() {
                    return Err("file has an empty path".to_string());
                }
                let padding = f.get("attr").and_then(Value::as_str).map(|a| a.contains('p')).unwrap_or(false)
                    || parts[0] == ".pad";
                Ok(TorrentFile { path: parts.join("/"), length, padding })
            })
            .collect::<Result<Vec<_>, String>>()?,
        None => {
            let length = info
                .get("length")
                .and_then(Value::as_int)
                .filter(|n| *n >= 0)
                .ok_or("torrent has neither files nor length")? as u64;
            vec![TorrentFile { path: name.clone(), length, padding: false }]
        }
    };

    let total = files.iter().try_fold(0u64, |n, f| n.checked_add(f.length)).ok_or("Torrent length overflow")?;
    let pieces = info.get("pieces").and_then(Value::as_bytes).ok_or("Invalid torrent hashes")?;
    if !pieces.len().is_multiple_of(20) || (pieces.len() / 20) as u64 != total.div_ceil(piece_length) {
        return Err("Torrent piece count does not match the file sizes".into());
    }
    Ok(Torrent {
        name,
        infohash: infohash(&info_bytes).into(),
        info: info_bytes,
        piece_length,
        pieces: PieceHashes::Sha1(pieces.to_vec()),
        private: private(info)?,
        folder: info.get("files").and_then(Value::as_list).is_some(),
        files,
        trackers: trackers(root)?,
    })
}

fn private(info: &Value) -> Result<bool, String> {
    let private = match info.get("private") {
        None | Some(Value::Int(0)) => false,
        Some(Value::Int(1)) => true,
        _ => return Err("Invalid private flag".into()),
    };
    Ok(private)
}

fn trackers(root: &Value) -> Result<Vec<String>, String> {
    let mut trackers = Vec::new();
    if let Some(list) = root.get("announce-list").and_then(Value::as_list) {
        for tier in list {
            for url in tier.as_list().unwrap_or_default() {
                if let Some(url) = url.as_str() {
                    trackers.push(url.to_string());
                }
            }
        }
    }
    if let Some(url) = root.get("announce").and_then(Value::as_str) {
        if !trackers.iter().any(|t| t == url) {
            trackers.insert(0, url.to_string());
        }
    }

    if trackers.len() > 64 || trackers.iter().any(|u| u.len() > 512) {
        return Err("Torrent tracker list is too large".into());
    }
    Ok(trackers)
}

pub fn torrent_file(info: &[u8], trackers: &[String]) -> Result<Vec<u8>, String> {
    let info_value = decode(info)?;
    let mut root = BTreeMap::new();
    if let Some(first) = trackers.first() {
        root.insert(b"announce".to_vec(), Value::Bytes(first.as_bytes().to_vec()));
        let tiers: Vec<Value> =
            trackers.iter().map(|t| Value::List(vec![Value::Bytes(t.as_bytes().to_vec())])).collect();
        root.insert(b"announce-list".to_vec(), Value::List(tiers));
    }
    root.insert(b"info".to_vec(), info_value);
    Ok(encode(&Value::Dict(root)))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn sample_torrent() -> Vec<u8> {
        let pieces = vec![0xabu8; 40];
        let mut info = BTreeMap::new();
        info.insert(
            b"files".to_vec(),
            Value::List(vec![
                Value::Dict(
                    [
                        (b"length".to_vec(), Value::Int(100)),
                        (
                            b"path".to_vec(),
                            Value::List(vec![Value::Bytes(b"dir".to_vec()), Value::Bytes(b"a.txt".to_vec())]),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                Value::Dict(
                    [
                        (b"attr".to_vec(), Value::Bytes(b"p".to_vec())),
                        (b"length".to_vec(), Value::Int(28)),
                        (
                            b"path".to_vec(),
                            Value::List(vec![Value::Bytes(b".pad".to_vec()), Value::Bytes(b"28".to_vec())]),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                Value::Dict(
                    [
                        (b"length".to_vec(), Value::Int(50)),
                        (b"path".to_vec(), Value::List(vec![Value::Bytes(b"b.bin".to_vec())])),
                    ]
                    .into_iter()
                    .collect(),
                ),
            ]),
        );
        info.insert(b"name".to_vec(), Value::Bytes(b"sample".to_vec()));
        info.insert(b"piece length".to_vec(), Value::Int(128));
        info.insert(b"pieces".to_vec(), Value::Bytes(pieces));
        let mut root = BTreeMap::new();
        root.insert(b"announce".to_vec(), Value::Bytes(b"http://tracker.example/announce".to_vec()));
        root.insert(
            b"announce-list".to_vec(),
            Value::List(vec![
                Value::List(vec![Value::Bytes(b"http://tracker.example/announce".to_vec())]),
                Value::List(vec![Value::Bytes(b"udp://backup.example:6969".to_vec())]),
            ]),
        );
        root.insert(b"info".to_vec(), Value::Dict(info));
        encode(&Value::Dict(root))
    }

    #[test]
    fn decodes_and_reencodes_canonically() {
        let bytes = b"d3:bar4:spam3:fooi42e4:listli1ei-2eee";
        let value = decode(bytes).unwrap();
        assert_eq!(value.get("foo").unwrap().as_int(), Some(42));
        assert_eq!(value.get("bar").unwrap().as_str(), Some("spam"));
        assert_eq!(value.get("list").unwrap().as_list().unwrap().len(), 2);
        assert_eq!(encode(&value), bytes);
        assert_eq!(encode(&decode(b"d3:fooi1e3:bari2ee").unwrap()), b"d3:bari2e3:fooi1ee");
        for bad in [&b"i42"[..], b"5:abc", b"d3:fooe", b"li1e", b"x", b"i42ee", b"d1:ai1ee "] {
            assert!(decode(bad).is_err(), "{bad:?}");
        }
        let deep = vec![b'l'; MAX_DEPTH + 2];
        assert!(decode(&deep).is_err());
    }

    #[test]
    fn parses_a_multi_file_torrent() {
        let bytes = sample_torrent();
        let t = parse_torrent(&bytes).unwrap();
        assert_eq!(t.name, "sample");
        assert!(t.folder);
        assert_eq!(t.piece_length, 128);
        assert_eq!(
            t.files,
            vec![
                TorrentFile { path: "dir/a.txt".into(), length: 100, padding: false },
                TorrentFile { path: ".pad/28".into(), length: 28, padding: true },
                TorrentFile { path: "b.bin".into(), length: 50, padding: false },
            ]
        );
        assert_eq!(t.trackers, vec!["http://tracker.example/announce", "udp://backup.example:6969"]);
        let start = bytes.windows(6).position(|w| w == b"4:info").unwrap() + 6;
        let info_in_file = &bytes[start..bytes.len() - 1];
        assert_eq!(t.info, info_in_file);
        assert_eq!(t.infohash, <[u8; 20]>::from(Sha1::digest(info_in_file)));

        let single =
            b"d8:announce3:x:y4:infod6:lengthi7e4:name5:one.b12:piece lengthi16e6:pieces20:aaaaaaaaaaaaaaaaaaaaee";
        let t = parse_torrent(single).unwrap();
        assert_eq!(t.files, vec![TorrentFile { path: "one.b".into(), length: 7, padding: false }]);
        assert_eq!(t.trackers, vec!["x:y"]);
        assert!(!t.folder);

        let rebuilt = torrent_file(&t.info, &t.trackers).unwrap();
        assert_eq!(parse_torrent(&rebuilt).unwrap().infohash, t.infohash);

        let v2 = b"d4:infod9:file treede4:name1:n12:piece lengthi16eee";
        assert!(parse_torrent(v2).unwrap_err().contains("v2"));
        assert!(parse_torrent(b"d4:infodee").is_err());
        assert!(parse_torrent(b"junk").is_err());
    }
}

#[test]
fn rejects_ambiguous_or_inconsistent_piece_tables() {
    for data in [
        b"d4:infod6:lengthi9e4:name1:x12:piece lengthi8e6:pieces20:aaaaaaaaaaaaaaaaaaaaee".as_slice(),
        b"d4:infod6:lengthi1e4:name1:x12:piece lengthi8e6:pieces1:aee",
        b"d4:infod6:lengthi1e6:lengthi2e4:name1:x12:piece lengthi8e6:pieces20:aaaaaaaaaaaaaaaaaaaaee",
    ] {
        assert!(parse_torrent(data).is_err());
    }
}
