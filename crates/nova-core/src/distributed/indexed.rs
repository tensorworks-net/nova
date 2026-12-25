use super::*;
use crate::files::hash_bytes;
use std::time::{Duration, Instant};

pub(super) fn serve(
    files: &FileStore,
    token: &Hash,
    directory: &protocol::Directory,
    config: &Config,
    query: Query,
    limit: u16,
) -> Result<ByteBuf, String> {
    let k = usize::from(limit);
    if !(1..=protocol::LEAF).contains(&k) {
        return Err("Invalid page size".into());
    }
    query.validate()?;
    let _slot = files.routes.indexed.try_lock().map_err(|_| "Search busy")?;
    let heads = files.heads.snapshot();
    let entry = heads.versions.get(token).ok_or("Unknown topic")?;
    let db = entry.catalog.as_ref().ok_or("Partial catalog")?;
    let mut c = index::open_ro(db)?;
    c.busy_timeout(Duration::from_millis(25)).map_err(err)?;
    let now = Instant::now();
    c.progress_handler(1000, Some(move || now.elapsed() > Duration::from_millis(200))).map_err(err)?;
    let tx = c.unchecked_transaction().map_err(err)?;
    if entry.publisher {
        // Rank only if the checkpoint and published head still match.
        let signed = hex::encode(hash_bytes(&encode(directory)?));
        let current: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM meta WHERE key='checkpoint' AND value=?)
            AND NOT EXISTS(SELECT 1 FROM publish_dirty)",
                [signed],
                |r| r.get(0),
            )
            .map_err(err)?;
        if !current {
            return Err("Unpublished edits".into());
        }
    }
    let rows = tx.search(&query, &config.schema, k)?;
    Ok(ByteBuf::from(rows.into_iter().flat_map(|f| f.id.to_be_bytes()).collect::<Vec<_>>()))
}

#[derive(Serialize, Deserialize)]
pub(super) struct Group {
    parent: String,
    digits: ByteBuf,
    query: Query,
    limit: u16,
}

// A partial leaf cannot contribute to a grouped ranking.
pub(super) fn group(
    files: &FileStore,
    root: &Link,
    config: &Config,
    dataset: &Hash,
    Group { parent, digits, query, limit }: Group,
) -> Result<(Vec<u8>, ByteBuf), String> {
    use std::io::Read;
    let pools = crate::replication::dataset_dirs(files.base(), dataset);
    let k = usize::from(limit);
    if !(1..=protocol::LEAF).contains(&k)
        || !protocol::valid_prefix(&parent)
        || parent.len() == protocol::MAX_DEPTH
        || digits.len() < 2
    {
        return Err("Bad group".into());
    }
    validate_positions(&digits, 16)?;
    query.validate()?;
    let _slot = files.routes.indexed.try_lock().map_err(|_| "Search busy")?;
    let until = Instant::now() + Duration::from_millis(300);
    let mut local = Fetcher::new(files.clone(), vec![]);
    let mut covered = vec![];
    let mut best = BTreeSet::new();
    'leaf: for &digit in digits.iter() {
        if Instant::now() >= until {
            break;
        }
        let Ok(items) = locate(&mut local, root.clone(), &format!("{parent}{digit:x}"), false) else { continue };
        let mut matches = vec![];
        for item in &items {
            if Instant::now() >= until {
                break 'leaf;
            }
            let key = item.object()?;
            let Some(file) = pools.iter().find_map(|dir| std::fs::File::open(dir.join(&key)).ok()) else {
                continue 'leaf;
            };
            let mut bytes = Vec::new();
            if file.take(65537).read_to_end(&mut bytes).is_err() {
                continue 'leaf;
            }
            let Ok(row) = item.read(&bytes, config) else { continue 'leaf };
            if query.matches(&row, &config.schema) {
                matches.push((query.rank(&row, &config.schema), row.id));
            }
        }
        covered.push(digit);
        for hit in matches {
            best.insert(hit);
            if best.len() > k {
                best.pop_last();
            }
        }
    }
    Ok((covered, ByteBuf::from(best.into_iter().flat_map(|(_, id)| id.to_be_bytes()).collect::<Vec<_>>())))
}

fn candidates(answer: &Answer, k: usize) -> Option<BTreeSet<u64>> {
    let (ids, tail) = answer.detail.as_ref()?.as_chunks::<8>();
    if ids.len() > k || !tail.is_empty() {
        return None;
    }
    let unique: BTreeSet<_> = ids.iter().copied().map(u64::from_be_bytes).collect();
    (unique.len() == ids.len() && !unique.contains(&0)).then_some(unique)
}

fn pick(items: &[Item], id: u64) -> Option<Item> {
    items.iter().find(|item| matches!(item, Item::File { id: x, .. } if *x == id)).cloned()
}

/// Read and check the records that a peer named.
fn checked(fetch: &mut Fetcher, plan: &Plan<'_>, items: &[Item]) -> Option<Vec<FileEntry>> {
    super::expect(fetch, items.iter());
    let read = |item| read(fetch, item, plan.config).ok().filter(|row| plan.query.matches(row, &plan.config.schema));
    items.iter().map(read).collect()
}

