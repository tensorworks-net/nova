use super::*;
use crate::files::Hash;
use std::{
    collections::HashMap,
    sync::RwLock,
    time::{Duration, Instant, SystemTime},
};

type Stamp = Option<(SystemTime, u64)>;

#[derive(Default)]
pub(crate) struct Heads {
    topics: HashMap<String, LocalHead>,
    pub(crate) versions: HashMap<Hash, Version>,
    pub(super) wants: Vec<Want>,
    stamp: (Stamp, Stamp),
    loaded: Option<Instant>,
}

pub(crate) struct Version {
    pub hash: Hash,
    pub alias: Hash,
    pub dataset: Hash,
    pub publisher: bool,
    pub catalog: Option<PathBuf>,
}
#[derive(Default)]
pub(crate) struct Cache {
    current: RwLock<Arc<Heads>>,
    loading: Mutex<()>,
    peering: Option<crate::access::Secret>,
}

impl Cache {
    pub(crate) fn private(key: crate::access::Secret) -> Self {
        Self { peering: Some(key), ..Default::default() }
    }

    fn alias(&self, id: &str) -> Hash {
        crate::access::alias(self.peering.as_ref(), &parse_hash(id).unwrap_or_default())
    }

    pub(crate) fn snapshot(&self) -> Arc<Heads> {
        self.current.read().unwrap().clone()
    }

    pub(crate) fn refresh(&self, dir: &Path) -> Arc<Heads> {
        let _guard = self.loading.lock().unwrap();
        let stat = |path| {
            let m = fs::metadata(path).ok()?;
            Some((m.modified().ok()?, m.len()))
        };
        let stamp = (stat(index::indexes_dir(dir)), stat(index::known_path(dir)));
        let old = self.snapshot();
        if old.stamp == stamp && old.loaded.is_some_and(|t| t.elapsed() < Duration::from_secs(30)) {
            return old;
        }
        let mut next = Heads { stamp, loaded: Some(Instant::now()), ..Default::default() };
        for (id, path) in index::local_indexes(dir) {
            if let Some(p) = index::load_published(dir, &id) {
                let alias = hex::encode(self.alias(&p.index_id));
                next.insert(
                    self.alias(&p.id),
                    LocalHead { index_id: p.index_id, alias, seq: p.seq, head: p.id, signer: p.signer, own: true },
                    Some(path),
                );
            }
        }
        for k in index::known_indexes(dir).unwrap_or_default() {
            let path = (!k.light).then(|| index::fetched_file(dir, &k.version));
            let alias = hex::encode(self.alias(&k.index_id));
            next.insert(
                self.alias(&k.version),
                LocalHead { index_id: k.index_id, alias, seq: k.seq, head: k.version, signer: k.signer, own: false },
                path,
            );
        }
        next.wants = next.topics.values().map(|h| want(&h.alias, h.seq, &h.head)).collect();
        next.wants.sort_unstable_by(|a, b| a.topic.cmp(&b.topic));
        let next = Arc::new(next);
        *self.current.write().unwrap() = next.clone();
        next
    }
}
impl Heads {
    fn insert(&mut self, alias: Hash, head: LocalHead, catalog: Option<PathBuf>) {
        let Some(v) = parse_hash(&head.head) else { return };
        let Some(dataset) = parse_hash(&head.index_id) else { return };
        self.versions.entry(blake3::derive_key(protocol::PARTITIONS, &alias)).or_insert(Version {
            hash: v,
            alias,
            dataset,
            publisher: head.own,
            catalog,
        });
        self.topics.entry(topic(&head.alias)).or_insert(head);
    }

    pub(super) fn lookup(&self, key: &str) -> Option<LocalHead> {
        self.topics.get(key).cloned()
    }

    pub(crate) fn head(&self, token: &Hash) -> Option<(String, u64, String)> {
        let h = self.topics.get(&hex::encode(token))?;
        Some((h.alias.clone(), h.seq, h.head.clone()))
    }
}

