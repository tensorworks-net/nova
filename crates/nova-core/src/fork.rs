//! Start an independent publication from one pinned subscription version.
use crate::{
    access::{self, Cipher, Reader},
    entry::Source,
    files::{parse_hash, FileStore, Hash},
    folder, index,
    protocol::{self, err, hash},
    IndexSummary, KeyLock, Nova, PublishingPolicy, Secret,
};
use std::{
    fs,
    io::{Read, Write},
};

impl Nova {
    /// Copy the current followed version into an unpublished draft with a new signing key.
    pub fn fork_index(&self, id: &str, name: &str, lock: KeyLock<'_>) -> Result<IndexSummary, String> {
        index::validate_name(name)?;
        let from = self.of(id);
        let known = index::known_index(&from.dir, id)?.ok_or("Follow the index first")?;
        let (version, manifest) = from.stored_manifest(&known.version)?;
        if hex::encode(manifest.index_id_or(&version)?) != id {
            return Err("Incorrect subscription".into());
        }
        let mut source = from.fetcher().routed(version);
        let (directory, config) = protocol::header(&mut source, &from.files, &manifest)?;
        if !config.reader.readable() {
            return Err(access::NO_KEY.into());
        }
        let encryption = config.reader.encrypted().then(Secret::generate);
        let reader = encryption.as_ref().map_or(Reader::Plain, |k| Reader::Key(Cipher::new(k)));
        let target = if config.native {
            self.view(self.realms()?.enter(&Secret::generate())?.0)
        } else {
            self.view(self.public.clone())
        };
        let result = (|| {
            // Keep partial copies out of the catalog, including during network reads.
            let dir = index::indexes_dir(&target.dir);
            fs::create_dir_all(&dir).map_err(err)?;
            let stage = tempfile::tempdir_in(&dir).map_err(err)?;
            let local = format!("{:016x}", rand::random::<u64>());
            let path = stage.path().join("draft.sqlite");
            index::create_encrypted(&path, name, encryption.as_ref().map(Secret::encryption_mark).as_ref())?;
            let mut conn = index::open_rw(&path)?;
            let tx = conn.transaction().map_err(err)?;
            protocol::set_config(&tx, &config)?;
            let mut next = 1i64;
            // Folder lists and bridge dictionaries are needed for offline publication.
            // Use a separate fetcher to preserve the metadata walk's prefetch queue.
            let mut extra = from.fetcher().routed(version);
            let mut copy =
                Payloads { staged: vec![], from: &from.files, to: &target.files, old: &config.reader, new: &reader };
            protocol::walk_metadata(&mut source, &from.files, &config, &directory.metadata, "", &mut |mut row| {
                next = next.max(i64::try_from(row.id).ok().and_then(|v| v.checked_add(1)).ok_or("Invalid file ID")?);
                if row.is_folder() {
                    let mut members = folder::open(&from.files, &mut extra, &config.reader, &row)?;
                    if config.native || config.reader.encrypted() {
                        for file in &mut members {
                            let root = hash(file.root.as_deref().ok_or("Missing file hash")?)?;
                            let plain = file.plain.as_ref().map(|h| hash(h)).transpose()?;
                            file.root = Some(
                                copy.transfer(root, plain, file.size)
                                    .map_err(|e| format!("{}: {e}", file.path))?
                                    .to_vec()
                                    .into(),
                            );
                        }
                        row.files = Some(folder::save(&target.files, &reader, &members)?);
                    }
                } else if let Some(root) = &row.root {
                    let root = parse_hash(root).ok_or("Bad file hash")?;
                    let plain = row.plain.as_deref().and_then(parse_hash);
                    row.root = Some(hex::encode(
                        copy.transfer(root, plain, row.size).map_err(|e| format!("{}: {e}", row.name))?,
                    ));
                }
                if let Some(value) = &mut row.source {
                    let mut bridge = Source::from_json(value)?;
                    from.prepare_bridge(&mut extra, &mut bridge)?;
                    *value = bridge.to_json();
                }
                index::insert(&tx, &row)
            })?;
            tx.execute("UPDATE meta SET value=? WHERE key='next_id'", [next]).map_err(err)?;
            tx.commit().map_err(err)?;
            drop(conn);
            if let Some(key) = &encryption {
                access::save_encryption_key(&target.dir, key)?;
            }
            let signer = self.generate_locked_key(&format!("Fork {local}"), lock)?;
            crate::authority::store_draft(&path, &PublishingPolicy::single(signer.public_key))?;
            let _lock = crate::write_lock(&target.dir)?;
            let dest = index::local_index_file(&target.dir, &local);
            let mut summary = crate::summarize(&target.files, &local, &path)?;
            if dest.exists() {
                return Err("Index ID already in use".into());
            }
            for seed in copy.staged {
                seed.keep().map_err(err)?;
            }
            fs::rename(&path, &dest).map_err(err)?;
            summary.path = dest.display().to_string();
            Ok(summary)
        })();
        if config.native && result.is_err() {
            self.realms()?.discard(&target.files);
        }
        result
    }
}

