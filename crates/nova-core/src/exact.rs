//! Retrieval of one explicitly addressed file. No search, listing, or
//! general-purpose client commands are part of the adapter interface.
mod transport;
use crate::{
    entry::Source,
    extensions,
    files::{parse_hash, Hash},
    mirrors::{Mirrors, Pieces},
    protocol::err,
    transfers::check_cancel,
    DownloadCancel, FileEntry, Nova,
};
use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;
use std::{
    io::{Read, Write},
    path::PathBuf,
};
use url::Url;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Link {
    pub uri: String,
    pub file: ByteBuf,
}
impl Link {
    pub fn validate(&self) -> Result<(), String> {
        if self.file.len() != 32 {
            return Err("Missing mirror file root".into());
        }
        Locator::parse(&self.uri).map(|_| ())
    }
}

#[derive(Debug)]
enum Locator<'a> {
    Web(Url),
    Ipfs(cid::Cid),
    Ed2k { hash: &'a str, size: u64 },
    Dc(&'a str),
    Soulseek { user: &'a str, path: &'a str },
    G2(&'a str),
}

fn base32(text: &str, len: usize) -> bool {
    data_encoding::BASE32_NOPAD.decode(text.as_bytes()).is_ok_and(|v| v.len() == len)
}

impl<'a> Locator<'a> {
    fn parse(uri: &'a str) -> Result<Self, String> {
        if uri.len() > 4096
            || uri.chars().any(crate::is_deceptive)
            || uri.contains(['*', '?', '#'])
            || uri.trim() != uri
        {
            return Err("Expected an exact file locator without wildcards, query or fragment".into());
        }
        if let Some(key) = uri.strip_prefix("ipfs://") {
            let id = key.parse::<cid::Cid>().map_err(|_| "Expected one IPFS file CID")?;
            if !matches!(id.codec(), 0x55 | 0x70) || id.to_string() != key {
                return Err("Expected a canonical raw or UnixFS file CID".into());
            }
            return Ok(Self::Ipfs(id));
        }
        if let Some(link) = uri.strip_prefix("ed2k://|file|") {
            let fields: Vec<_> = link.split('|').collect();
            if let [name, bytes, hash, "/"] = fields.as_slice() {
                let size = bytes.parse::<u64>().map_err(err)?;
                if !name.is_empty() && size > 0 && hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Ok(Self::Ed2k { hash, size });
                }
            }
            return Err("Expected an ED2K file link with size and hash only".into());
        }
        if let Some(tth) = uri.strip_prefix("urn:tree:tiger:") {
            if base32(tth, 24) {
                return Ok(Self::Dc(tth));
            }
            return Err("Expected a 39-character base32 TTH".into());
        }
        if let Some(sha) = uri.strip_prefix("urn:sha1:") {
            if base32(sha, 20) {
                return Ok(Self::G2(sha));
            }
            return Err("Expected a 32-character base32 SHA-1 URN".into());
        }
        if let Some(pair) = uri.strip_prefix("slsk://") {
            let (user, path) = pair.split_once('/').ok_or("Expected a Soulseek username and exact remote path")?;
            if user.is_empty()
                || user.contains(['\\', '@', ':'])
                || user.trim() != user
                || path.split('/').any(|p| {
                    p.is_empty()
                        || p.ends_with(['.', ' '])
                        || p.contains(['\\', ':', '<', '>', '"', '|'])
                        || crate::transfers::is_device(p)
                })
            {
                return Err("Invalid Soulseek username or path".into());
            }
            return Ok(Self::Soulseek { user, path });
        }
        if uri.starts_with("https://") || uri.starts_with("http://") {
            let url = Url::parse(uri).map_err(err)?;
            if !url.username().is_empty()
                || url.password().is_some()
                || url.host().is_none()
                || url.path().ends_with('/')
                || uri.contains(['\\', ' '])
                || url.port_or_known_default() == Some(0)
            {
                return Err("Expected a direct public file URL without credentials".into());
            }
            return Ok(Self::Web(url));
        }
        Err("Expected http(s)://, ipfs://, ed2k://|file|, urn:tree:tiger:, slsk:// or urn:sha1:".into())
    }

    fn id(&self) -> &'static str {
        match self {
            Self::Web(_) => "http",
            Self::Ipfs(_) => "ipfs",
            Self::Ed2k { .. } => "ed2k",
            Self::Dc(_) => "dc",
            Self::Soulseek { .. } => "soulseek",
            Self::G2(_) => "gnutella2",
        }
    }
    fn check(&self, node: &Nova, cancel: &DownloadCancel) -> Result<(), String> {
        check_cancel(cancel)?;
        if node.dir != node.profile || !extensions::is_enabled(node.directory(), self.id()) {
            return Err(format!("The {} bridge is disabled", self.id()));
        }
        Ok(())
    }
}

