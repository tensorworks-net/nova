//! Presentation order is independent of the search text and the transfer queue.
use super::{
    build_file_rows, file_source, past_row, percent, Catalog, Kind, Location, Page, Percent, Row, Slot, PROGRESS,
};
use nova_core::{Listing, Nova, Past, Peer};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sort {
    pub column: usize,
    pub descending: bool,
}

impl Location {
    pub fn cycle(&mut self, column: usize) {
        self.sort = match self.sort.filter(|s| s.column == column) {
            None => Some(Sort { column, descending: false }),
            Some(s) if !s.descending => Some(Sort { column, descending: true }),
            _ => None,
        };
    }

    pub fn same_list(&self, other: &Self) -> bool {
        self.page == other.page && self.query == other.query && self.remote == other.remote
    }

    pub fn heading(&self, column: usize, name: &str) -> String {
        match self.sort.filter(|s| s.column == column && !name.is_empty()) {
            Some(s) => format!("{name} {}", if s.descending { '▼' } else { '▲' }),
            None => name.to_owned(),
        }
    }

    /// The last sort term sets ranking, leaving the user's filters and original ranking intact.
    pub(super) fn ranked_query(&self) -> std::borrow::Cow<'_, str> {
        let Some(sort) = self.sort else { return self.query.as_str().into() };
        let field = match sort.column {
            0 => "name",
            1 if matches!(self.page, Page::Index(_)) => "added_at",
            2 => "size",
            _ => return self.query.as_str().into(),
        };
        let direction = if sort.descending { "desc" } else { "asc" };
        format!("{} sort:{field}-{direction}", self.query).into()
    }
}

/// A snapshot of live work for the background reader.
#[derive(Default)]
pub struct ProgressOrder {
    pub files: HashMap<String, Percent>,
    pub indexes: HashMap<String, Percent>,
}

