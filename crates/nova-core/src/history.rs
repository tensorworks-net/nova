//! The versions of an index and what changed between them.
mod resolve;
pub use resolve::ResolvedEntry;

use crate::{
    access::Reader,
    entry::FileManifest,
    files::{hash_bytes, parse_hash, Hash, RangeSource},
    index::{self, Manifest},
    protocol::{self, err, Config, Directory, Item, Link, Node},
    query::Schema,
    FileEntry, Nova,
};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Changes that can be listed. The counts have no limit.
const MAX_LISTED: usize = 200_000;
/// Edited entries that are compared with their published form. Beyond this an undone edit counts as a change.
const MAX_COMPARED: usize = 1000;

#[derive(Clone, Serialize, Debug, PartialEq)]
pub struct Version {
    pub approvers: Vec<String>,
    pub seq: u64,
    pub id: String,
    pub name: String,
    pub count: u64,
    /// When this device published or received it.
    pub stored_at: Option<u64>,
}

#[derive(Clone, Copy, Serialize, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Added,
    Changed,
    Removed,
}

/// An entry before and after. A side is missing if its record cannot be fetched.
#[derive(Clone, Serialize, Debug, PartialEq)]
pub struct Change {
    pub kind: ChangeKind,
    pub id: u64,
    pub before: Option<FileEntry>,
    pub after: Option<FileEntry>,
}

/// One page of changes, with the totals of all pages.
#[derive(Clone, Default, Serialize, Debug, PartialEq)]
pub struct Changes {
    pub added: u64,
    pub changed: u64,
    pub removed: u64,
    /// The old and new name of the index.
    pub renamed: Option<(String, String)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publishing: Option<Box<(crate::PublishingPolicy, crate::PublishingPolicy)>>,
    pub schema: Option<(Schema, Schema)>,
    pub semantics: Option<Box<(crate::semantic::Profile, crate::semantic::Profile)>>,
    pub entries: Vec<Change>,
}

impl Changes {
    pub fn total(&self) -> u64 {
        self.added + self.changed + self.removed
    }

    /// Whether publishing or following this version makes a difference.
    pub fn is_empty(&self) -> bool {
        self.total() == 0
            && self.publishing.is_none()
            && self.renamed.is_none()
            && self.schema.is_none()
            && self.semantics.is_none()
    }

    fn settings(&mut self, old: (&str, &Config), new: (&str, &Config)) {
        self.renamed = (old.0 != new.0).then(|| (old.0.into(), new.0.into()));
        // An encrypted schema that cannot be opened reads as an empty one.
        self.semantics =
            (old.1.semantics != new.1.semantics).then(|| Box::new((old.1.semantics.clone(), new.1.semantics.clone())));
        self.schema = (old.1.schema != new.1.schema).then(|| (old.1.schema.clone(), new.1.schema.clone()));
    }
}

/// What differs between two versions, with the entries still to be read.
pub struct Diff {
    index: String,
    /// The totals, without entries.
    pub changes: Changes,
    rows: DiffRows,
}

enum DiffRows {
    /// The kind, ID and records of each change, with the old and new settings.
    Records(Vec<(u8, u64, Option<Item>, Option<Item>)>, Box<(Option<Config>, Config)>),
    /// Edited entries of your index, by ID.
    Edits(Vec<u64>),
    /// Every entry of an index that was never published.
    All(usize),
}

impl Diff {
    /// The changes that can be read. The totals can be higher.
    pub fn listed(&self) -> usize {
        match &self.rows {
            DiffRows::Records(rows, _) => rows.len(),
            DiffRows::Edits(ids) => ids.len(),
            DiffRows::All(count) => *count,
        }
    }
}

/// The records below one prefix of a version's tree.
enum Side {
    Link(Link),
    Items(Vec<Item>),
}

#[derive(Default)]
struct Found {
    /// By kind and entry ID, with the old and new record.
    rows: BTreeMap<(u8, u64), (Option<Item>, Option<Item>)>,
    counts: [u64; 3],
}

impl Found {
    fn add(&mut self, old: Option<Item>, new: Option<Item>) {
        let kind = match (&old, &new) {
            (None, _) => 0,
            (Some(_), Some(_)) => 1,
            _ => 2,
        };
        self.counts[kind as usize] += 1;
        let Some(Item::File { id, .. }) = new.as_ref().or(old.as_ref()) else { return };
        if self.rows.len() < MAX_LISTED {
            self.rows.insert((kind, *id), (old, new));
        }
    }
}

