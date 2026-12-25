use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;
use serde_json::{Map, Value};

use crate::files::{FetchError, Hash};
use crate::index::{FileEntry, Folder, NewFile};

pub const FILE: u8 = 4;

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Torrent(TorrentSource),
    #[serde(rename = "torrent_v2")]
    TorrentV2(TorrentSource),
    /// The entry is another index.
    Index(IndexSource),
    Usenet(crate::mirrors::Mirrors),
    Mirrors(crate::mirrors::Mirrors),
    /// Preserve access to indexes with unsupported source types.
    #[serde(skip)]
    Unknown {
        kind: String,
    },
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct TorrentSource {
    /// Absent when the source covers a whole folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<u64>,
    /// Hash the exact info dictionary with SHA-1 for v1 or SHA-256 for v2.
    pub infohash: ByteBuf,
    pub trackers: Vec<String>,
    pub info_root: ByteBuf,
    pub info_size: u64,
}

/// A public index, by its permanent ID and a version to start from.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct IndexSource {
    pub id: ByteBuf,
    pub version: ByteBuf,
}

impl TorrentSource {
    pub fn file(&self) -> Result<u64, String> {
        self.file.ok_or_else(|| "The torrent source names no file".into())
    }
}

impl Source {
    pub fn torrent(&self) -> Option<&TorrentSource> {
        match self {
            Self::Torrent(t) | Self::TorrentV2(t) => Some(t),
            Self::Usenet(m) | Self::Mirrors(m) => m.torrent.as_ref(),
            _ => None,
        }
    }

    pub(crate) fn torrent_mut(&mut self) -> Option<&mut TorrentSource> {
        match self {
            Self::Torrent(t) | Self::TorrentV2(t) => Some(t),
            Self::Usenet(m) | Self::Mirrors(m) => m.torrent.as_mut(),
            _ => None,
        }
    }

    pub fn is_folder(&self) -> bool {
        self.torrent().is_some_and(|t| t.file.is_none())
    }

