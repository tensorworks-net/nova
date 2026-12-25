use super::*;
use std::collections::{BTreeMap, BTreeSet};

const MAX_CHANGES: usize = 4096;
const MAX_RANGES: u64 = 65536;

impl Builder<'_> {
    fn previous(&self, link: &Link, p: &str) -> Result<Node, String> {
        let data = self.store.get(&link.hash()?).map_err(err)?.ok_or("Missing checkpoint node")?;
        node(&data, link, &p[1..], p.starts_with('c'))
    }

    fn refill(&self, node: Node, p: &str, changed: &BTreeSet<String>) -> Result<(), String> {
        match node {
            Node::Leaf(items) => {
                for item in items {
                    if !changed.contains(&format!("{}{}", &p[..1], item.key()?)) {
                        Self::insert(&self.sort, &p[..1], item)?;
                    }
                }
            }
            Node::Branch(children) => {
                for child in children {
                    let next = format!("{p}{:x}", child.digit);
                    self.refill(self.previous(&child.link, &next)?, &next, changed)?;
                }
            }
        }
        Ok(())
    }

    fn patch(&self, p: &str, old: Option<Link>, changed: &BTreeSet<String>) -> Result<Option<Link>, String> {
        let mut range = changed.range(p.to_owned()..format!("{p}g")).peekable();
        if range.peek().is_none() {
            return Ok(old);
        }
        let Some(link) = old else { return self.tree(p) };
        let prev = self.previous(&link, p)?;
        if link.count <= (LEAF + range.count()) as u64 {
            self.refill(prev, p, changed)?;
            return self.tree(p);
        }
        let Node::Branch(children) = prev else { return Err("Invalid checkpoint".into()) };
        let mut prior: BTreeMap<_, _> = children.into_iter().map(|c| (c.digit, c.link)).collect();
        let mut out = Vec::new();
        let mut count = 0u64;
        for digit in 0..16 {
            if let Some(link) = self.patch(&format!("{p}{digit:x}"), prior.remove(&digit), changed)? {
                count = count.checked_add(link.count).ok_or("Count overflow")?;
                out.push(Child { digit, link });
            }
        }
        Ok(Some(Link { root: put(self.store, &encode(&Node::Branch(out))?)?, count }))
    }

    fn update(&self, c: &Connection, checkpoint: Hash) -> Result<(Hash, u64), String> {
        let bytes = self.store.get(&checkpoint).map_err(err)?.ok_or("Missing checkpoint")?;
        if hash_bytes(&bytes) != checkpoint {
            return Err("Damaged checkpoint".into());
        }
        let mut dir: Directory = decode(&bytes)?;
        if dir.format != FORMAT || dir.schema != put(self.store, &self.config.reader.seal(encode(&self.config)?)?)? {
            return Err("Partition configuration changed".into());
        }
        let mut changed = BTreeSet::new();
        let mut roots = BTreeMap::new();
        let mut stmt = c.prepare("SELECT id,root,size,source,files FROM publish_dirty LIMIT ?").map_err(err)?;
        let mut rows = stmt.query([MAX_CHANGES as i64 + 1]).map_err(err)?;
        let mut lookup = c.prepare(&format!("{} WHERE id=?", crate::search::COLUMNS)).map_err(err)?;
        while let Some(row) = rows.next().map_err(err)? {
            if changed.len() == MAX_CHANGES {
                return Err("Large edit".into());
            }
            let id = row.get::<_, i64>(0).map_err(err)? as u64;
            let old_root: Option<Vec<u8>> = row.get(1).map_err(err)?;
            let old_size = row.get::<_, Option<i64>>(2).map_err(err)?.map(|n| n as u64);
            let old_source: Option<String> = row.get(3).map_err(err)?;
            let old_files: Option<String> = row.get(4).map_err(err)?;
            let current = lookup.query_row([id as i64], index::file_row).optional().map_err(err)?;
            // Another index has metadata only.
            let old_size = old_size.filter(|_| !old_source.as_deref().is_some_and(index::is_index));
            changed.insert(format!("m{}", file_key(id)));
            let mut new_root = None;
            let mut new_size = None;
            let mut new_source = None;
            let mut new_files = None;
            let mut added = vec![];
            if let Some(file) = current {
                let (m, manifest) = self.config.record(self.store, &file)?;
                Self::insert(&self.sort, "m", Item::File { id, added_at: file.added_at, manifest })?;
                new_size = (!m.is_index()).then_some(file.size);
                new_root = m.root.map(|r| r.into_vec());
                new_source = file.source.as_ref().map(|s| s.to_string());
                new_files = file.files.as_ref().map(serde_json::to_string).transpose().map_err(err)?;
                if let (Some(list), None, None) = (&m.files, &old_files, &new_source) {
                    added.push((list.root.to_vec(), list.size));
                    for f in self.folder(&file)? {
                        added.push((f.root.ok_or("Missing folder root")?.into_vec(), f.size));
                    }
                }
            }
            if old_root == new_root && old_size == new_size && old_source == new_source && old_files == new_files {
                continue;
            }
            // Adding or removing a mirror changes the ranges for its
            // verification objects even when the file root is unchanged.
            if old_source != new_source {
                return Err("Provider metadata changed".into());
            }
            // Removing a folder's files needs the other folders' lists too.
            if old_files.is_some() {
                return Err("Folder membership changed".into());
            }
            // Shared provider pieces require a full rebuild on membership changes.
            if (old_size.is_some() && old_root.is_none())
                || (new_size.is_some() && new_root.is_none() && added.is_empty())
                || dir.bridged > 0
            {
                return Err("Provider membership changed".into());
            }
            let old = old_root.zip(old_size).map(|(root, size)| (root, size, false));
            let new = new_root.zip(new_size).into_iter().chain(added).map(|(root, size)| (root, size, true));
            for (root, size, live) in old.into_iter().chain(new) {
                let key = hash(&root)?;
                let state = roots.entry(key).or_insert((size, false));
                if state.0 != size {
                    return Err("Root changed size".into());
                }
                state.1 |= live;
            }
        }
        if roots.values().any(|&(_, live)| !live) {
            let folders = "SELECT EXISTS(SELECT 1 FROM files WHERE files IS NOT NULL OR source IS NOT NULL)";
            if c.query_row(folders, [], |r| r.get(0)).map_err(err)? {
                return Err("A folder may still hold a removed file".into());
            }
            for root in index::retained_roots(c)? {
                if let Some(state) = roots.get_mut(&root) {
                    state.1 = true;
                }
            }
        }
        let mut budget = MAX_RANGES;
        for (root, (size, live)) in roots {
            budget = budget.checked_sub(size.div_ceil(RANGE_BYTES)).ok_or("Large content change")?;
            for start in (0..size).step_by(RANGE_BYTES as usize) {
                changed.insert(format!("c{}", range_key(&root, start)));
                if live {
                    Self::insert(&self.sort, "c", Item::Range { root: root.to_vec().into(), size, start })?;
                }
            }
        }
        dir.metadata = self.patch("m", Some(dir.metadata), &changed)?.ok_or("Missing metadata")?;
        dir.content = self.patch("c", Some(dir.content), &changed)?.ok_or("Missing content")?;
        if dir.metadata.count > index::MAX_INDEX_FILES {
            return Err("Index too large".into());
        }
        Ok((hash(&put(self.store, &encode(&dir)?)?)?, dir.metadata.count))
    }
}