impl FileEntry {
    /// Exact-file adapters present on this entry, in fallback order.
    pub fn mirror_bridges(&self) -> Vec<&'static str> {
        let mut ids = vec![];
        if let Some(Ok(Source::Usenet(m) | Source::Mirrors(m))) = self.source.as_ref().map(Source::from_json) {
            for link in m.links {
                if let Ok(loc) = Locator::parse(&link.uri) {
                    if !ids.contains(&loc.id()) {
                        ids.push(loc.id());
                    }
                }
            }
            if !m.maps.is_empty() {
                ids.push(crate::USENET)
            }
        }
        ids
    }
}

impl Nova {
    fn mirror_index(&self, index: &str, uri: &str) -> Result<PathBuf, String> {
        let access = self.index_access(index)?;
        if access.peered || access.encrypted {
            return Err("Private indexes cannot use external sources".into());
        }
        Locator::parse(uri)?.check(self, &DownloadCancel::new())?;
        crate::local_index(&self.dir, index)
    }

    /// A locator never supplies its own trust anchor.
    pub fn import_source(
        &self,
        index: &str,
        uri: &str,
        name: &str,
        size: u64,
        blake3: &str,
    ) -> Result<crate::Added, String> {
        let db = self.mirror_index(index, uri)?;
        if name.is_empty() || name.len() > 4096 || name.contains(['/', '\\', '\0']) || matches!(name, "." | "..") {
            return Err("Invalid filename".into());
        }
        let root = parse_hash(blake3).ok_or("Expected an independent BLAKE3 root")?;
        let mut mirrors = Mirrors::default();
        self.add_link(uri, size, Some(root), None, &mut mirrors)?;
        let mut entry = crate::NewFile::native(name, root, size, Default::default());
        entry.source = Some(mirrors.into_source());
        self.insert(&db, &crate::access::Reader::Plain, vec![(entry, vec![])], &Default::default(), Default::default())
    }

    pub fn attach_source(&self, index: &str, file: u64, member: Option<&str>, uri: &str) -> Result<(), String> {
        let db = self.mirror_index(index, uri)?;
        self.attach_mirror(index, &db, file, member, |size, expected, pieces, mirrors| {
            self.add_link(uri, size, expected, pieces, mirrors)
        })
    }

    fn add_link(
        &self,
        uri: &str,
        size: u64,
        expected: Option<Hash>,
        pieces: Option<&Pieces<'_>>,
        mirrors: &mut Mirrors,
    ) -> Result<Hash, String> {
        let cancel = DownloadCancel::new();
        let (root, tmp) = self.fetch_exact(
            &Locator::parse(uri)?,
            expected,
            size,
            &self.files.publication_dir().map_err(err)?,
            &cancel,
            &mut |_| {},
        )?;
        self.adopt_mirror(tmp, root, size, expected, pieces, &cancel)?;
        let link = Link { uri: uri.into(), file: root.to_vec().into() };
        if !mirrors.links.contains(&link) {
            mirrors.links.push(link)
        }
        Ok(root)
    }