    pub fn extension(&self) -> &'static str {
        match self {
            Source::Torrent(_) | Source::TorrentV2(_) => crate::extensions::BITTORRENT,
            Source::Usenet(_) => crate::USENET,
            Source::Mirrors(m) if !m.maps.is_empty() => crate::USENET,
            Source::Mirrors(_) => "",
            Source::Index(_) | Source::Unknown { .. } => "",
        }
    }

    pub fn validate(&self, folder: bool) -> Result<(), FetchError> {
        match self {
            Source::Torrent(t) | Source::TorrentV2(t) => {
                if t.file.is_some() == folder {
                    return Err(FetchError::Corrupt("torrent source must name a file or cover a folder".into()));
                }
                let len = if matches!(self, Self::TorrentV2(_)) { 32 } else { 20 };
                if t.infohash.len() != len {
                    return Err(FetchError::Corrupt(format!("torrent infohash is not {len} bytes")));
                }
                if t.info_root.len() != 32 {
                    return Err(FetchError::Corrupt("torrent info root is not 32 bytes".into()));
                }
                if t.trackers.len() > 64 || t.trackers.iter().any(|u| u.len() > 512) {
                    return Err(FetchError::Corrupt("torrent tracker list is too large".into()));
                }
                Ok(())
            }
            Source::Usenet(m) | Source::Mirrors(m) => {
                if matches!(self, Source::Usenet(_)) != m.links.is_empty() {
                    return Err(FetchError::Corrupt("Invalid mirror tag".into()));
                }
                m.validate(folder)
            }
            Source::Index(i) if folder || i.id.len() != 32 || i.version.len() != 32 => {
                Err(FetchError::Corrupt("invalid index entry".into()))
            }
            Source::Index(_) | Source::Unknown { .. } => Ok(()),
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Source::Torrent(t) | Source::TorrentV2(t) => serde_json::json!({
                "kind": if matches!(self, Self::TorrentV2(_)) { "torrent_v2" } else { "torrent" },
                "file": t.file,
                "infohash": hex::encode(&t.infohash),
                "trackers": t.trackers,
                "info_root": hex::encode(&t.info_root),
                "info_size": t.info_size,
            }),
            Source::Mirrors(m) => serde_json::json!({"kind":"mirrors","mirrors":m}),
            Source::Usenet(m) => serde_json::json!({"kind":"usenet","mirrors":m}),
            Source::Index(i) => serde_json::json!({
                "kind": "index",
                "index_id": hex::encode(&i.id),
                "version": hex::encode(&i.version),
            }),
            Source::Unknown { kind } => serde_json::json!({ "kind": kind }),
        }
    }

    pub fn from_json(value: &Value) -> Result<Self, String> {
        let kind = value.get("kind").and_then(Value::as_str).ok_or("source has no kind")?;
        match kind {
            "torrent" | "torrent_v2" => {
                let v2 = kind == "torrent_v2";
                let hex_field = |key: &str, len: usize| -> Result<ByteBuf, String> {
                    let text =
                        value.get(key).and_then(Value::as_str).ok_or_else(|| format!("torrent source has no {key}"))?;
                    let bytes = hex::decode(text).map_err(|_| format!("torrent source {key} is not hex"))?;
                    if bytes.len() != len {
                        return Err(format!("torrent source {key} is not {len} bytes"));
                    }
                    Ok(ByteBuf::from(bytes))
                };
                let source = TorrentSource {
                    file: match value.get("file") {
                        None | Some(Value::Null) => None,
                        Some(n) => Some(n.as_u64().ok_or("torrent source has a bad file index")?),
                    },
                    infohash: hex_field("infohash", if v2 { 32 } else { 20 })?,
                    trackers: value
                        .get("trackers")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                        .unwrap_or_default(),
                    info_root: hex_field("info_root", 32)?,
                    info_size: value
                        .get("info_size")
                        .and_then(Value::as_u64)
                        .ok_or("torrent source has no info size")?,
                };
                Ok(if v2 { Self::TorrentV2(source) } else { Self::Torrent(source) })
            }
            "mirrors" => {
                serde_json::from_value(value["mirrors"].clone()).map(Self::Mirrors).map_err(crate::protocol::err)
            }
            "usenet" => {
                serde_json::from_value(value["mirrors"].clone()).map(Self::Usenet).map_err(crate::protocol::err)
            }
            "index" => {
                let hash = |key: &str| {
                    let text = value.get(key).and_then(Value::as_str);
                    let hash = text
                        .and_then(crate::files::parse_hash)
                        .ok_or_else(|| format!("index entry has a bad {key}"))?;
                    Ok::<_, String>(ByteBuf::from(hash.to_vec()))
                };
                Ok(Self::Index(IndexSource { id: hash("index_id")?, version: hash("version")? }))
            }
            other => Err(format!("unknown source kind {other:?}")),
        }
    }
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Fields(pub Map<String, Value>);

/// DAG-CBOR orders text keys by encoded length, then bytes.
fn canonical_key_order(a: &str, b: &str) -> std::cmp::Ordering {
    a.len().cmp(&b.len()).then_with(|| a.as_bytes().cmp(b.as_bytes()))
}

fn serialize_canonical<S: serde::Serializer>(value: &Value, serializer: S) -> Result<S::Ok, S::Error> {
    use serde::ser::{Error, SerializeMap, SerializeSeq};
    match value {
        Value::Null => serializer.serialize_unit(),
        Value::Bool(b) => serializer.serialize_bool(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                serializer.serialize_i64(i)
            } else if let Some(u) = n.as_u64() {
                serializer.serialize_u64(u)
            } else {
                serializer.serialize_f64(n.as_f64().ok_or_else(|| S::Error::custom("bad number"))?)
            }
        }
        Value::String(s) => serializer.serialize_str(s),
        Value::Array(items) => {
            let mut seq = serializer.serialize_seq(Some(items.len()))?;
            for item in items {
                seq.serialize_element(&Canonical(item))?;
            }
            seq.end()
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|(a, _), (b, _)| canonical_key_order(a, b));
            let mut out = serializer.serialize_map(Some(entries.len()))?;
            for (key, value) in entries {
                out.serialize_entry(key, &Canonical(value))?;
            }
            out.end()
        }
    }
}