impl ProgressOrder {
    fn value(&self, row: &Row) -> Percent {
        let Some(hit) = row.file.as_ref() else { return Percent::default() };
        let live = if row.kind == Kind::Index {
            self.indexes.get(&row.copy)
        } else if self.files.is_empty() {
            None
        } else {
            self.files.get(&hit.file.download_key(&hit.index_id))
        };
        live.copied().or_else(|| row.progress_bar().map(|bar| bar.percent)).unwrap_or_default()
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Value {
    Number(u64),
    Text(String),
}

impl Sort {
    fn compare(self, order: Ordering) -> Ordering {
        if self.descending {
            order.reverse()
        } else {
            order
        }
    }

    pub(super) fn peers(self, peers: &mut [Peer]) {
        peers.sort_by(|a, b| {
            self.compare(match self.column {
                0 => a.addr.cmp(&b.addr),
                1 => a.client.cmp(&b.client),
                2 => a.id.cmp(&b.id),
                3 => match (a.rtt_ms, b.rtt_ms) {
                    (Some(a), Some(b)) => a.total_cmp(&b),
                    // Peers without a ping stay at the bottom in either direction.
                    (a, b) => return b.is_some().cmp(&a.is_some()),
                },
                4 => a.last_seen_secs.cmp(&b.last_seen_secs),
                _ => {
                    let speed = |p: &Peer| p.download_rate.saturating_add(p.upload_rate);
                    speed(a).cmp(&speed(b))
                }
            })
        });
    }

    /// Source, Progress and metadata require reading entries. Keep just the keys between batches.
    pub(super) fn files(
        self,
        list: &mut Listing,
        node: &Nova,
        cat: &Catalog,
        scope: Option<&str>,
        live: &ProgressOrder,
        stop: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        match self.column {
            1 if scope.is_none() => list.sort_by_index(self.descending),
            crate::columns::FIRST_FIELD.. => {
                let columns = cat.columns.get(scope);
                let mut keys = Vec::with_capacity(list.len());
                for start in (0..list.len()).step_by(crate::rows::WHOLE) {
                    if stop() {
                        return Ok(());
                    }
                    let hits = list.read(start..start + crate::rows::WHOLE)?;
                    keys.extend(columns.sort_keys(node, &hits, self));
                }
                list.sort_by_keys(keys, self.descending)?;
            }
            3 | PROGRESS => {
                let mut sources = Vec::new();
                let mut progress = Vec::new();
                for start in (0..list.len()).step_by(crate::rows::WHOLE) {
                    if stop() {
                        return Ok(());
                    }
                    let hits = list.read(start..start + crate::rows::WHOLE)?;
                    if self.column == PROGRESS {
                        // Progress needs the transfer state, but no metadata or reference lookups.
                        let rows = build_file_rows(node, cat, None, hits, vec![]);
                        progress.extend(rows.iter().map(|row| live.value(row)));
                    } else {
                        sources.extend(hits.into_iter().map(|hit| match hit {
                            None => String::new(),
                            Some(hit) if hit.file.index().is_some() => "index".into(),
                            Some(hit) => file_source(&hit.file, cat).to_lowercase(),
                        }));
                    }
                }
                if self.column == PROGRESS {
                    list.sort_by_keys(progress, self.descending)?;
                } else {
                    list.sort_by_keys(sources, self.descending)?;
                }
            }
            _ => (),
        }
        Ok(())
    }

    pub fn changed(self, old: &super::Active, new: &super::Active) -> bool {
        match self.column {
            0 => old.name != new.name,
            1 => old.status != new.status,
            2 => old.received() != new.received(),
            3 => old.via != new.via,
            PROGRESS => old.progress_value() != new.progress_value(),
            5 => old.rate != new.rate || old.speed.is_empty() != new.speed.is_empty(),
            6 => old.eta != new.eta,
            _ => old.preservation != new.preservation,
        }
    }

    fn transfer(self, row: &Row) -> Option<Value> {
        let n = match self.column {
            2 if !row.cells[2].is_empty() => row.amount,
            PROGRESS => u64::from(percent(row.cell(PROGRESS))?.tenths()),
            5 if !row.cell(5).is_empty() => row.rate,
            6 => row.eta?,
            7 => row.preservation?.0,
            8 => row.preservation?.1,
            i @ (0 | 1 | 3) => return Some(Value::Text(row.cell(i).to_lowercase())),
            _ => return None,
        };
        Some(Value::Number(n))
    }

    /// Read history keys once on the worker, even if active transfers change many times.
    pub(super) fn history(
        self,
        node: &Nova,
        past: &[Past],
        stop: &dyn Fn() -> bool,
    ) -> Result<HashMap<Past, Value>, String> {
        let mut keys = HashMap::new();
        if self.column <= PROGRESS {
            for part in past.chunks(crate::rows::WHOLE) {
                if stop() {
                    break;
                }
                for (&id, item) in part.iter().zip(node.history_entries(part)?) {
                    if let Some(value) = item.and_then(|t| self.transfer(&past_row(t, Slot::Folder(0)))) {
                        keys.insert(id, value);
                    }
                }
            }
        }
        Ok(keys)
    }

    /// Ties retain their native queue or history order.
    pub(super) fn transfers(self, slots: &mut [Slot], running: &[Arc<Row>], past: &HashMap<Past, Value>) {
        let value = |slot: &Slot| match *slot {
            Slot::Running(n) => self.transfer(&running[n as usize]),
            Slot::File(id) => past.get(&Past::File(id)).cloned(),
            Slot::Folder(id) => past.get(&Past::Folder(id)).cloned(),
        };
        let mut keyed: Vec<_> = slots.iter().map(|slot| (value(slot), *slot)).collect();
        keyed.sort_by(|(a, _), (b, _)| match (a, b) {
            (Some(a), Some(b)) => self.compare(a.cmp(b)),
            _ => b.is_some().cmp(&a.is_some()),
        });
        for (slot, (_, sorted)) in slots.iter_mut().zip(keyed) {
            *slot = sorted;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::{size, Active};

    #[test]
    fn peer_order_uses_full_ids_combined_speed_and_numeric_times() {
        let peer = |name: &str, addr: &str, rtt_ms, last_seen_secs, download_rate, upload_rate| Peer {
            bridge: None,
            id: format!("0123456789abcdef{name}"),
            addr: addr.into(),
            client: format!("{last_seen_secs}"),
            block_port: 0,
            rtt_ms,
            last_seen_secs,
            download_rate,
            upload_rate,
        };
        let peers = [
            peer("z", "b", Some(20.), 7, 1024, 5),
            peer("a", "c", None, 60, 0, 4096),
            peer("n", "a", Some(3.), 9, 1025, 0),
        ];
        let ids = |column, descending| {
            let mut rows = peers.clone();
            Sort { column, descending }.peers(&mut rows);
            rows.iter().map(|p| &p.id[16..]).collect::<String>()
        };
        assert_eq!(ids(0, false), "nza");
        assert_eq!(ids(1, false), "azn");
        assert_eq!(ids(2, false), "anz");
        assert_eq!(ids(3, false), "nza");
        assert_eq!(ids(3, true), "zna");
        assert_eq!(ids(4, true), "anz");
        assert_eq!(ids(5, false), "nza");
        let status = super::super::NetworkStatus::from_peers(&peers);
        assert_eq!((status.peers, status.down, status.up), (3, 2049, 4101));
        assert_eq!(status.tooltip(), "Nova · 3 peers online\nDownload: 2.0 KiB/s   Upload: 4.0 KiB/s");
    }

    #[test]
    fn active_transfer_sort_uses_raw_metrics_and_keeps_the_queue_intact() {
        let active = |name: &str, status: &str, via: &str, amount, percent, rate, preservation| {
            let work = Active {
                name: name.into(),
                status: status.into(),
                via: via.into(),
                amount,
                total: Some(2000),
                percent: Some(Percent::of(percent, 1000)),
                rate,
                speed: format!("{}/s", size(rate)),
                eta: match name {
                    "Zoo" => Some(125),
                    "Cat" => Some(65),
                    _ => None,
                },
                preservation,
                ..Default::default()
            };
            Arc::new(work.row(1, false))
        };
        let running = [
            active("Zoo", "Waiting", "Nova", 1024, 990, 1025, None),
            active("apple", "Saving", "Preservation", 1025, 71, 1024, Some((1999, 3))),
            active("Cat", "Active", "Preservation", 20, 73, 16, Some((800, 12))),
        ];
        let ids = |column, descending| {
            let mut slots = vec![Slot::Running(0), Slot::Running(1), Slot::Running(2)];
            Sort { column, descending }.transfers(&mut slots, &running, &HashMap::new());
            slots
                .into_iter()
                .map(|s| match s {
                    Slot::Running(i) => i,
                    _ => unreachable!(),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(0, false), [1, 2, 0]);
        assert_eq!(ids(1, true), [0, 1, 2]);
        assert_eq!(ids(2, false), [2, 0, 1]);
        assert_eq!(ids(3, true), [1, 2, 0]);
        assert_eq!(ids(4, false), [1, 2, 0]);
        assert_eq!(ids(4, true), [0, 2, 1]);
        assert_eq!(ids(5, false), [2, 1, 0]);
        assert_eq!(ids(6, false), [2, 0, 1]);
        assert_eq!(ids(6, true), [0, 2, 1]);
        assert_eq!(ids(7, false), [2, 1, 0]);
        assert_eq!(ids(8, false), [1, 2, 0]);
        assert_eq!(running[0].cell(0), "Zoo");
    }
}