#[cfg(test)]
pub(super) fn publish(store: &FileStore, path: &Path) -> Result<(Hash, u64), String> {
    checked(store, path, |hash, count| Ok((hash, count)))
}

pub(crate) fn checked<T>(
    store: &FileStore,
    path: &Path,
    sign: impl FnOnce(Hash, u64) -> Result<T, String>,
) -> Result<T, String> {
    let mut conn = index::open_rw(path)?;
    let tx = conn.transaction().map_err(err)?;
    let mut settings = config(&tx)?;
    let mark = index::read_meta(&tx)?.encryption_mark()?;
    settings.reader = crate::access::reader(store.base(), mark.as_ref());
    settings.native = store.peering.is_some();
    if !settings.reader.readable() {
        return Err(crate::access::NO_KEY.into());
    }
    let checkpoint: Option<String> =
        tx.query_row("SELECT value FROM meta WHERE key='checkpoint'", [], |r| r.get(0)).optional().map_err(err)?;
    let incremental = checkpoint
        .as_deref()
        .and_then(parse_hash)
        .and_then(|h| Builder::new(store, settings.clone()).and_then(|b| b.update(&tx, h)).ok());
    let result = match incremental {
        Some(result) => result,
        None => super::rebuild(store, &tx, settings)?,
    };
    let signed = sign(result.0, result.1)?;
    tx.execute("INSERT OR REPLACE INTO meta VALUES('checkpoint',?)", [hex::encode(result.0)]).map_err(err)?;
    tx.execute("DELETE FROM publish_dirty", []).map_err(err)?;
    tx.commit().map_err(err)?;
    Ok(signed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_survive_reopen_and_match_fresh_trees_across_splits_and_merges() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("index.sqlite");
        let store = FileStore::open(&tmp.path().join("files")).unwrap();
        index::create(&path, "test").unwrap();
        let open = || index::open_rw(&path).unwrap();
        set_config(&open(), &Config { depth: 0, ..Default::default() }).unwrap();
        let check = |should_patch: bool| {
            let c = open();
            let cfg = config(&c).unwrap();
            let reference = super::super::rebuild(&store, &c, cfg.clone()).unwrap();
            if should_patch {
                let s: String = c.query_row("SELECT value FROM meta WHERE key='checkpoint'", [], |r| r.get(0)).unwrap();
                let patched = Builder::new(&store, cfg).unwrap().update(&c, parse_hash(&s).unwrap()).unwrap();
                assert_eq!(patched, reference);
            }
            drop(c);
            assert_eq!(publish(&store, &path).unwrap(), reference);
            assert_eq!(open().query_row("SELECT count(*) FROM publish_dirty", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        };
        let file =
            |n: u64| index::NewFile::native("file", hash_bytes(&n.to_be_bytes()), RANGE_BYTES, Default::default());
        check(false);
        index::add_files(&path, &(1..=128).map(file).collect::<Vec<_>>()).unwrap();
        check(true);
        index::add_files(&path, &[file(129)]).unwrap();
        check(true);
        index::add_files(&path, &[file(129)]).unwrap();
        open()
            .execute_batch(
                "UPDATE files SET fields='{\"a\":1}' WHERE id=1;
            UPDATE files SET fields='{\"a\":2}' WHERE id=1; DELETE FROM files WHERE id=129;",
            )
            .unwrap();
        check(true);
        open().execute("DELETE FROM files WHERE id=130", []).unwrap();
        check(true);
        set_config(&open(), &Config::default()).unwrap();
        check(false);
        index::add_files(&path, &(200..1200).map(file).collect::<Vec<_>>()).unwrap();
        check(true);
        open()
            .execute_batch(
                "DELETE FROM files WHERE id IN (1,2,5,19,100);
           UPDATE files SET fields='{\"b\":true}' WHERE id%100=0;",
            )
            .unwrap();
        check(true);
        check(true);
        open().execute("UPDATE meta SET value='missing' WHERE key='checkpoint'", []).unwrap();
        check(false);
        open().execute("DELETE FROM files", []).unwrap();
        check(true);
    }
}