struct Canonical<'a>(&'a Value);

impl Serialize for Canonical<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_canonical(self.0, serializer)
    }
}

impl Serialize for Fields {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_canonical(&Value::Object(self.0.clone()), serializer)
    }
}

struct CanonicalVisitor;

impl<'de> serde::de::Visitor<'de> for CanonicalVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("text, an integer, a boolean, null, a list, or a map")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::from(v))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::from(v))
    }
    fn visit_i128<E: serde::de::Error>(self, _: i128) -> Result<Value, E> {
        Err(E::custom("integer too large for file fields"))
    }
    fn visit_u128<E: serde::de::Error>(self, _: u128) -> Result<Value, E> {
        Err(E::custom("integer too large for file fields"))
    }
    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Value, E> {
        serde_json::Number::from_f64(v).map(Value::Number).ok_or_else(|| E::custom("nonfinite number"))
    }
    fn visit_bytes<E: serde::de::Error>(self, _: &[u8]) -> Result<Value, E> {
        Err(E::custom("file fields cannot hold byte strings"))
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }
    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_some<D: serde::Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element::<CanonicalValue>()? {
            items.push(item.0);
        }
        Ok(Value::Array(items))
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut access: A) -> Result<Value, A::Error> {
        use serde::de::Error;
        let mut map = Map::new();
        let mut previous: Option<String> = None;
        while let Some(key) = access.next_key::<String>()? {
            if let Some(prev) = &previous {
                if canonical_key_order(prev, &key) != std::cmp::Ordering::Less {
                    return Err(A::Error::custom(format!("file fields are not in canonical order at key {key:?}")));
                }
            }
            let value = access.next_value::<CanonicalValue>()?;
            map.insert(key.clone(), value.0);
            previous = Some(key);
        }
        Ok(Value::Object(map))
    }
}

struct CanonicalValue(Value);

impl<'de> Deserialize<'de> for CanonicalValue {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(CanonicalVisitor).map(CanonicalValue)
    }
}

impl<'de> Deserialize<'de> for Fields {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        match d.deserialize_map(CanonicalVisitor)? {
            Value::Object(map) => Ok(Fields(map)),
            _ => Err(D::Error::custom("file fields must be a map")),
        }
    }
}

/// Address of a folder's file list. Field order follows DAG-CBOR canonical key order.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct FileList {
    pub root: ByteBuf,
    pub size: u64,
    pub count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plain: Option<ByteBuf>,
    /// Search terms from file paths.
    pub words: String,
}

impl FileList {
    fn from_folder(f: &Folder) -> Result<Self, String> {
        let hash = |s: &String| {
            crate::files::parse_hash(s).map(|h| ByteBuf::from(h.to_vec())).ok_or("bad file list hash".to_string())
        };
        Ok(Self {
            root: hash(&f.root)?,
            size: f.size,
            count: f.count,
            plain: f.plain.as_ref().map(hash).transpose()?,
            words: f.words.clone(),
        })
    }

    fn folder(&self) -> Folder {
        Folder {
            count: self.count,
            size: self.size,
            root: hex::encode(&self.root),
            plain: self.plain.as_ref().map(hex::encode),
            words: self.words.clone(),
        }
    }

