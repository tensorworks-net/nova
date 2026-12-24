use crate::{
    entry::Source,
    extensions,
    files::{FileStore, Hash},
    net::Fetcher,
    protocol::{self, Block, Item},
    torrent::pieces,
};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Hint {
    Torrent(pieces::Swarm),
}

#[derive(Default)]
pub(crate) struct Publisher {
    torrent: Option<pieces::Publication>,
}
impl Publisher {
    pub fn publish(
        &mut self,
        store: &FileStore,
        source: Option<&Source>,
        file: Option<u64>,
        size: u64,
        emit: impl FnMut(Item) -> Result<(), String>,
    ) -> Result<bool, String> {
        match (source.and_then(Source::torrent), file) {
            (Some(t), Some(file)) => pieces::publish(&mut self.torrent, store, t, file, size, emit),
            _ => Ok(false),
        }
    }
}

pub(crate) trait Provider {
    fn fetch(&mut self, ordinal: u64, block: &Block) -> Result<Vec<u8>, String>;
    fn exhausted(&self) -> bool;
    /// External claims break placement ties only.
    fn observed(&self, ordinal: u64) -> Option<usize>;
}

#[derive(Default)]
pub(crate) struct Providers {
    active: std::collections::VecDeque<(Hash, Box<dyn Provider>)>,
    unavailable: std::collections::HashSet<Hash>,
}
impl Providers {
    pub fn observed(&self, item: &Item) -> Option<usize> {
        let Item::Block { hint, ordinal, .. } = item else { return None };
        self.active.iter().find(|(key, _)| key == hint.as_slice())?.1.observed(*ordinal)
    }
    pub fn fetch(
        &mut self,
        base: &Path,
        source: &mut Fetcher,
        hint: &Hash,
        size: u64,
        ordinal: u64,
        block: &Block,
    ) -> Result<Vec<u8>, String> {
        if self.unavailable.contains(hint) {
            return Err("External source unavailable this pass".into());
        }
        if let Some(i) = self.active.iter().position(|(k, _)| k == hint) {
            let cached = self.active.remove(i).unwrap();
            self.active.push_front(cached);
        } else {
            let settings = extensions::load(base)?;
            if settings.private_peers_only || !settings.extensions.values().any(|e| e.enabled) {
                return Err("Block unavailable on Nova peers. External bridges are off.".into());
            }
            let (_, data) = source.chunk(hint, size, 0)?;
            let client: Box<dyn Provider> = match protocol::decode(&data)? {
                Hint::Torrent(swarm) => Box::new(pieces::Client::new(base, swarm)?),
            };
            self.active.truncate(3);
            self.active.push_front((*hint, client));
        }
        let client = &mut self.active[0].1;
        let result = client.fetch(ordinal, block);
        if result.is_err() && client.exhausted() && self.unavailable.len() < 1024 {
            self.unavailable.insert(*hint);
            self.active.pop_front();
        }
        result
    }
}
