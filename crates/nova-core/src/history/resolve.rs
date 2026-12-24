//! Read entry links without changing a subscription or materializing an old index.
use super::*;

/// The exact signed record found for a link. Version numbers start at zero.
#[derive(Clone, Debug, Serialize)]
pub struct ResolvedEntry {
    pub index_id: String,
    pub index_name: String,
    pub version: String,
    pub seq: u64,
    /// First publication without the entry, only for a permanent link to a removed entry.
    pub removed_in: Option<u64>,
    pub file: FileEntry,
}

impl ResolvedEntry {
    pub fn version_url(&self) -> String {
        crate::version_url(&self.version, self.file.id)
    }
}

impl Nova {
    /// Find the parent of a cached version without contacting anyone. This only routes
    /// the link. Reading an entry still requires membership in the local signed history.
    pub fn version_index(&self, version: &str) -> Result<Option<String>, String> {
        let hash = parse_hash(version).ok_or("Invalid version ID")?;
        let node = self.of_version(&hash);
        if !node.files.has(&hash) {
            return Ok(None);
        }
        let manifest = node.manifest(&mut node.files.clone(), &hash)?;
        manifest.verify()?;
        node.files.admits(&manifest)?;
        Ok(Some(hex::encode(manifest.index_id_or(&hash)?)))
    }

    /// Resolve a permanent or version-specific entry URL against the local library.
    pub fn resolve_url(&self, url: &str) -> Result<Option<ResolvedEntry>, String> {
        let (root, entry, version) = if let Some((version, entry)) = crate::parse_version_url(url) {
            let root = self.version_index(&version)?.ok_or("Version unavailable. Follow its index first.")?;
            (root, entry, Some(version))
        } else if let Some((id, Some(entry))) = crate::parse_url(url) {
            (id, entry, None)
        } else {
            return Err("Expected a Nova entry URL.".into());
        };
        let id = self
            .indexes()?
            .into_iter()
            .find(|i| i.published.as_ref().is_some_and(|p| p.index_id == root))
            .map(|i| i.id)
            .unwrap_or(root);
        self.resolve_entry(&id, entry, version.as_deref())
    }

    /// Resolve an entry in an owned or followed index. Missing history is an error,
    /// distinct from a verified absence. A pinned link never falls back to another version.
    pub fn resolve_entry(&self, id: &str, entry: u64, version: Option<&str>) -> Result<Option<ResolvedEntry>, String> {
        let node = self.of(id);
        let head = node.head(id)?.ok_or("This index has no published versions")?;
        let mut source = node.fetcher().routed(head);
        let found = node.find_record(head, entry, version, &mut source)?;
        Ok(found.map(|(record, _)| record))
    }

    /// Semantic previews only see local records. Never look up peers for a reference field.
    pub(crate) fn local_record(
        &self,
        id: &str,
        entry: u64,
        version: Option<&str>,
    ) -> Result<Option<(ResolvedEntry, Config)>, String> {
        let Some(head) = self.head(id)? else { return Ok(None) };
        self.find_record(head, entry, version, &mut self.files.clone())
    }

    fn find_record(
        &self,
        head: Hash,
        entry: u64,
        version: Option<&str>,
        source: &mut dyn RangeSource,
    ) -> Result<Option<(ResolvedEntry, Config)>, String> {
        let exact = version.map(|v| parse_hash(v).ok_or("Invalid version ID")).transpose()?;
        let mut hash = head;
        let mut newer: Option<Manifest> = None;
        // The published or followed head is already trusted. Each signed prev hash
        // commits to one parent, even for indexes published with the same key.
        loop {
            let m = self.manifest(source, &hash).map_err(|e| format!("Version history unavailable. {e}"))?;
            let root = m.index_id_or(&hash)?;
            if m.seq > index::MAX_CHAIN_LEN
                || newer.as_ref().is_some_and(|next| {
                    m.seq.checked_add(1) != Some(next.seq)
                        || m.signer != next.signer
                        || m.peering != next.peering
                        || m.encryption != next.encryption
                        || next.index_id().ok().flatten() != Some(root)
                })
            {
                return Err("Inconsistent version history".into());
            }
            if exact.is_none_or(|v| hash == v) {
                let unavailable = |e: String| format!("Records for version {} are unavailable. {e}", m.seq);
                let (directory, config) = protocol::header(source, &self.files, &m).map_err(unavailable)?;
                if !config.reader.readable() {
                    return Err(crate::access::NO_KEY.into());
                }
                let item = Trees { node: self, source }.lookup(&directory, entry).map_err(unavailable)?;
                if let Some(item) = item {
                    let file = Trees { node: self, source }.read_entry(&item, &config).map_err(unavailable)?;
                    let record = ResolvedEntry {
                        index_id: hex::encode(root),
                        index_name: m.name,
                        version: hex::encode(hash),
                        seq: m.seq,
                        removed_in: newer.filter(|_| exact.is_none()).map(|next| next.seq),
                        file,
                    };
                    return Ok(Some((record, config)));
                }
                if exact.is_some() {
                    return Ok(None);
                }
            } else {
                m.verify()?;
            }
            let Some(prev) = m.prev_hash()? else {
                return if exact.is_some() {
                    Err("This version is outside the index’s signed history.".into())
                } else {
                    Ok(None)
                };
            };
            newer = Some(m);
            hash = prev;
        }
    }
}