    fn validate(&self) -> Result<(), FetchError> {
        use crate::folder::{MAX_FILES, MAX_LIST, MAX_WORDS};
        if self.root.len() != 32
            || self.plain.as_ref().is_some_and(|p| p.len() != 32)
            || !(1..=MAX_LIST).contains(&self.size)
            || !(1..=MAX_FILES).contains(&self.count)
            || self.words.len() > MAX_WORDS
        {
            return Err(FetchError::Corrupt("invalid folder file list".into()));
        }
        Ok(())
    }
}

/// Field order follows DAG-CBOR canonical key order.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct FileManifest {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<ByteBuf>,
    pub size: u64,
    /// Present for a folder in place of a root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<FileList>,
    /// Plaintext hash when root addresses ciphertext.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plain: Option<ByteBuf>,
    pub fields: Fields,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
}

impl FileManifest {
    #[cfg(test)]
    pub fn new(name: &str, root: &Hash, size: u64, fields: &Map<String, Value>) -> Self {
        Self::build(name, Some(root), size, fields, None)
    }

    pub fn build(
        name: &str,
        root: Option<&Hash>,
        size: u64,
        fields: &Map<String, Value>,
        source: Option<Source>,
    ) -> Self {
        FileManifest {
            name: name.to_string(),
            root: root.map(|r| ByteBuf::from(r.to_vec())),
            size,
            files: None,
            plain: None,
            fields: Fields(fields.clone()),
            source,
        }
    }

    pub fn from_entry(entry: &FileEntry) -> Result<Self, String> {
        let root = match &entry.root {
            Some(hex_root) => {
                Some(crate::files::parse_hash(hex_root).ok_or_else(|| format!("{}: bad root hash", entry.name))?)
            }
            None => None,
        };
        let source =
            entry.source.as_ref().map(Source::from_json).transpose().map_err(|e| format!("{}: {e}", entry.name))?;
        if root.is_none() && source.is_none() && entry.files.is_none() {
            return Err(format!("{}: has neither a root nor a source", entry.name));
        }
        let mut manifest = Self::build(&entry.name, root.as_ref(), entry.size, &entry.fields, source);
        if let Some(plain) = &entry.plain {
            let plain = crate::files::parse_hash(plain).ok_or_else(|| format!("{}: bad file hash", entry.name))?;
            manifest.plain = Some(ByteBuf::from(plain.to_vec()));
        }
        manifest.files = entry.files.as_ref().map(FileList::from_folder).transpose()?;
        Ok(manifest)
    }

    pub fn is_index(&self) -> bool {
        matches!(self.source, Some(Source::Index(_)))
    }

    pub fn root_hash(&self) -> Result<Option<Hash>, FetchError> {
        self.root
            .as_ref()
            .map(|r| r.as_slice().try_into().map_err(|_| FetchError::Corrupt("file root is not 32 bytes".into())))
            .transpose()
    }

    pub fn plain_hash(&self) -> Result<Option<Hash>, FetchError> {
        self.plain
            .as_ref()
            .map(|r| r.as_slice().try_into().map_err(|_| FetchError::Corrupt("file hash is not 32 bytes".into())))
            .transpose()
    }

    pub fn validate(&self) -> Result<(), FetchError> {
        if let Some(list) = &self.files {
            if self.root.is_some() || self.plain.is_some() {
                return Err(FetchError::Corrupt(format!("folder {:?} also claims to be a file", self.name)));
            }
            list.validate()?;
        } else if self.root.is_none() && self.source.is_none() {
            return Err(FetchError::Corrupt(format!("file {:?} has neither a root nor a source", self.name)));
        }
        self.root_hash()?;
        self.plain_hash()?;
        if self.is_index() && (self.root.is_some() || self.plain.is_some() || self.size != 0) {
            return Err(FetchError::Corrupt(format!("index {:?} also claims to be a file", self.name)));
        }
        if let Some(source) = &self.source {
            source.validate(self.files.is_some())?;
            if let Source::Usenet(m) | Source::Mirrors(m) = source {
                if self.files.is_none()
                    && (self.root.is_none()
                        || m.maps.iter().any(|a| Some(&a.file) != self.root.as_ref())
                        || m.links.iter().any(|a| Some(&a.file) != self.root.as_ref()))
                {
                    return Err(FetchError::Corrupt("Mirror requires a matching native file root".into()));
                }
            }
        }
        Ok(())
    }

