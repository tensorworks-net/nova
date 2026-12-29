//! Indexes listed as entries of other indexes.
use crate::{
    entry::{IndexSource, Source},
    files,
    index::{self, ListedIndex, Manifest},
    local_index, parse_hash, write_lock, Added, FetchOutcome, Hit, NewFile, Nova,
};
use std::path::Path;

fn source(index: &ListedIndex) -> Result<Source, String> {
    let hash = |text: &str| parse_hash(text).map(|h| h.to_vec().into()).ok_or("Bad index hash");
    Ok(Source::Index(IndexSource { id: hash(&index.index_id)?, version: hash(&index.version)? }))
}

fn entry(index: &ListedIndex, fields: &serde_json::Map<String, serde_json::Value>) -> Result<NewFile, String> {
    Ok(NewFile {
        name: index.name.clone(),
        root: None,
        size: 0,
        plain: None,
        fields: fields.clone(),
        source: Some(source(index)?),
        files: None,
    })
}

impl Nova {
    /// The newest known versions of public indexes, with the local IDs of own ones.
    /// Private and encrypted ones are left out, since an entry cannot carry their keys.
    fn public_indexes(&self) -> Result<Vec<(Option<String>, ListedIndex)>, String> {
        let mut all: Vec<(Option<String>, ListedIndex)> = vec![];
        for i in self.indexes()?.into_iter().filter(|i| !i.peered && !i.encrypted) {
            if let Some(p) = i.published {
                all.push((Some(i.id), ListedIndex { index_id: p.index_id, version: p.id, name: i.name }));
            }
        }
        for k in self.followed()? {
            let public = self.index_access(&k.index_id).is_ok_and(|a| !a.peered && !a.encrypted);
            if public && !all.iter().any(|(_, i)| i.index_id == k.index_id) {
                all.push((None, ListedIndex { index_id: k.index_id, version: k.version, name: k.name }));
            }
        }
        Ok(all)
    }

    /// Indexes that can still be added to one of your own.
    pub fn addable_indexes(&self, id: &str) -> Result<Vec<ListedIndex>, String> {
        let present = index::listed(&local_index(&self.of(id).dir, id)?)?;
        let present: Vec<_> = present.iter().filter_map(|f| f.index()).map(|i| i.index_id).collect();
        let all = self.public_indexes()?.into_iter().filter(|(local, _)| local.as_deref() != Some(id));
        Ok(all.map(|(_, i)| i).filter(|i| !present.contains(&i.index_id)).collect())
    }