struct Trees<'a> {
    node: &'a Nova,
    source: &'a mut dyn RangeSource,
}

impl Trees<'_> {
    fn open(&mut self, side: Option<Side>, prefix: &str) -> Result<Option<Node>, String> {
        Ok(match side {
            None => None,
            Some(Side::Items(items)) => Some(Node::Leaf(items)),
            Some(Side::Link(link)) if link.count == 0 => None,
            Some(Side::Link(link)) => {
                let data = self.node.files.fetch_small(self.source, &link.hash()?).map_err(err)?;
                Some(protocol::node(&data, &link, prefix, false)?)
            }
        })
    }

    /// Visit only the parts whose hashes differ.
    fn compare(&mut self, old: Option<Side>, new: Option<Side>, prefix: &str, found: &mut Found) -> Result<(), String> {
        match (&old, &new) {
            (None, None) => return Ok(()),
            (Some(Side::Link(a)), Some(Side::Link(b))) if a == b => return Ok(()),
            // The list is full, but the tree says how many there are.
            (None, Some(Side::Link(link))) if found.rows.len() >= MAX_LISTED => {
                found.counts[0] += link.count;
                return Ok(());
            }
            (Some(Side::Link(link)), None) if found.rows.len() >= MAX_LISTED => {
                found.counts[2] += link.count;
                return Ok(());
            }
            _ => (),
        }
        let (old, new) = (self.open(old, prefix)?, self.open(new, prefix)?);
        if !matches!((&old, &new), (Some(Node::Branch(_)), _) | (_, Some(Node::Branch(_)))) {
            let items = |node: Option<Node>| match node {
                Some(Node::Leaf(items)) => items,
                _ => vec![],
            };
            let mut before = BTreeMap::new();
            for item in items(old) {
                before.insert(item.key()?, item);
            }
            for item in items(new) {
                match before.remove(&item.key()?) {
                    None => found.add(None, Some(item)),
                    Some(old) if old.object()? != item.object()? => found.add(Some(old), Some(item)),
                    Some(_) => (),
                }
            }
            before.into_values().for_each(|old| found.add(Some(old), None));
            return Ok(());
        }
        let (mut old, mut new) = (split(old, prefix.len())?, split(new, prefix.len())?);
        let mut next = vec![];
        for digit in 0..16 {
            match (old.get(&digit), new.get(&digit)) {
                (Some(Side::Link(a)), Some(Side::Link(b))) if a == b => (),
                sides => {
                    for side in [sides.0, sides.1].into_iter().flatten() {
                        if let Side::Link(link) = side {
                            next.push(link.hash()?);
                        }
                    }
                }
            }
        }
        self.source.expect(next);
        for digit in 0..16 {
            self.compare(old.remove(&digit), new.remove(&digit), &format!("{prefix}{digit:x}"), found)?;
        }
        Ok(())
    }

    /// Follow only the partition path for this ID. A missing branch proves absence.
    fn lookup(&mut self, directory: &Directory, id: u64) -> Result<Option<Item>, String> {
        let key = protocol::file_key(id);
        let mut link = directory.metadata.clone();
        for depth in 0..key.len() {
            if link.count == 0 {
                return Ok(None);
            }
            let data = self.node.files.fetch_small(self.source, &link.hash()?).map_err(err)?;
            match protocol::node(&data, &link, &key[..depth], false)? {
                Node::Leaf(items) => {
                    return Ok(items.into_iter().find(|i| matches!(i, Item::File { id: other, .. } if *other == id)))
                }
                Node::Branch(children) => {
                    let digit = (key.as_bytes()[depth] as char).to_digit(16).unwrap_or_default() as u8;
                    let Some(child) = children.into_iter().find(|c| c.digit == digit) else { return Ok(None) };
                    link = child.link;
                }
            }
        }
        Ok(None)
    }

    fn entry(&mut self, item: &Option<Item>, config: Option<&Config>) -> Option<FileEntry> {
        self.read_entry(item.as_ref()?, config?).ok()
    }

    fn read_entry(&mut self, item: &Item, config: &Config) -> Result<FileEntry, String> {
        let Item::File { manifest, .. } = item else { return Err("Expected a file".into()) };
        let bytes = self.node.files.fetch_small(self.source, &protocol::hash(manifest)?).map_err(err)?;
        item.read(&bytes, config)
    }
}