/// Find the items with these IDs below some nodes, all parts of a level at once.
fn find<'a>(
    fetch: &mut Fetcher,
    mut nodes: std::collections::BTreeMap<String, Link>,
    ids: impl Iterator<Item = &'a u64>,
) -> Option<Vec<Item>> {
    let ids: Vec<_> = ids.map(|id| (*id, protocol::file_key(*id))).collect();
    let mut found = vec![];
    while !nodes.is_empty() {
        fetch.read_ahead(nodes.values().map(|link| Some((link.hash().ok()?, 8192))).collect::<Option<Vec<_>>>()?);
        for (prefix, link) in std::mem::take(&mut nodes) {
            let bytes = fetch.block(&link.hash().ok()?).ok()?;
            let node = protocol::node(&bytes, &link, &prefix, false).ok()?;
            for (id, key) in ids.iter().filter(|(_, key)| key.starts_with(&prefix)) {
                match &node {
                    Node::Leaf(items) => found.push(pick(items, *id)?),
                    Node::Branch(children) => {
                        let digit = &key[prefix.len()..prefix.len() + 1];
                        let digit = u8::from_str_radix(digit, 16).ok()?;
                        let child = children.iter().find(|child| child.digit == digit)?;
                        nodes.insert(format!("{prefix}{digit:x}"), child.link.clone());
                    }
                }
            }
        }
    }
    Some(found)
}

#[derive(Default)]
pub(super) struct Groups {
    parent: String,
    tried: Vec<Endpoint>,
}

impl Groups {
    pub(super) fn rank(
        &mut self,
        plan: &Plan<'_>,
        fetch: &mut Fetcher,
        root: Option<&Link>,
        prefix: &str,
        first: &[Item],
        stack: &mut Vec<(String, Link)>,
    ) -> Option<(Vec<FileEntry>, u64)> {
        let peer = fetch.last_source?;
        let parent = prefix.get(..prefix.len().checked_sub(1)?)?;
        if parent != self.parent {
            self.parent = parent.to_owned();
            self.tried.clear();
        }
        if self.tried.contains(&peer) {
            return None;
        }
        let siblings = stack
            .iter()
            .rev()
            .take_while(|(p, l)| p.len() == prefix.len() && p.starts_with(parent) && l.count <= protocol::LEAF as u64)
            .collect::<Vec<_>>();
        let group = !siblings.is_empty()
            && first.len() as u64 + siblings.iter().map(|(_, l)| l.count).sum::<u64>() >= (4 * plan.k).max(128) as u64;
        if root.is_none() && !group {
            return None;
        }
        self.tried.push(peer);
        let have = Request::Have {
            nonce: ByteBuf::from(rand::random::<[u8; 16]>().to_vec()),
            prefix: prefix.into(),
            content: false,
        };
        if send(fetch, peer, &plan.version, have, first.len()).ok()?.len() != first.len() {
            return None;
        }
        if let Some(root) = root {
            if let Some(rows) = plan.indexed(fetch, root, peer) {
                stack.clear();
                return Some((rows, root.count));
            }
        }
        if !group {
            return None;
        }
        let digit = |p: &str| u8::from_str_radix(&p[parent.len()..], 16).unwrap();
        let mut digits = vec![digit(prefix)];
        digits.extend(siblings.iter().map(|(p, _)| digit(p)));
        let req = Request::Group(Group {
            parent: parent.into(),
            digits: ByteBuf::from(digits.clone()),
            query: plan.query.clone(),
            limit: plan.k as u16,
        });
        let answer = ask(fetch, peer, &plan.version, req, 16).ok()?;
        let covered = &answer.positions;
        if covered.first() != digits.first() || covered.iter().any(|d| !digits.contains(d)) {
            return None;
        }
        let mut count = first.len() as u64;
        for (p, l) in &siblings {
            if covered.contains(&digit(p)) {
                count += l.count;
            }
        }
        let mut nodes = std::collections::BTreeMap::new();
        let mut items = vec![];
        let ids = candidates(&answer, plan.k)?;
        for id in &ids {
            let key = protocol::file_key(*id);
            let p = &key[..prefix.len()];
            if !p.starts_with(parent) || !covered.contains(&digit(p)) {
                return None;
            }
            if p == prefix {
                items.push(pick(first, *id)?);
            } else {
                let (path, link) = siblings.iter().find(|(path, _)| path == p)?;
                nodes.insert(path.clone(), link.clone());
            }
        }
        items.extend(find(fetch, nodes, ids.iter().filter(|id| !protocol::file_key(**id).starts_with(prefix)))?);
        let hits = checked(fetch, plan, &items)?;
        let start = stack.len() - siblings.len();
        let mut tail = stack.split_off(start);
        tail.retain(|(p, _)| !covered.contains(&digit(p)));
        stack.append(&mut tail);
        Some((hits, count))
    }
}