    /// List published or followed public indexes, by local ID, index ID or current version.
    pub fn add_indexes(
        &self,
        id: &str,
        indexes: &[String],
        fields: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<Added, String> {
        let node = self.of(id);
        let path = local_index(&node.dir, id)?;
        let known = self.public_indexes()?;
        let mut chosen = Vec::<ListedIndex>::new();
        for text in indexes {
            let same = |(local, i): &&(Option<String>, ListedIndex)| {
                local.as_ref() == Some(text) || i.index_id == *text || i.version == *text
            };
            let (local, index) = known.iter().find(same).ok_or_else(|| {
                format!("{text} is not a public index that you published or follow. Private and encrypted indexes need an invite, so they cannot be listed.")
            })?;
            if local.as_deref() == Some(id) {
                return Err("An index cannot contain itself.".into());
            }
            if !chosen.contains(index) {
                chosen.push(index.clone());
            }
        }
        let _lock = write_lock(&node.dir)?;
        let present = index::listed(&path)?;
        if let Some(i) =
            chosen.iter().find(|i| present.iter().any(|f| f.index().is_some_and(|p| p.index_id == i.index_id)))
        {
            return Err(format!("“{}” is already in this index.", i.name));
        }
        let new = chosen.iter().map(|i| entry(i, fields)).collect::<Result<Vec<_>, String>>()?;
        index::add_files(&path, &new)?;
        Ok(Added { added: new.len(), ..Default::default() })
    }

    /// List an index that another index lists.
    pub(crate) fn list_index(
        &self,
        id: &str,
        path: &Path,
        new: &ListedIndex,
        fields: &serde_json::Map<String, serde_json::Value>,
        from: &crate::protocol::Config,
    ) -> Result<(), String> {
        if index::load_published(&self.dir, id).is_some_and(|p| p.index_id == new.index_id) {
            return Err("An index cannot contain itself.".into());
        }
        let _lock = write_lock(&self.dir)?;
        if index::listed(path)?.iter().any(|f| f.index().is_some_and(|p| p.index_id == new.index_id)) {
            return Err(format!("“{}” is already in this index.", new.name));
        }
        index::add_from(path, &[entry(new, fields)?], Some(from))
    }

    /// Listed indexes with a newer name or version, by entry.
    pub(crate) fn outdated_listed(&self, path: &Path) -> Result<Vec<(u64, ListedIndex)>, String> {
        let present = index::listed(path)?;
        if present.is_empty() {
            return Ok(vec![]);
        }
        let known = self.public_indexes()?;
        let newer = |old: ListedIndex| known.iter().map(|(_, i)| i).find(|i| i.index_id == old.index_id && **i != old);
        Ok(present.iter().filter_map(|file| Some((file.id, newer(file.index()?)?.clone()))).collect())
    }

    /// Refresh names and versions before publishing, so readers start from a recent version.
    pub(crate) fn update_listed(&self, path: &Path) -> Result<(), String> {
        for (id, new) in self.outdated_listed(path)? {
            index::update_listed(path, id, &new, &source(&new)?)?;
        }
        Ok(())
    }

    /// Follow an index listed in another one. Its version must belong to the index the entry names.
    pub fn follow_listed(
        &self,
        hit: &Hit,
        approved: Option<&str>,
        report: impl FnMut(u64, u64),
    ) -> Result<FetchOutcome, String> {
        self.fetch_version(
            self.listed_version(hit)?,
            None,
            crate::SignerPolicy::Publisher(approved),
            false,
            true,
            report,
        )
    }

    /// Follow only the index named by this entry, without granting publisher-wide trust.
    pub fn follow_listed_index(&self, hit: &Hit, report: impl FnMut(u64, u64)) -> Result<crate::RemoteIndex, String> {
        self.fetch_version(self.listed_version(hit)?, None, crate::SignerPolicy::IndexOnly, false, true, report)?
            .into_index()
    }

    fn listed_version(&self, hit: &Hit) -> Result<files::Hash, String> {
        let listed = hit.file.index().ok_or("This entry is not an index.")?;
        let version: files::Hash = parse_hash(&listed.version).ok_or("Bad version hash")?;
        let bytes = self.files.fetch_small(&mut self.fetcher().routed(version), &version).map_err(|e| match e {
            files::FetchError::NotFound(_) => "No online peer offers this index. Try again later.".into(),
            e => e.to_string(),
        })?;
        let id = Manifest::decode(&bytes)?.index_id_or(&version)?;
        if hex::encode(id) != listed.index_id {
            return Err("This entry names one index but points to another.".into());
        }
        Ok(version)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_read_by_an_older_client_are_read_again() {
        let tmp = tempfile::tempdir().unwrap();
        let owner = Nova::open(tmp.path().join("owner")).unwrap();
        owner.generate_key("main", None).unwrap();
        let films = owner.create_index("Films").unwrap().id;
        owner.publish(&films, "main", None).unwrap();
        let hub = owner.create_index("Hub").unwrap().id;
        owner.add_indexes(&hub, &[films], &Default::default()).unwrap();
        let head = owner.publish(&hub, "main", None).unwrap();
        let server = owner.serve_direct().unwrap();
        let mut reader = Nova::open(tmp.path().join("reader")).unwrap();
        reader.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
        assert!(reader.fetch(&head.id, Some(&head.signer), |_, _| {}).is_ok());
        let listed = || reader.file(&head.index_id, 1).unwrap().file.index();
        let good = listed().unwrap();
        assert_eq!(reader.rebuild_search_dbs().unwrap(), 0);
        let db = index::open_rw(&index::fetched_file(&reader.dir, &head.id)).unwrap();
        db.execute("UPDATE files SET source=?", [r#"{"kind":"index"}"#]).unwrap();
        drop(db);
        assert!(listed().is_none());
        assert_eq!(reader.rebuild_search_dbs().unwrap(), 1);
        assert_eq!(listed(), Some(good));
    }
}