/// Divide a node by the next digit of its keys.
fn split(node: Option<Node>, depth: usize) -> Result<BTreeMap<u8, Side>, String> {
    let mut parts = BTreeMap::new();
    match node {
        None => (),
        Some(Node::Branch(children)) => {
            parts.extend(children.into_iter().map(|child| (child.digit, Side::Link(child.link))));
        }
        Some(Node::Leaf(items)) => {
            for item in items {
                let key = item.key()?;
                let digit = key.as_bytes().get(depth).and_then(|c| (*c as char).to_digit(16)).ok_or("Bad key")?;
                let part = parts.entry(digit as u8).or_insert_with(|| Side::Items(vec![]));
                let Side::Items(part) = part else { unreachable!() };
                part.push(item);
            }
        }
    }
    Ok(parts)
}

/// Your index as it is now, next to its last published version.
struct Draft {
    conn: Connection,
    name: String,
    config: Config,
    base: Option<(String, Directory, Config)>,
    /// Entries that may differ, by ID. Those without a kind have to be compared.
    /// None means all, as nothing was published.
    touched: Option<BTreeMap<u64, Option<ChangeKind>>>,
}

impl Draft {
    fn row(&self, id: u64) -> Result<Option<FileEntry>, String> {
        let sql = format!("{} WHERE id=?", crate::search::COLUMNS);
        let mut stmt = self.conn.prepare_cached(&sql).map_err(err)?;
        stmt.query_row([id as i64], index::file_row).optional().map_err(err)
    }

    /// The entry as it was published.
    fn published(&self, node: &Nova, id: u64) -> Result<Option<Item>, String> {
        let Some((_, directory, _)) = &self.base else { return Ok(None) };
        Trees { node, source: &mut node.files.clone() }.lookup(directory, id)
    }

    /// Compare one entry. None means that it is published as it is.
    fn change(&self, node: &Nova, id: u64) -> Result<Option<Change>, String> {
        let after = self.row(id)?;
        let old = self.published(node, id)?;
        let kind = match (&old, &after) {
            (None, None) => return Ok(None),
            (None, Some(_)) => ChangeKind::Added,
            (Some(_), None) => ChangeKind::Removed,
            (Some(Item::File { manifest, .. }), Some(file)) => {
                if hash_bytes(&self.config.reader.seal(FileManifest::from_entry(file)?.encode())?) == manifest[..] {
                    return Ok(None);
                }
                ChangeKind::Changed
            }
            _ => return Err("Expected a file".into()),
        };
        let config = self.base.as_ref().map(|(_, _, config)| config);
        let before = Trees { node, source: &mut node.files.clone() }.entry(&old, config);
        Ok(Some(Change { kind, id, before, after }))
    }
}

/// Local edits that can be replayed without overwriting another publisher.
pub(crate) struct Pending {
    pub name: String,
    pub next: i64,
    pub entries: Vec<(u64, Option<FileEntry>)>,
}

impl Nova {
    pub(crate) fn rebase_edits(
        &self,
        id: &str,
        incoming: &Manifest,
        directory: &Directory,
        config: &Config,
        source: &mut dyn RangeSource,
    ) -> Result<Pending, String> {
        let draft = self.draft(&crate::local_index(&self.dir, id)?, id)?;
        let (name, _, base) = draft.base.as_ref().ok_or("Missing base version")?;
        let conflict = "The same settings or entries changed on both devices. Your working copy is unchanged.";
        let mut pending = Pending {
            name: incoming.name.clone(),
            next: incoming.next_file_id().ok_or("Missing file counter")?,
            entries: vec![],
        };
        if draft.name != *name {
            if name != &incoming.name && draft.name != incoming.name {
                return Err(conflict.into());
            }
            pending.name = draft.name.clone();
        }
        if protocol::encode(base)? != protocol::encode(&draft.config)? {
            return Err(
                "Local schema or vocabulary edits need review before updating. Your working copy is unchanged.".into(),
            );
        }
        let mut trees = Trees { node: self, source };
        for &entry in draft.touched.as_ref().ok_or("Missing edit history")?.keys() {
            let Some(edit) = draft.change(self, entry)? else { continue };
            if protocol::encode(base)? != protocol::encode(config)?
                || (edit.kind == ChangeKind::Added && entry < incoming.next_file_id().unwrap() as u64)
                || protocol::encode(&draft.published(self, entry)?)?
                    != protocol::encode(&trees.lookup(directory, entry)?)?
            {
                return Err(conflict.into());
            }
            pending.next = pending.next.max((entry as i64).checked_add(1).ok_or("File ID space exhausted")?);
            pending.entries.push((entry, edit.after));
        }
        Ok(pending)
    }
}

