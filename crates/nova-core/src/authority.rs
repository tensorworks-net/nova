//! A version carries its effective permissions. Its parent decides who can sign it.
use crate::{
    files::Hash,
    index::{self, Manifest},
    parse_hash, protocol, Nova,
};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_bytes::ByteBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Quorum {
    pub keys: Vec<String>,
    pub required: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishingPolicy {
    pub publish: Quorum,
    pub mint: Quorum,
    pub revoke: Quorum,
    pub root: Quorum,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Authority {
    policy: PublishingPolicy,
    next_id: i64,
    signers: Vec<String>,
    signatures: Vec<ByteBuf>,
}

fn public(hex_key: &str) -> Result<VerifyingKey, String> {
    let bytes = crate::parse_hash(hex_key).ok_or("Expected a 64-character public key")?;
    let key = VerifyingKey::from_bytes(&bytes).map_err(|_| "Invalid Ed25519 key")?;
    if hex::encode(bytes) != hex_key || key.is_weak() {
        return Err("Invalid or noncanonical public key".into());
    }
    Ok(key)
}

fn ordered(keys: &[String]) -> bool {
    keys.windows(2).all(|pair| pair[0] < pair[1])
}

impl Quorum {
    fn met(&self, signers: &[String]) -> bool {
        self.keys.iter().filter(|k| signers.contains(k)).count() >= self.required
    }
}

impl PublishingPolicy {
    pub fn single(key: String) -> Self {
        let q = Quorum { keys: vec![key], required: 1 };
        Self { publish: q.clone(), mint: q.clone(), revoke: q.clone(), root: q }
    }

    pub fn roles(&self) -> [&Quorum; 4] {
        [&self.publish, &self.mint, &self.revoke, &self.root]
    }

    pub fn normalize(&mut self) -> Result<(), String> {
        for role in [&mut self.publish, &mut self.mint, &mut self.revoke, &mut self.root] {
            role.keys.sort();
        }
        self.validate()
    }

    fn validate(&self) -> Result<(), String> {
        for (role, name) in self.roles().into_iter().zip(["publish", "mint", "revoke", "root"]) {
            if role.keys.len() > 64 || !ordered(&role.keys) {
                return Err(format!("Use up to 64 distinct, sorted keys for {name}"));
            }
            let optional = matches!(name, "mint" | "revoke") && role.keys.is_empty() && role.required == 1;
            if !optional && !(1..=role.keys.len()).contains(&role.required) {
                return Err(format!("Invalid {name} threshold for {} keys", role.keys.len()));
            }
            for k in &role.keys {
                public(k)?;
            }
        }
        Ok(())
    }

    /// Check the planned selection before asking anyone to unlock keys.
    pub fn has_approvals(&self, prior: Option<&Self>, signers: &[String]) -> bool {
        match prior {
            None => self.publish.met(signers) && self.root.met(signers),
            Some(old) if old == self => old.publish.met(signers),
            Some(old) => old.permits_change(self, signers),
        }
    }

    fn permits_change(&self, new: &Self, signers: &[String]) -> bool {
        if self.root.met(signers) {
            return true;
        }
        let adds = new.publish.keys.iter().any(|k| !self.publish.keys.contains(k));
        let removes = self.publish.keys.iter().any(|k| !new.publish.keys.contains(k));
        self.root == new.root
            && self.mint == new.mint
            && self.revoke == new.revoke
            && self.publish.required == new.publish.required
            && (!adds || self.mint.met(signers))
            && (!removes || self.revoke.met(signers))
    }
}

impl Manifest {
    pub(crate) fn approvers(&self) -> Vec<String> {
        self.authority.as_ref().map_or_else(|| vec![self.signer_hex()], |a| a.signers.clone())
    }

    pub(crate) fn next_file_id(&self) -> Option<i64> {
        self.authority.as_ref().map(|a| a.next_id)
    }

    pub(crate) fn policy(&self) -> PublishingPolicy {
        self.authority.as_ref().map_or_else(|| PublishingPolicy::single(self.signer_hex()), |a| a.policy.clone())
    }

    fn approval_message(&self) -> Vec<u8> {
        let mut blank = self.clone();
        blank.authority.as_mut().unwrap().signatures.clear();
        let mut message = b"nova-index-v4".to_vec();
        message.extend(blank.encode());
        message
    }

    pub(crate) fn verify_approvals(&self) -> Result<(), String> {
        let a = self.authority.as_ref().unwrap();
        a.policy.validate()?;
        if a.next_id < 1
            || !self.sig.is_empty()
            || a.signers.is_empty()
            || a.signers.len() > 128
            || !ordered(&a.signers)
            || a.signers.len() != a.signatures.len()
            || self.encode().len() > 65536
        {
            return Err("Invalid signature roster or oversized manifest".into());
        }
        if self.seq == 0
            && (!a.policy.root.keys.contains(&self.signer_hex())
                || !a.signers.contains(&self.signer_hex())
                || !a.policy.has_approvals(None, &a.signers))
        {
            return Err("First publication needs root and publishing approvals, including the founding root".into());
        }
        let msg = self.approval_message();
        for (key, sig) in a.signers.iter().zip(&a.signatures) {
            public(key)?
                .verify_strict(&msg, &Signature::from_slice(sig).map_err(|_| "Malformed approval")?)
                .map_err(|_| "Invalid approval signature")?;
        }
        Ok(())
    }

    pub(crate) fn authorized_by(&self, parent: &Self) -> Result<(), String> {
        let Some(a) = &self.authority else {
            return if parent.authority.is_none() { Ok(()) } else { Err("Cannot drop publishing permissions".into()) };
        };
        let old = parent.policy();
        if let Some(prior) = &parent.authority {
            if a.next_id < prior.next_id || (old != a.policy && a.next_id != prior.next_id) {
                return Err("Invalid file ID counter".into());
            }
        }
        if old == a.policy {
            if !a.policy.has_approvals(Some(&old), &a.signers) {
                return Err(format!("Requires {} authorized publishing signature(s)", old.publish.required));
            }
        } else {
            if self.name != parent.name || self.directory != parent.directory || self.count != parent.count {
                return Err("A permissions change cannot publish content".into());
            }
            if !a.policy.has_approvals(Some(&old), &a.signers) {
                return Err("Adding publishers requires mint approval, removing them requires revoke approval. Root approval can change all permissions.".into());
            }
        }
        Ok(())
    }

    pub(crate) fn approve(
        mut self,
        policy: PublishingPolicy,
        next_id: i64,
        keys: &[SigningKey],
        parent: Option<(&Self, &Hash)>,
    ) -> Result<Self, String> {
        let mut keys: Vec<_> = keys.iter().collect();
        keys.sort_by_key(|k| k.verifying_key().to_bytes());
        let signers: Vec<_> = keys.iter().map(|k| hex::encode(k.verifying_key().as_bytes())).collect();
        if !ordered(&signers) {
            return Err("Choose distinct signing keys".into());
        }
        if let Some((prev, hash)) = parent {
            self.signer = prev.signer.clone();
            self.seq =
                prev.seq.checked_add(1).filter(|s| *s <= crate::index::MAX_CHAIN_LEN).ok_or("Version limit reached")?;
            self.prev = Some(ByteBuf::from(hash.to_vec()));
            self.index_id = Some(ByteBuf::from(prev.index_id_or(hash)?.to_vec()));
        } else {
            let anchor = signers.iter().find(|k| policy.root.keys.contains(k)).ok_or("Select a founding root key")?;
            self.signer = ByteBuf::from(public(anchor)?.as_bytes().to_vec());
        }
        self.sig.clear();
        self.authority = Some(Authority { policy, next_id, signers, signatures: vec![] });
        let msg = self.approval_message();
        self.authority.as_mut().unwrap().signatures =
            keys.iter().map(|k| ByteBuf::from(k.sign(&msg).to_bytes().to_vec())).collect();
        self.verify()?;
        if let Some((prev, _)) = parent {
            self.authorized_by(prev)?;
        }
        Ok(self)
    }
}

pub(crate) fn store_draft(path: &std::path::Path, policy: &PublishingPolicy) -> Result<(), String> {
    let json = serde_json::to_string(policy).map_err(protocol::err)?;
    index::open_rw(path)?
        .execute("INSERT OR REPLACE INTO meta VALUES ('draft_publishing',?)", [json])
        .map_err(protocol::err)?;
    Ok(())
}

pub(crate) fn draft_policy(path: &std::path::Path) -> Result<Option<PublishingPolicy>, String> {
    use rusqlite::OptionalExtension;
    let json: Option<String> = index::open_ro(path)?
        .query_row("SELECT value FROM meta WHERE key='draft_publishing'", [], |r| r.get(0))
        .optional()
        .map_err(protocol::err)?;
    json.map(|text| {
        let policy: PublishingPolicy = serde_json::from_str(&text).map_err(protocol::err)?;
        policy.validate()?;
        Ok(policy)
    })
    .transpose()
}

impl Nova {
    pub fn save_draft_policy(&self, id: &str, mut policy: PublishingPolicy) -> Result<(), String> {
        policy.normalize()?;
        let node = self.of(id);
        let _lock = crate::write_lock(&node.dir)?;
        let path = crate::local_index(&node.dir, id)?;
        if node.publication(id)?.is_some() {
            return Err("Already published. Review the current permissions.".into());
        }
        store_draft(&path, &policy)
    }

    pub(crate) fn stored_manifest(&self, version: &str) -> Result<(Hash, Manifest), String> {
        let hash = parse_hash(version).ok_or("Invalid version hash")?;
        let bytes = self.files.fetch_small(&mut self.files.clone(), &hash).map_err(protocol::err)?;
        let m = Manifest::decode(&bytes)?;
        m.verify()?;
        Ok((hash, m))
    }

    pub(crate) fn publication(&self, id: &str) -> Result<Option<(Hash, Manifest)>, String> {
        let Some(p) = index::load_published(&self.dir, id) else {
            if index::published_file(&self.dir, id).try_exists().map_err(protocol::err)? {
                return Err("Unreadable publication record".into());
            }
            return Ok(None);
        };
        let (hash, m) = self.stored_manifest(&p.id)?;
        if m.seq != p.seq || m.signer_hex() != p.signer || hex::encode(m.index_id_or(&hash)?) != p.index_id {
            return Err("Inconsistent publication record".into());
        }
        Ok(Some((hash, m)))
    }

    pub fn shared_publishing(&self, id: &str) -> Result<bool, String> {
        let node = self.of(id);
        if index::is_local_index_id(id) {
            crate::local_index(&node.dir, id)?;
            Ok(node.publication(id)?.is_some_and(|(_, m)| m.authority.is_some()))
        } else {
            let known = index::known_index(&node.dir, id)?.ok_or("Unknown index")?;
            Ok(node.stored_manifest(&known.version)?.1.authority.is_some())
        }
    }
    pub fn publishing_policy(&self, id: &str) -> Result<Option<PublishingPolicy>, String> {
        let node = self.of(id);
        if index::is_local_index_id(id) {
            let path = crate::local_index(&node.dir, id)?;
            return match node.publication(id)? {
                Some((_, m)) => Ok(Some(m.policy())),
                None => draft_policy(&path),
            };
        }
        let known = index::known_index(&node.dir, id)?.ok_or("Unknown index")?;
        Ok(Some(node.stored_manifest(&known.version)?.1.policy()))
    }

    pub(crate) fn check_latest(&self, hash: Hash, m: &Manifest) -> Result<(), String> {
        let index_id = hex::encode(m.index_id_or(&hash)?);
        let chain =
            index::ChainInfo { index_id: index_id.clone(), seq: m.seq, signer: m.signer_hex(), name: m.name.clone() };
        if index::known_index(&self.dir, &index_id)?.is_some_and(|k| k.seq >= m.seq && k.version != hex::encode(hash))
            || self.newer_head(hash, &chain, None)?.is_some()
        {
            return Err("A newer or conflicting version exists. Update your working copy before publishing.".into());
        }
        Ok(())
    }
}

impl Nova {
    /// Make an editable copy of a verified subscription, or fast-forward a local one.
    pub fn update_working_copy(&self, id: &str) -> Result<crate::IndexSummary, String> {
        let node = self.of(id);
        let local = index::is_local_index_id(id);
        let (base, old) = if local {
            crate::local_index(&node.dir, id)?;
            node.publication(id)?.ok_or("Publish this index first")?
        } else {
            let known = index::known_index(&node.dir, id)?.ok_or("Follow the index first")?;
            node.stored_manifest(&known.version)?
        };
        let root = hex::encode(old.index_id_or(&base)?);
        if !local && root != id {
            return Err("Incorrect subscription".into());
        }
        let mut source = node.fetcher().routed(base);
        let mut chain =
            index::verify_chain(&old, &base, &mut |h| node.files.fetch_small(&mut source, h).map_err(protocol::err))?;
        let (mut head, mut m) = (base, old.clone());
        if let Some(k) =
            index::known_index(&node.dir, &root)?.filter(|k| k.seq >= old.seq && k.version != hex::encode(base))
        {
            (head, m) = node.stored_manifest(&k.version)?;
            let mut extends = false;
            chain = index::verify_chain(&m, &head, &mut |h| {
                extends |= *h == base;
                node.files.fetch_small(&mut source, h).map_err(protocol::err)
            })?;
            if !extends {
                return Err("Conflicting signed histories".into());
            }
        }
        if let Some((hash, new, _, fetcher)) = node.newer_head(head, &chain, None)? {
            (head, m, source) = (hash, new, fetcher);
        }
        let next = m.next_file_id().ok_or("The owner must enable shared publishing first")?;
        if !local && !self.keys()?.iter().any(|k| m.policy().roles().iter().any(|q| q.keys.contains(&k.public_key))) {
            return Err("You need a key listed in this index’s permissions".into());
        }
        let _lock = crate::write_lock(&node.dir)?;
        if local {
            if node.publication(id)?.map(|p| p.0) != Some(base) {
                return Err("Index changed during update".into());
            }
            let path = crate::local_index(&node.dir, id)?;
            if base == head {
                return crate::summarize(&node.files, id, &path);
            }
            if old.directory == m.directory && old.name == m.name && old.next_file_id() == m.next_file_id() {
                crate::record(&node, id, "", &m)?;
                return crate::summarize(&node.files, id, &path);
            }
        } else if index::local_indexes(&node.dir)
            .into_iter()
            .any(|(i, _)| index::load_published(&node.dir, &i).is_some_and(|p| p.index_id == root))
        {
            return Err("Update the existing working copy under My indexes".into());
        }
        let (directory, config) = protocol::header(&mut source, &node.files, &m)?;
        if !config.reader.readable() {
            return Err(crate::access::NO_KEY.into());
        }
        let pending = if local {
            node.rebase_edits(id, &m, &directory, &config, &mut source)?
        } else {
            crate::history::Pending { name: m.name.clone(), next, entries: vec![] }
        };
        let (local_id, path) = if local {
            (id.to_owned(), crate::local_index(&node.dir, id)?)
        } else {
            crate::new_local_index(&node.dir, &m.name, m.marks()?.encryption.as_ref())?
        };
        let result = (|| -> Result<(), String> {
            let mut conn = index::open_rw(&path)?;
            let tx = conn.transaction().map_err(protocol::err)?;
            tx.execute("DELETE FROM files", []).map_err(protocol::err)?;
            protocol::set_config(&tx, &config)?;
            protocol::walk_metadata(&mut source, &node.files, &config, &directory.metadata, "", &mut |row| {
                if row.id >= next as u64 {
                    return Err("Invalid file ID counter".into());
                }
                index::insert(&tx, &row)
            })?;
            tx.execute("DELETE FROM publish_dirty", []).map_err(protocol::err)?;
            for (entry, after) in pending.entries {
                tx.execute("DELETE FROM files WHERE id=?", [entry as i64]).map_err(protocol::err)?;
                if let Some(row) = after {
                    index::insert(&tx, &row)?;
                }
            }
            for (k, v) in [
                ("name", pending.name),
                ("next_id", pending.next.to_string()),
                ("checkpoint", hex::encode(&m.directory)),
            ] {
                tx.execute("INSERT OR REPLACE INTO meta VALUES (?,?)", [k, &v]).map_err(protocol::err)?;
            }
            tx.commit().map_err(protocol::err)?;
            crate::record(&node, &local_id, "", &m)?;
            Ok(())
        })();
        if result.is_err() && !local {
            let _ = std::fs::remove_file(&path);
        }
        result?;
        crate::summarize(&node.files, &local_id, &path)
    }
}

#[cfg(test)]
mod tests;