struct Payloads<'a> {
    from: &'a FileStore,
    to: &'a FileStore,
    old: &'a Reader,
    new: &'a Reader,
    staged: Vec<tempfile::TempPath>,
}

impl Payloads<'_> {
    fn transfer(&mut self, root: Hash, plain: Option<Hash>, size: u64) -> Result<Hash, String> {
        if self.from.realm().is_none() && !self.old.encrypted() {
            return Ok(root);
        }
        if self.from.size(&root).map_err(err)? != Some(size) {
            return Err("Download the private files before forking this index.".into());
        }
        let path = self.from.path(&root);
        if matches!(self.old, Reader::Plain) {
            self.to.verify(&path, Some(&root), None).map_err(err)?;
            self.to.track(&root, &path).map_err(err)?;
            return Ok(root);
        }
        let (Reader::Key(old), Reader::Key(new), Some(plain)) = (self.old, self.new, plain) else {
            return Err("Missing encryption key or file hash".into());
        };
        // Re-encrypt in bounded chunks without writing plaintext to disk.
        let mut input = fs::File::open(path).map_err(err)?;
        let mut out = tempfile::Builder::new()
            .prefix("seed-")
            .tempfile_in(self.to.publication_dir().map_err(err)?)
            .map_err(err)?;
        let mut buf = zeroize::Zeroizing::new(vec![0; 256 * 1024]);
        let mut digest = blake3::Hasher::new();
        let mut offset = 0;
        while offset < size {
            let n = (size - offset).min(buf.len() as u64) as usize;
            let part = &mut buf[..n];
            input.read_exact(part).map_err(err)?;
            old.open_part(&plain, offset, part);
            digest.update(part);
            new.open_part(&plain, offset, part);
            out.write_all(part).map_err(err)?;
            offset += n as u64;
        }
        if digest.finalize().as_bytes() != &plain {
            return Err("The decrypted file does not match its signed hash.".into());
        }
        // If a later entry is unavailable, drop the staged ciphertext as well.
        let path = out.into_temp_path();
        let (sealed, _) = self.to.verify(&path, None, None).map_err(err)?;
        if !self.to.has(&sealed) {
            self.to.track(&sealed, &path).map_err(err)?;
            self.staged.push(path);
        }
        Ok(sealed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IndexKeys;

    #[test]
    fn fork_light_subscription_is_an_independent_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let owner = Nova::open(dir.path().join("owner")).unwrap();
        let mut reader = Nova::open(dir.path().join("reader")).unwrap();
        owner.generate_key("author", None).unwrap();
        let id = owner.create_index("Original").unwrap().id;
        owner.configure(&id, &protocol::Config { depth: 2, ..Default::default() }).unwrap();
        let album = dir.path().join("Album");
        fs::create_dir(&album).unwrap();
        fs::write(album.join("song"), "music").unwrap();
        let fields = serde_json::json!({"genre":"rock"});
        owner.add_files(&id, &[album], fields.as_object().unwrap()).unwrap();
        let v = owner.publish(&id, "author", None).unwrap();
        let server = owner.serve_direct().unwrap();
        reader.set_peers(vec![(std::net::Ipv4Addr::LOCALHOST, server.port).into()]);
        reader.fetch_light(&v.id, Some(&v.signer)).unwrap();
        let fork = reader.fork_index(&v.index_id, "My album", KeyLock::Keystore).unwrap();
        assert!(fork.published.is_none());
        assert_eq!(fork.file_count, 1);
        assert_eq!(reader.index_config(&fork.id).unwrap().depth, 2);
        let hit = reader.search(Some(&fork.id), "Album", 10, 0).unwrap().hits.remove(0);
        assert_eq!(hit.file.fields["genre"], "rock");
        reader.set_peers(vec![]);
        let files = reader.folder_files(&hit).unwrap();
        assert_eq!(files[0].path, "song");
        assert!(!reader.files.has(&hash(files[0].root.as_ref().unwrap()).unwrap()));
        let signer = reader.keys().unwrap().remove(0);
        assert_ne!(signer.public_key, v.signer);
        let new = reader.publish(&fork.id, &signer.name, None).unwrap();
        assert_ne!(new.index_id, v.index_id);
        assert_eq!(new.prev, None);
        assert_eq!(new.signer, signer.public_key);
        reader.remove_file(&fork.id, hit.file.id).unwrap();
        let followed = reader.followed().unwrap().remove(0);
        assert!(followed.light);
        assert_eq!(followed.version, v.id);
        assert_eq!(reader.fetched_index(&v.id).unwrap().files.len(), 1);
    }

    #[test]
    fn fork_private_folder_rotates_access_and_reencrypts_local_data() {
        let dir = tempfile::tempdir().unwrap();
        let owner = Nova::open(dir.path().join("owner")).unwrap();
        let mut reader = Nova::open(dir.path().join("reader")).unwrap();
        owner.generate_key("author", None).unwrap();
        let keys = IndexKeys { peering: Some(Secret::generate()), encryption: Some(Secret::generate()) };
        let id = owner.create_private_index("Private", &keys).unwrap().id;
        let album = dir.path().join("Album");
        fs::create_dir(&album).unwrap();
        let data = vec![42; 300_000];
        fs::write(album.join("song"), &data).unwrap();
        owner.add_files(&id, &[album], &Default::default()).unwrap();
        let v = owner.publish(&id, "author", None).unwrap();
        let server = owner.serve_direct().unwrap();
        reader.set_peers(vec![(std::net::Ipv4Addr::LOCALHOST, server.port).into()]);
        reader.fetch(&owner.invite(&id, true).unwrap(), Some(&v.signer), |_, _| {}).unwrap();
        let fork = || reader.fork_index(&v.index_id, "Copy", KeyLock::Keystore);
        assert!(fork().err().unwrap().contains("Download"));
        assert!(reader.indexes().unwrap().is_empty());
        assert!(reader.keys().unwrap().is_empty());
        let hit = reader.search(None, "Album", 10, 0).unwrap().hits.remove(0);
        reader.download(&hit, &[], Some(&dir.path().join("original")), |_| {}).unwrap();
        let copy = fork().unwrap();
        assert!(copy.peered && copy.encrypted);
        let fresh = reader.index_keys(&copy.id).unwrap();
        assert_ne!(fresh.peering, keys.peering);
        assert_ne!(fresh.encryption, keys.encryption);
        reader.set_peers(vec![]);
        let signer = reader.keys().unwrap().remove(0);
        let new = reader.publish(&copy.id, &signer.name, None).unwrap();
        assert_ne!(new.index_id, v.index_id);
        let hit = reader.search(Some(&copy.id), "Album", 10, 0).unwrap().hits.remove(0);
        let out = dir.path().join("fork");
        reader.download(&hit, &[], Some(&out), |_| {}).unwrap();
        assert_eq!(fs::read(out.join("Album/song")).unwrap(), data);
    }
}