    pub fn fields_map(&self) -> Map<String, Value> {
        self.fields.0.clone()
    }

    pub fn to_new_file(&self) -> Result<NewFile, FetchError> {
        self.validate()?;
        Ok(NewFile {
            name: self.name.clone(),
            root: self.root_hash()?,
            size: self.size,
            plain: self.plain_hash()?,
            fields: self.fields_map(),
            source: self.source.clone(),
            files: self.files.as_ref().map(FileList::folder),
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![FILE];
        serde_ipld_dagcbor::to_writer(&mut out, self).expect("file manifest is always encodable");
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, FetchError> {
        let payload = match bytes.first() {
            Some(&FILE) => &bytes[1..],
            Some(other) => return Err(FetchError::Corrupt(format!("expected a file manifest, got type {other}"))),
            None => return Err(FetchError::Corrupt("empty file manifest".into())),
        };
        crate::protocol::check_cbor(payload).map_err(FetchError::Corrupt)?;
        let manifest = match serde_ipld_dagcbor::from_slice::<FileManifest>(payload) {
            Ok(manifest) if manifest.encode() == bytes => manifest,
            Ok(_) => return Err(FetchError::Corrupt("Noncanonical file manifest".into())),
            Err(strict) => Self::decode_loose(payload)
                .ok_or_else(|| FetchError::Corrupt(format!("bad file manifest encoding: {strict}")))?,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    fn decode_loose(payload: &[u8]) -> Option<Self> {
        #[derive(Deserialize)]
        struct Loose {
            name: String,
            #[serde(default)]
            root: Option<ByteBuf>,
            size: u64,
            #[serde(default)]
            files: Option<FileList>,
            fields: Fields,
            #[serde(default)]
            source: Option<ipld_core::ipld::Ipld>,
        }
        let loose: Loose = serde_ipld_dagcbor::from_slice(payload).ok()?;
        let source = match loose.source {
            Some(ipld_core::ipld::Ipld::Map(map))
                if map.len() == 1
                    && !["torrent", "torrent_v2", "index", "usenet", "mirrors"]
                        .iter()
                        .any(|k| map.contains_key(*k)) =>
            {
                Source::Unknown { kind: map.keys().next()?.clone() }
            }
            _ => return None,
        };
        Some(FileManifest {
            name: loose.name,
            root: loose.root,
            size: loose.size,
            files: loose.files,
            plain: None,
            fields: loose.fields,
            source: Some(source),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_manifest_round_trips_and_is_deterministic() {
        let mut fields = Map::new();
        fields.insert("distro".into(), "Ubuntu".into());
        fields.insert("arch".into(), "amd64".into());
        let m = FileManifest::new("ubuntu.iso", &[7u8; 32], 12345, &fields);
        let block = m.encode();
        assert_eq!(block[0], FILE);
        assert_eq!(FileManifest::decode(&block).unwrap(), m);
        assert_eq!(FileManifest::new("ubuntu.iso", &[7u8; 32], 12345, &fields).encode(), block);
        assert_eq!(&block[1..7], &[0xa4, 0x64, b'n', b'a', b'm', b'e']);
        let fields_at = block.windows(2).position(|w| w == [0xa2, 0x64]).unwrap();
        assert_eq!(&block[fields_at..fields_at + 6], &[0xa2, 0x64, b'a', b'r', b'c', b'h']);
        let file = m.to_new_file().unwrap();
        assert_eq!(file.root, Some([7u8; 32]));
        assert_eq!(file.fields, fields);
        assert!(file.source.is_none());
        assert!(FileManifest::decode(&[3, 1]).is_err());
        assert!(FileManifest::decode(&[]).is_err());
    }

    #[test]
    fn index_entries_round_trip_and_hold_nothing_else() {
        let source = Source::Index(IndexSource { id: vec![1; 32].into(), version: vec![2; 32].into() });
        assert_eq!(Source::from_json(&source.to_json()).unwrap(), source);
        let good = FileManifest::build("Films", None, 0, &Map::new(), Some(source));
        assert_eq!(FileManifest::decode(&good.encode()).unwrap(), good);
        let bad = |change: &dyn Fn(&mut FileManifest)| {
            let mut m = good.clone();
            change(&mut m);
            FileManifest::decode(&m.encode()).is_err()
        };
        assert!(bad(&|m| m.size = 1));
        assert!(bad(&|m| m.root = Some(vec![3; 32].into())));
        assert!(bad(&|m| m.plain = Some(vec![3; 32].into())));
        assert!(bad(&|m| {
            let list = FileList { root: vec![3; 32].into(), size: 1, count: 1, plain: None, words: String::new() };
            m.files = Some(list);
        }));
        for (id, version) in [(31, 32), (32, 0)] {
            let source = IndexSource { id: vec![1; id].into(), version: vec![2; version].into() };
            assert!(bad(&|m| m.source = Some(Source::Index(source.clone()))));
        }
    }

    #[test]
    fn bridged_sources_round_trip_and_are_checked() {
        let torrent = Source::Torrent(TorrentSource {
            file: Some(2),
            infohash: ByteBuf::from(vec![1u8; 20]),
            trackers: vec!["udp://t.example:6969".into()],
            info_root: ByteBuf::from(vec![2u8; 32]),
            info_size: 300,
        });
        assert_eq!(torrent.extension(), "bittorrent");
        let m = FileManifest::build("a.iso", None, 5, &Map::new(), Some(torrent.clone()));
        let block = m.encode();
        assert_eq!(FileManifest::decode(&block).unwrap(), m);
        assert_eq!(m.root_hash().unwrap(), None);
        let file = m.to_new_file().unwrap();
        assert_eq!(file.root, None);
        assert_eq!(file.source, Some(torrent.clone()));
        let both = FileManifest::build("a.iso", Some(&[9u8; 32]), 5, &Map::new(), Some(torrent.clone()));
        assert_eq!(FileManifest::decode(&both.encode()).unwrap(), both);
        assert_ne!(both.encode(), block);
        let neither = FileManifest::build("a.iso", None, 5, &Map::new(), None);
        assert!(FileManifest::decode(&neither.encode()).is_err());
        let mut bad = m.clone();
        let Source::Torrent(inner) = torrent.clone() else { unreachable!() };
        bad.source = Some(Source::Torrent(TorrentSource { infohash: ByteBuf::from(vec![1u8; 19]), ..inner }));
        assert!(FileManifest::decode(&bad.encode()).is_err());

        let json = torrent.to_json();
        assert_eq!(json["kind"], "torrent");
        assert_eq!(json["infohash"], hex::encode([1u8; 20]));
        assert_eq!(Source::from_json(&json).unwrap(), torrent);
        assert!(Source::from_json(&serde_json::json!({ "kind": "ipfs" })).is_err());
        let entry = FileEntry { id: 1, name: "a.iso".into(), size: 5, source: Some(json), ..Default::default() };
        assert_eq!(FileManifest::from_entry(&entry).unwrap(), m);
        let bare = FileEntry { id: 2, name: "x".into(), size: 1, ..Default::default() };
        assert!(FileManifest::from_entry(&bare).is_err());
    }

    #[test]
    fn unknown_source_kinds_are_kept_not_fatal() {
        #[derive(Serialize)]
        struct Future<'a> {
            name: &'a str,
            size: u64,
            fields: Fields,
            source: std::collections::BTreeMap<&'a str, std::collections::BTreeMap<&'a str, &'a str>>,
        }
        let mut ipfs = std::collections::BTreeMap::new();
        ipfs.insert("cid", "bafy...");
        let mut source = std::collections::BTreeMap::new();
        source.insert("ipfs", ipfs);
        let mut block = vec![FILE];
        serde_ipld_dagcbor::to_writer(
            &mut block,
            &Future { name: "x.bin", size: 9, fields: Fields::default(), source },
        )
        .unwrap();
        let m = FileManifest::decode(&block).unwrap();
        assert_eq!(m.name, "x.bin");
        assert_eq!(m.root, None);
        assert_eq!(m.source, Some(Source::Unknown { kind: "ipfs".into() }));
        assert_eq!(m.source.as_ref().unwrap().extension(), "");
        let file = m.to_new_file().unwrap();
        assert_eq!(file.source.as_ref().unwrap().to_json()["kind"], "ipfs");
        assert!(FileManifest::decode(&[FILE, 0xa1, 0x61, b'x', 0x01]).is_err());
    }

    #[test]
    fn fields_have_exactly_one_encoding() {
        let mut a = Map::new();
        a.insert("zz".into(), serde_json::json!({"y": 1, "x": [true, null, "s", -5]}));
        a.insert("b".into(), "v".into());
        a.insert("aaa".into(), serde_json::json!(u64::MAX));
        let mut b = Map::new();
        for key in ["aaa", "zz", "b"] {
            b.insert(key.into(), a[key].clone());
        }
        let ma = FileManifest::new("f", &[1u8; 32], 1, &a);
        let mb = FileManifest::new("f", &[1u8; 32], 1, &b);
        assert_eq!(ma.encode(), mb.encode());
        let back = FileManifest::decode(&ma.encode()).unwrap();
        assert_eq!(back.fields_map(), a);

        fn manifest_with(fields_cbor: &[u8]) -> Vec<u8> {
            let mut block = vec![FILE, 0xa4];
            block.extend_from_slice(&[0x64, b'n', b'a', b'm', b'e', 0x61, b'f']);
            block.extend_from_slice(&[0x64, b'r', b'o', b'o', b't', 0x58, 0x20]);
            block.extend_from_slice(&[1u8; 32]);
            block.extend_from_slice(&[0x64, b's', b'i', b'z', b'e', 0x01]);
            block.extend_from_slice(&[0x66, b'f', b'i', b'e', b'l', b'd', b's']);
            block.extend_from_slice(fields_cbor);
            block
        }
        let ok = manifest_with(&[0xa2, 0x61, b'a', 0x01, 0x61, b'b', 0x02]);
        assert_eq!(FileManifest::decode(&ok).unwrap().fields_map().len(), 2);
        let wrong_order = manifest_with(&[0xa2, 0x61, b'b', 0x01, 0x61, b'a', 0x02]);
        assert!(FileManifest::decode(&wrong_order).is_err());
        let length_before_bytes = manifest_with(&[0xa2, 0x62, b'a', b'a', 0x01, 0x61, b'z', 0x02]);
        assert!(FileManifest::decode(&length_before_bytes).is_err());
        let duplicate = manifest_with(&[0xa2, 0x61, b'a', 0x01, 0x61, b'a', 0x02]);
        assert!(FileManifest::decode(&duplicate).is_err());
        let float = manifest_with(&[0xa1, 0x61, b'a', 0xfb, 0x3f, 0xf0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(FileManifest::decode(&float).unwrap().fields.0["a"], 1.0);
        let bytes = manifest_with(&[0xa1, 0x61, b'a', 0x42, 1, 2]);
        assert!(FileManifest::decode(&bytes).is_err());
        let not_a_map = manifest_with(&[0x61, b'x']);
        assert!(FileManifest::decode(&not_a_map).is_err());
        let nested_bad = manifest_with(&[0xa1, 0x61, b'a', 0xa2, 0x61, b'b', 0x01, 0x61, b'a', 0x02]);
        assert!(FileManifest::decode(&nested_bad).is_err());
    }
}