impl Plan<'_> {
    fn indexed(&self, fetch: &mut Fetcher, root: &Link, peer: Endpoint) -> Option<Vec<FileEntry>> {
        let req = Request::Top { query: self.query.clone(), limit: self.k as u16 };
        let answer = ask(fetch, peer, &self.version, req, 0).ok()?;
        let ids = candidates(&answer, self.k)?;
        let items = find(fetch, [(String::new(), root.clone())].into(), ids.iter())?;
        checked(fetch, self, &items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{index::NewFile, Nova};
    use std::net::Ipv4Addr;

    #[test]
    fn group_discards_incomplete_leaves_and_rejects_bad_candidates() {
        let tmp = tempfile::tempdir().unwrap();
        let node = Nova::open(tmp.path()).unwrap();
        node.generate_key("key", None).unwrap();
        let db = node.create_index("Test").unwrap();
        let files = (0u64..600)
            .map(|i| NewFile::native("item", hash_bytes(&i.to_be_bytes()), 8, Default::default()))
            .collect::<Vec<_>>();
        index::add_files(std::path::Path::new(&db.path), &files).unwrap();
        let v = node.publish(&db.id, "key", None).unwrap();
        let dataset = crate::parse_hash(&v.id).unwrap();
        let (directory, config) = protocol::catalog(&node.files, &v.id).unwrap();
        let pool = node.files.base().join("replicas").join(&v.id);
        std::fs::create_dir_all(&pool).unwrap();
        let mut local = Fetcher::new(node.files.clone(), vec![]);
        let mut expected = BTreeSet::new();
        for p in ["0", "1"] {
            let items = locate(&mut local, directory.metadata.clone(), p, false).unwrap();
            assert!(items.len() > 1);
            for (i, item) in items.iter().enumerate() {
                let Item::File { id, manifest, .. } = item else { panic!() };
                if p == "0" {
                    expected.insert(*id);
                }
                let dst = pool.join(item.object().unwrap());
                if p == "1" && i + 1 == items.len() {
                    std::fs::write(dst, b"corrupt").unwrap();
                } else {
                    std::fs::copy(node.files.path(&hash(manifest).unwrap()), dst).unwrap();
                }
            }
        }
        let req = Group {
            parent: String::new(),
            digits: ByteBuf::from(vec![0, 1]),
            query: Query::parse("item", &config.schema).unwrap(),
            limit: 128,
        };
        let (positions, detail) = group(&node.files, &directory.metadata, &config, &dataset, req).unwrap();
        assert_eq!(positions, vec![0]);
        let mut reply = Answer { detail: Some(detail), positions: ByteBuf::from(positions), proof: ByteBuf::new() };
        assert_eq!(candidates(&reply, 128).unwrap(), expected);
        for bad in [vec![0; 8], vec![5; 16], vec![1; 7]] {
            reply.detail = Some(ByteBuf::from(bad));
            assert!(candidates(&reply, 128).is_none());
        }
    }

    #[test]
    fn ranking_rejects_drafts_before_any_ids_leave_the_server() {
        let tmp = tempfile::tempdir().unwrap();
        let publisher = Nova::open(tmp.path().join("publisher")).unwrap();
        publisher.generate_key("test", None).unwrap();
        let db = publisher.create_index("Catalog").unwrap();
        let file = NewFile::native("published", hash_bytes(b"a"), 1, Default::default());
        index::add_files(std::path::Path::new(&db.path), &[file]).unwrap();
        let v = publisher.publish(&db.id, "test", None).unwrap();
        let token = topic(&crate::parse_hash(&v.id).unwrap());
        let (_, config) = protocol::catalog(&publisher.files, &v.id).unwrap();
        let rank = |node: &Nova, term: &str| -> Result<Vec<u8>, String> {
            let query = Query::parse(term, &config.schema)?;
            let request = encode(&Request::Top { query, limit: 1 })?;
            let reply: Answer = decode(&respond(&node.files, &token, &request)?)?;
            Ok(reply.detail.unwrap().into_vec())
        };
        assert_eq!(rank(&publisher, "published").unwrap(), 1_u64.to_be_bytes());
        let source = publisher.serve_direct().unwrap();
        let mut mirror = Nova::open(tmp.path().join("mirror")).unwrap();
        mirror.set_peers(vec![(Ipv4Addr::LOCALHOST, source.port).into()]);
        mirror.fetch(&v.id, Some(&v.signer), |_, _| {}).unwrap();
        drop(source);
        let draft = NewFile::native("draft", hash_bytes(b"b"), 1, Default::default());
        index::add_files(std::path::Path::new(&db.path), &[draft]).unwrap();
        assert_eq!(rank(&publisher, "draft").unwrap_err(), "Unpublished edits");
        assert!(rank(&mirror, "draft").unwrap().is_empty());
        assert_eq!(rank(&mirror, "published").unwrap(), 1_u64.to_be_bytes());
    }
}