    pub(crate) fn restore_links(
        &self,
        file: &FileEntry,
        mirrors: &Mirrors,
        party: &crate::transfers::Party,
        cancel: &DownloadCancel,
        mut progress: impl FnMut(&'static str, u64),
    ) -> Result<PathBuf, String> {
        let root = file.root.as_deref().and_then(parse_hash).ok_or("Missing native file root")?;
        if file.plain.is_some() || self.dir != self.profile {
            return Err("Private file".into());
        }
        let mut failures = Vec::new();
        for link in &mirrors.links {
            check_cancel(cancel)?;
            if link.file.as_slice() != root {
                continue;
            }
            let locator = Locator::parse(&link.uri)?;
            if !extensions::is_enabled(self.directory(), locator.id()) {
                continue;
            }
            let label = extensions::info(locator.id()).ok_or("Unknown bridge")?.name;
            progress(label, 0);
            match self
                .fetch_exact(&locator, Some(root), file.size, party.destination, cancel, &mut |n| progress(label, n))
            {
                Ok((hash, tmp)) if hash == root => {
                    self.files.verify(tmp.path(), Some(&root), Some(cancel)).map_err(err)?;
                    return tmp.into_temp_path().keep().map_err(err);
                }
                Ok(_) => failures.push(format!("{label}: Mirror failed file verification")),
                Err(e) => failures.push(format!("{label}: {e}")),
            }
        }
        check_cancel(cancel)?;
        Err(if failures.is_empty() { "No enabled file mirrors".into() } else { failures.join("; ") })
    }

    fn fetch_exact(
        &self,
        locator: &Locator<'_>,
        root: Option<Hash>,
        size: u64,
        dir: &std::path::Path,
        cancel: &DownloadCancel,
        progress: &mut impl FnMut(u64),
    ) -> Result<(Hash, tempfile::NamedTempFile), String> {
        locator.check(self, cancel)?;
        if !(1..=crate::protocol::MAX_FILE_SIZE).contains(&size) {
            return Err("A known file size and independent verification hashes are required".into());
        }
        let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(err)?;
        let route = self.connection_settings()?;
        let check = || {
            if self.connection_settings()? != route {
                return Err("Connection changed. Retry the download.".into());
            }
            locator.check(self, cancel)
        };
        let mut address = None;
        let mut input = transport::open(locator, size, &check, &route, &mut address)?;
        let limits = crate::throttle::Limits::of(self.directory());
        let peer = address.map(|addr| limits.traffic.bridge(locator.id(), addr, root));
        let mut sum = blake3::Hasher::new();
        let mut done = 0;
        let mut next_check = 1 << 20;
        let mut buf = vec![0; 64 * 1024];
        loop {
            check_cancel(cancel)?;
            if done >= next_check {
                check()?;
                next_check = done + (1 << 20);
            }
            let want = (size + 1 - done).min(buf.len() as u64) as usize;
            let n = input.read(&mut buf[..want]).map_err(err)?;
            if n == 0 {
                break;
            }
            done += n as u64;
            if done > size {
                return Err("Oversized mirror response".into());
            }
            if let Some(p) = &peer {
                p.received(n)
            }
            tmp.write_all(&buf[..n]).map_err(err)?;
            sum.update(&buf[..n]);
            std::thread::sleep(limits.down().spend(n));
            progress(done);
        }
        check()?;
        let root = *sum.finalize().as_bytes();
        if done != size {
            return Err("Incomplete mirror response".into());
        }
        Ok((root, tmp))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{entry::FileManifest, files::hash_bytes};

    #[test]
    fn exact_addresses_only() {
        for bad in [
            "keywords",
            "magnet:?dn=x",
            "https://example.net/search?q=x",
            "https://example.net/",
            "https://user:secret@example.net/file",
            "http://example.net/list/*",
            "http://example.net/x\nGET /",
            "ipfs://foo",
            "ipns://site",
            "ipfs://QmYwAPJzv5CZsnAzt8auVZRnGi2C64HcaQ8HvnVaPBYePJ/",
            "ed2k://|server|127.0.0.1|1|/",
            "ed2k://|file|x|1|123|/",
            "ed2k://|file|x|1|aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa|sources,1.2.3.4|/",
            "slsk://user",
            "slsk://user/",
            "slsk://user/music/../f",
            "slsk://user/C:/f",
            "slsk://user/music/*",
            "slsk://user/dir\\f",
            "urn:sha1:ABC",
            "urn:tree:tiger:ABC",
            "file:///tmp/data",
            "ftp://example.net/f",
        ] {
            assert!(Locator::parse(bad).is_err(), "{bad}");
        }
        for address in [
            "http://localhost:80/f",
            "http://127.0.0.1/a",
            "http://[::1]/a",
            "http://169.254.169.254/x",
            "http://10.2.3.4/x",
        ] {
            assert!(transport::open(&Locator::parse(address).unwrap(), 1, &|| Ok(()), &Default::default(), &mut None)
                .is_err());
        }
    }

    #[test]
    fn signed_links_bind_each_member_to_its_own_file() {
        let root = hash_bytes(b"abc");
        let other = hash_bytes(b"xyz");
        let make = |file: Hash, uri: &str| Link { file: file.to_vec().into(), uri: uri.into() };
        let mut m = Mirrors::default();
        m.links.push(make(root, "https://files.example/a"));
        m.links.push(make(other, "slsk://user/dir/b"));
        let mut member = crate::FolderFile::new("a", 3);
        member.root = Some(root.to_vec().into());
        let selected = m.member(&member).unwrap();
        let mut record = FileManifest::new("a", &root, 3, &Default::default());
        record.source = Some(selected.clone());
        let bytes = record.encode();
        assert_eq!(FileManifest::decode(&bytes).unwrap(), record);
        assert_eq!(Source::from_json(&selected.to_json()).unwrap(), selected);
        record.source = Some(m.into_source());
        assert!(record.validate().is_err());
        record.source = Some(selected);
        record.root = None;
        assert!(record.validate().is_err());
    }

    #[test]
    fn disabled_or_private_never_opens_external_client() {
        let tmp = tempfile::tempdir().unwrap();
        let node = Nova::open(tmp.path()).unwrap();
        let id = node.create_index("data").unwrap().id;
        let uri = "https://example.net/file";
        let root = hex::encode(hash_bytes(b"abc"));
        assert!(node.import_source(&id, uri, "a", 3, &root).unwrap_err().contains("disabled"));
        node.set_extension("http", true).unwrap();
        let keys = crate::IndexKeys { peering: None, encryption: Some(crate::Secret::generate()) };
        let private = node.create_private_index("secret", &keys).unwrap().id;
        assert!(node.import_source(&private, uri, "a", 3, &root).unwrap_err().contains("Private"));
        assert!(node.import_source(&id, uri, "a", 3, "bad").unwrap_err().contains("BLAKE3"));
        node.set_private_peers_only(true).unwrap();
        assert!(node.import_source(&id, uri, "a", 3, &root).unwrap_err().contains("disabled"));
    }
}