impl Nova {
    fn draft(&self, path: &Path, id: &str) -> Result<Draft, String> {
        self.draft_among(path, id, None)
    }

    /// With entries, only find out which of those may differ.
    fn draft_among(&self, path: &Path, id: &str, entries: Option<&[u64]>) -> Result<Draft, String> {
        let conn = index::open_ro(path)?;
        let meta = index::read_meta(&conn)?;
        let mut config = protocol::config(&conn)?;
        config.reader = crate::access::reader(&self.dir, meta.encryption_mark()?.as_ref());
        let mut draft = Draft { conn, name: meta.name, config, base: None, touched: None };
        let Some(published) = index::load_published(&self.dir, id) else { return Ok(draft) };
        let (directory, config) = protocol::catalog(&self.files, &published.id)?;
        let mut touched = BTreeMap::new();
        {
            let mut sql =
                "SELECT d.id, f.id IS NOT NULL, d.size IS NOT NULL FROM publish_dirty d LEFT JOIN files f ON f.id=d.id"
                    .to_owned();
            if entries.is_some() {
                sql.push_str(" WHERE d.id=?");
            }
            let mut stmt = draft.conn.prepare(&sql).map_err(err)?;
            let mut note = |mut rows: rusqlite::Rows| {
                while let Some(row) = rows.next().map_err(err)? {
                    let kind = match (row.get(1).map_err(err)?, row.get(2).map_err(err)?) {
                        (true, false) => ChangeKind::Added,
                        (true, true) => ChangeKind::Changed,
                        (false, true) => ChangeKind::Removed,
                        // Added and removed again.
                        (false, false) => continue,
                    };
                    touched.insert(row.get::<_, i64>(0).map_err(err)? as u64, Some(kind));
                }
                Ok::<_, String>(())
            };
            match entries {
                Some(entries) => {
                    for &entry in entries {
                        note(stmt.query([entry as i64]).map_err(err)?)?;
                    }
                }
                None => note(stmt.query([]).map_err(err)?)?,
            }
        }
        let checkpoint: Option<String> = draft
            .conn
            .query_row("SELECT value FROM meta WHERE key='checkpoint'", [], |r| r.get(0))
            .optional()
            .map_err(err)?;
        if let Some(hash) = checkpoint.filter(|c| *c != published.directory).as_deref().and_then(parse_hash) {
            // A publication stopped after it had read the entries.
            let later: Directory = protocol::decode(&self.files.get(&hash).map_err(err)?.ok_or("Missing checkpoint")?)?;
            let mut found = Found::default();
            let sides = [&directory, &later].map(|d| Some(Side::Link(d.metadata.clone())));
            let [old, new] = sides;
            Trees { node: self, source: &mut self.files.clone() }.compare(old, new, "", &mut found)?;
            touched.extend(found.rows.into_keys().map(|(_, id)| (id, None)));
        }
        let manifest = self.manifest(&mut self.files.clone(), &parse_hash(&published.id).ok_or("Bad version")?)?;
        draft.base = Some((manifest.name, directory, config));
        draft.touched = Some(touched);
        Ok(draft)
    }

    fn manifest(&self, source: &mut dyn RangeSource, version: &Hash) -> Result<Manifest, String> {
        Manifest::decode(&self.files.fetch_small(source, version).map_err(err)?)
    }

    fn own_path(&self, id: &str) -> Option<(Nova, PathBuf)> {
        let node = self.of(id);
        let path = index::local_index(&node.dir, id)?;
        Some((node, path))
    }

    /// The newest version of an own or followed index.
    fn head(&self, id: &str) -> Result<Option<Hash>, String> {
        let head = if index::is_local_index_id(id) {
            crate::local_index(&self.dir, id)?;
            index::load_published(&self.dir, id).map(|p| p.id)
        } else {
            Some(index::known_index(&self.dir, id)?.ok_or("Unknown index")?.version)
        };
        head.map(|h| parse_hash(&h).ok_or_else(|| "Bad version".into())).transpose()
    }