// Reserve half the slots for rotation to prevent starvation.
pub(crate) const BATCH: usize = 8;
#[derive(Default)]
pub(super) struct Rotation {
    previous: Arc<Heads>,
    priority: Vec<usize>,
    cursor: usize,
    /// Ticks left at the full pace
    burst: usize,
    due: usize,
    again: bool,
}
impl Rotation {
    /// Announce every index again soon.
    pub(super) fn restart(&mut self) {
        self.again = true;
    }

    pub(super) fn next(&mut self, current: Arc<Heads>) -> Vec<Want> {
        let all = &current.wants;
        if !Arc::ptr_eq(&current, &self.previous) {
            self.priority = all
                .iter()
                .enumerate()
                .filter_map(|(i, w)| {
                    self.previous
                        .topics
                        .get(&w.topic)
                        .is_none_or(|old| old.seq != w.seq || current.topics[&w.topic].head != old.head)
                        .then_some(i)
                })
                .collect();
            self.previous = current.clone();
            if !self.priority.is_empty() {
                self.burst = 3;
            }
        }
        if std::mem::take(&mut self.again) {
            self.burst = self.burst.max(all.len().div_ceil(BATCH));
        }
        let urgent = self.burst > 0 || !self.priority.is_empty();
        let quota = if urgent {
            self.burst = self.burst.saturating_sub(1);
            BATCH
        } else {
            self.due += all.len().min(60 * BATCH);
            let n = self.due / 60;
            self.due %= 60;
            n
        };
        let mut out = Vec::with_capacity(BATCH);
        while out.len() < BATCH / 2 {
            let Some(i) = self.priority.pop() else { break };
            out.push(all[i].clone());
        }
        for _ in 0..all.len() {
            if out.len() == quota {
                break;
            }
            self.cursor %= all.len();
            let w = &all[self.cursor];
            self.cursor += 1;
            if !out.contains(w) {
                out.push(w.clone())
            }
        }
        out.iter_mut().for_each(|w| w.urgent = urgent);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn changed_heads_get_priority_without_starving_stable_topics() {
        let mut rotation = Rotation::default();
        let mut seen = HashSet::new();
        for tick in 0..32 {
            let mut heads = Heads::default();
            for i in 0..128 {
                let seq = if i < 10 { tick } else { 0 };
                heads.insert(
                    parse_hash(&format!("{i:064x}")).unwrap(),
                    LocalHead {
                        index_id: format!("{i:064x}"),
                        alias: format!("{i:064x}"),
                        seq,
                        head: format!("{i:064x}"),
                        signer: String::new(),
                        own: false,
                    },
                    None,
                );
            }
            heads.wants = heads.topics.values().map(|h| want(&h.alias, h.seq, &h.head)).collect();
            heads.wants.sort_by(|a, b| a.topic.cmp(&b.topic));
            let batch = rotation.next(Arc::new(heads));
            assert_eq!(batch.len(), BATCH);
            if tick > 0 {
                assert!(batch.iter().any(|w| w.seq == tick));
            }
            seen.extend(batch.into_iter().map(|w| w.topic));
        }
        assert_eq!(seen.len(), 128);
        // Later there is little to say, until the neighbors change.
        let quiet = rotation.previous.clone();
        while rotation.next(quiet.clone()).iter().any(|w| w.urgent) {}
        assert!((0..20).map(|_| rotation.next(quiet.clone()).len()).sum::<usize>() <= 128 * 20 / 60 + 1);
        rotation.restart();
        let again: Vec<_> = (0..128 / BATCH).flat_map(|_| rotation.next(quiet.clone())).collect();
        assert!(again.iter().all(|w| w.urgent));
        assert_eq!(again.into_iter().map(|w| w.topic).collect::<HashSet<_>>().len(), 128);
        assert!(rotation.next(Default::default()).is_empty());
    }
}