    /// All versions of an own or followed index, newest first.
    pub fn versions(&self, id: &str) -> Result<Vec<Version>, String> {
        let node = self.of(id);
        let mut next = node.head(id)?;
        let mut source = node.fetcher();
        if let Some(head) = next {
            source = source.routed(head);
        }
        let mut versions: Vec<Version> = vec![];
        while let Some(hash) = next {
            let manifest = node.manifest(&mut source, &hash)?;
            if versions.last().is_some_and(|last| manifest.seq.checked_add(1) != Some(last.seq)) {
                return Err("The version history is damaged".into());
            }
            let stored = node.files.path(&hash).metadata().and_then(|m| m.modified()).ok();
            versions.push(Version {
                approvers: manifest.approvers(),
                seq: manifest.seq,
                id: hex::encode(hash),
                name: manifest.name.clone(),
                count: manifest.count,
                stored_at: stored.and_then(|t| Some(t.duration_since(UNIX_EPOCH).ok()?.as_secs())),
            });
            next = manifest.prev_hash()?;
        }
        Ok(versions)
    }

    /// What a version changed. Records that are not stored here are fetched from peers.
    pub fn version_changes(&self, id: &str, version: &str, offset: usize, limit: usize) -> Result<Changes, String> {
        let diff = self.version_diff(id, version)?;
        let entries = self.diff_entries(&diff, offset, limit)?;
        Ok(Changes { entries, ..diff.changes })
    }

    /// Compare a version with the one before it. The entries are read by [`Nova::diff_entries`].
    pub fn version_diff(&self, id: &str, version: &str) -> Result<Diff, String> {
        let node = self.of(id);
        let head = node.head(id)?.ok_or("This index has no versions")?;
        let mut source = node.fetcher().routed(head);
        let version = parse_hash(version).ok_or("Bad version")?;
        let unavailable = |e: String| format!("Peers that are online do not have all records of this version. {e}");
        // Only walk hashes committed by our verified head. Two unrelated
        // indexes can have the same founding key.
        let mut cursor = head;
        let manifest = loop {
            let current = node.manifest(&mut source, &cursor).map_err(unavailable)?;
            if cursor == version {
                break current;
            }
            cursor = current.prev_hash()?.ok_or("That version belongs to a different index or branch")?;
        };
        let (new, config) = protocol::header(&mut source, &node.files, &manifest).map_err(unavailable)?;
        if !config.reader.readable() {
            return Err(crate::access::NO_KEY.into());
        }
        let mut publishing = None;
        let old = match manifest.prev_hash()? {
            None => None,
            Some(prev) => {
                let prior = node.manifest(&mut source, &prev).map_err(unavailable)?;
                let (directory, config) = protocol::header(&mut source, &node.files, &prior).map_err(unavailable)?;
                let pair = (prior.policy(), manifest.policy());
                if pair.0 != pair.1 {
                    publishing = Some(Box::new(pair));
                }
                Some((prior.name, directory, config))
            }
        };
        let mut found = Found::default();
        let mut trees = Trees { node: &node, source: &mut source };
        let before = old.as_ref().map(|(_, d, _)| Side::Link(d.metadata.clone()));
        trees.compare(before, Some(Side::Link(new.metadata)), "", &mut found).map_err(unavailable)?;
        let [added, changed, removed] = found.counts;
        let mut changes = Changes { added, changed, removed, publishing, ..Default::default() };
        if let Some((name, _, before)) = &old {
            changes.settings((name, before), (&manifest.name, &config));
        }
        let rows = found.rows.into_iter().map(|((kind, id), (old, new))| (kind, id, old, new)).collect();
        let configs = (old.map(|(_, _, config)| config), config);
        Ok(Diff { index: id.into(), changes, rows: DiffRows::Records(rows, Box::new(configs)) })
    }

    /// Read a part of the listed changes. Records that are not stored here are fetched from peers.
    pub fn diff_entries(&self, diff: &Diff, offset: usize, limit: usize) -> Result<Vec<Change>, String> {
        let part = |len: usize| offset.min(len)..offset.saturating_add(limit).min(len);
        let (rows, configs) = match &diff.rows {
            DiffRows::Records(rows, configs) => (rows, configs),
            DiffRows::All(_) | DiffRows::Edits(_) => {
                let (node, path) = self.own_path(&diff.index).ok_or("That index no longer exists.")?;
                let draft = node.draft(&path, &diff.index)?;
                if let DiffRows::Edits(ids) = &diff.rows {
                    let changes = ids[part(ids.len())].iter().map(|&id| draft.change(&node, id));
                    return Ok(changes.collect::<Result<Vec<_>, _>>()?.into_iter().flatten().collect());
                }
                let sql = format!("{} ORDER BY id LIMIT ? OFFSET ?", crate::search::COLUMNS);
                let mut stmt = draft.conn.prepare(&sql).map_err(err)?;
                let rows = stmt.query_map([limit as i64, offset as i64], index::file_row).map_err(err)?;
                return rows
                    .map(|row| {
                        let after = row.map_err(err)?;
                        Ok(Change { kind: ChangeKind::Added, id: after.id, before: None, after: Some(after) })
                    })
                    .collect();
            }
        };
        let node = self.of(&diff.index);
        let mut source = node.fetcher();
        if let Some(head) = node.head(&diff.index)? {
            source = source.routed(head);
        }
        let mut trees = Trees { node: &node, source: &mut source };
        let listed = &rows[part(rows.len())];
        let items: Vec<_> = listed.iter().flat_map(|(_, _, old, new)| [old, new]).flatten().cloned().collect();
        trees.source.expect(protocol::manifests(&items)?);
        let entries = listed.iter().map(|(kind, id, old, new)| {
            let kind = [ChangeKind::Added, ChangeKind::Changed, ChangeKind::Removed][*kind as usize];
            let (before, after) = (trees.entry(old, configs.0.as_ref()), trees.entry(new, Some(&configs.1)));
            Change { kind, id: *id, before, after }
        });
        Ok(entries.collect())
    }

    /// What publishing one of your indexes would change.
    pub fn unpublished_changes(&self, id: &str, offset: usize, limit: usize) -> Result<Changes, String> {
        let diff = self.unpublished_diff(id)?;
        let entries = if limit == 0 { vec![] } else { self.diff_entries(&diff, offset, limit)? };
        Ok(Changes { entries, ..diff.changes })
    }

    /// Whether a new version of your index would differ from the last one.
    pub fn is_publishable(&self, id: &str) -> Result<bool, String> {
        let (node, path) = self.own_path(id).ok_or("That index no longer exists.")?;
        let draft = node.draft(&path, id)?;
        Ok(draft.base.as_ref().is_none_or(|(_, _, config)| config.depth != draft.config.depth)
            || !self.unpublished_diff(id)?.changes.is_empty()
            || !self.outdated_listed(&path)?.is_empty())
    }

    /// Compare one of your indexes with its last published version.
    pub fn unpublished_diff(&self, id: &str) -> Result<Diff, String> {
        let (node, path) = self.own_path(id).ok_or("That index no longer exists.")?;
        let draft = node.draft(&path, id)?;
        if !matches!(draft.config.reader, Reader::Plain) && !draft.config.reader.readable() {
            return Err(crate::access::NO_KEY.into());
        }
        let mut changes = Changes::default();
        let Some(touched) = &draft.touched else {
            changes.added = index::stats(&path)?.file_count;
            let rows = DiffRows::All(changes.added as usize);
            return Ok(Diff { index: id.into(), changes, rows });
        };
        if let Some((name, _, config)) = &draft.base {
            changes.settings((name, config), (&draft.name, &draft.config));
        }
        let mut kinds: [Vec<u64>; 3] = Default::default();
        for (i, (&id, &known)) in touched.iter().enumerate() {
            let kind =
                if i < MAX_COMPARED || known.is_none() { draft.change(&node, id)?.map(|c| c.kind) } else { known };
            if let Some(kind) = kind {
                kinds[kind as usize].push(id);
            }
        }
        [changes.added, changes.changed, changes.removed] = kinds.each_ref().map(|ids| ids.len() as u64);
        let rows = DiffRows::Edits(kinds.into_iter().flatten().collect());
        Ok(Diff { index: id.into(), changes, rows })
    }

    /// Which of these entries of your index are new or changed since its last published version.
    pub fn unpublished_among(&self, id: &str, entries: &[u64]) -> Result<HashMap<u64, ChangeKind>, String> {
        let (node, path) = self.own_path(id).ok_or("That index no longer exists.")?;
        let draft = node.draft_among(&path, id, Some(entries))?;
        let Some(touched) = &draft.touched else {
            return Ok(entries.iter().map(|&id| (id, ChangeKind::Added)).collect());
        };
        let mut out = HashMap::new();
        for &id in entries.iter().filter(|id| touched.contains_key(id)) {
            if let Some(change) = draft.change(&node, id)? {
                out.insert(id, change.kind);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
