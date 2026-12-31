//! Downloads that are not finished yet, so that they go on the next time Nova starts.
use crate::{protocol::err, DownloadCancel, Hit, Nova};
use rusqlite::{params, OptionalExtension};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a download that goes on after a restart asks again for what no peer had, once a peer is there.
const PATIENCE: Duration = Duration::from_secs(120);

/// A download to finish.
#[derive(Clone, Debug)]
pub struct Queued {
    /// The history knows a folder by this ID, also after a restart.
    pub id: i64,
    pub hit: Hit,
    /// Files and directories of a folder. None are all of it.
    pub only: Vec<String>,
    pub folder: Option<PathBuf>,
    /// What the program that downloads it wants to know next time.
    pub state: String,
    /// Whether it began before Nova was started again.
    pub resumed: bool,
    /// The bytes of a folder that are here, and of all that was chosen in it.
    pub done: Option<(u64, u64)>,
}

impl Queued {
    pub fn new(hit: &Hit, only: &[String], folder: Option<&Path>) -> Self {
        Self {
            id: rand::random::<i64>() & i64::MAX,
            hit: hit.clone(),
            only: only.to_vec(),
            folder: folder.map(Path::to_owned),
            state: String::new(),
            resumed: false,
            done: None,
        }
    }
}

impl Nova {
    /// Note down a download that is about to start. If that fails, it only does not survive a restart.
    pub fn enqueue(&self, hit: &Hit, only: &[String], folder: Option<&Path>, state: String) -> Queued {
        let item = self.queue_item(hit, only, folder, state);
        if let Err(e) = self.save_queued(&item) {
            eprintln!("Download queue: {e}");
        }
        item
    }

    /// A daemon must persist a job before acknowledging it to the caller.
    pub fn enqueue_durable(
        &self,
        hit: &Hit,
        only: &[String],
        folder: Option<&Path>,
        state: String,
    ) -> Result<i64, String> {
        let item = self.queue_item(hit, only, folder, state);
        self.save_queued(&item)?;
        Ok(item.id)
    }

    fn queue_item(&self, hit: &Hit, only: &[String], folder: Option<&Path>, state: String) -> Queued {
        let folder = folder.map(Path::to_owned).or_else(|| self.downloads_dir().ok());
        Queued { state, ..Queued::new(hit, only, folder.as_deref()) }
    }

    fn save_queued(&self, item: &Queued) -> Result<(), String> {
        let hit = &item.hit;
        let only = &item.only;
        let folder = item.folder.as_deref();
        let (entry, paths) = (serde_json::to_string(hit).map_err(err)?, serde_json::to_string(only).map_err(err)?);
        let folder = folder.map(|f| f.to_string_lossy().into_owned());
        self.history_db()?
            .execute(
                "INSERT INTO queue (id,entry,paths,folder,state) VALUES (?,?,?,?,?)",
                params![item.id, entry, paths, folder, item.state],
            )
            .map_err(err)
            .map(|_| ())
    }

    pub fn set_queued(&self, id: i64, state: &str) -> Result<(), String> {
        let db = self.history_db()?;
        db.execute("UPDATE queue SET state=? WHERE id=?", params![state, id]).map_err(err)?;
        Ok(())
    }

    /// It is finished, or not wanted any more.
    pub fn forget_queued(&self, id: i64) -> Result<(), String> {
        self.history_db()?.execute("DELETE FROM queue WHERE id=?", [id]).map_err(err)?;
        Ok(())
    }

    /// What an earlier run left unfinished, in the order it was started.
    pub fn queued(&self) -> Result<Vec<Queued>, String> {
        if !self.directory().join("transfers.sqlite").exists() {
            return Ok(vec![]);
        }
        let db = self.history_db()?;
        let read = || -> rusqlite::Result<Vec<_>> {
            let mut stmt = db.prepare("SELECT id,entry,paths,folder,state FROM queue ORDER BY rowid")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get(4)?,
                ))
            })?;
            rows.collect()
        };
        let mut items = vec![];
        for (id, entry, paths, folder, state) in read().map_err(err)? {
            let parsed = serde_json::from_str(&entry).and_then(|hit| Ok((hit, serde_json::from_str(&paths)?)));
            let (hit, only) = match parsed {
                Ok(parsed) => parsed,
                Err(e) => {
                    eprintln!("Download queue: {e}");
                    continue;
                }
            };
            let done = db
                .query_row(
                    "SELECT kept + (SELECT total(size) FROM history WHERE folder=?1 AND error IS NULL), size
                    FROM folders WHERE id=?1",
                    [id],
                    |r| Ok((r.get::<_, f64>(0)? as u64, r.get::<_, i64>(1)?.max(0) as u64)),
                )
                .optional()
                .map_err(err)?;
            items.push(Queued { id, hit, only, folder: folder.map(Into::into), state, resumed: true, done });
        }
        Ok(items)
    }

    /// Files of a folder that failed before a restart are tried again.
    pub(crate) fn forget_failures(&self, folder: i64) -> Result<(), String> {
        let db = self.history_db()?;
        db.execute("DELETE FROM history WHERE folder=? AND error IS NOT NULL", [folder]).map_err(err)?;
        Ok(())
    }
}

/// Peers take a moment to be found after a restart, and a computer may be offline for longer.
#[derive(Default)]
pub(crate) struct Patience {
    tries: u32,
    met: Option<Instant>,
}

impl Patience {
    /// Wait before another try. False once it has been long enough.
    pub fn wait(&mut self, online: impl Fn() -> bool, cancel: &DownloadCancel) -> bool {
        if self.met.is_none() && online() {
            self.met = Some(Instant::now());
        }
        if self.met.is_some_and(|met| met.elapsed() > PATIENCE) {
            return false;
        }
        let until = Instant::now() + Duration::from_secs(1 << self.tries.min(4));
        self.tries += 1;
        while Instant::now() < until && !cancel.is_cancelled() {
            std::thread::sleep(Duration::from_millis(100));
            if self.met.is_none() && online() {
                (self.met, self.tries) = (Some(Instant::now()), 0);
                break;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Turn, WAITING};
    use std::{fs, sync::atomic::*, sync::Arc};

    fn folder(node: &Nova, dir: &Path, files: &[&str]) -> Hit {
        let index = node.create_index("Test").unwrap();
        let album = dir.join("album");
        fs::create_dir(&album).unwrap();
        for name in files {
            fs::write(album.join(name), name.repeat(100)).unwrap();
        }
        node.add_files(&index.id, &[album], &Default::default()).unwrap();
        node.file(&index.id, 1).unwrap()
    }

    #[test]
    fn a_folder_goes_on_after_a_restart_as_the_same_transfer() {
        let dir = tempfile::tempdir().unwrap();
        let node = Nova::open(dir.path().join("node")).unwrap();
        assert!(node.queued().unwrap().is_empty());
        let hit = folder(&node, dir.path(), &["a", "b", "c", "d"]);
        let out = dir.path().join("out");
        let item = node.enqueue(&hit, &["a".into(), "b".into(), "c".into()], Some(&out), "first".into());
        let other = node.enqueue(&hit, &[], None, String::new());
        node.set_queued(item.id, "second").unwrap();

        // Stop after the first file, and with one that failed.
        let cancel = DownloadCancel::new();
        let mut turns = 0;
        let stopped = node.download_queued(
            &item,
            &cancel,
            |_, pending| {
                turns += 1;
                (turns < 2).then(|| Turn::new(*pending.first().unwrap(), cancel.clone())).ok_or("Stopped".into())
            },
            |_| {},
            |_, _| {},
        );
        assert_eq!(stopped.unwrap_err(), "Stopped");
        let failed =
            "INSERT INTO history (name,via,size,finished,error,folder,file) VALUES ('b','Nova',100,1,'x',?,'b')";
        node.history_db().unwrap().execute(failed, [item.id]).unwrap();
        drop(node);

        let node = Nova::open(dir.path().join("node")).unwrap();
        let queue = node.queued().unwrap();
        assert_eq!(queue.iter().map(|q| q.id).collect::<Vec<_>>(), [item.id, other.id]);
        let again = &queue[0];
        assert!(again.resumed && again.hit.file.name == "album" && again.only == ["a", "b", "c"]);
        assert_eq!((again.state.as_str(), &again.folder, again.done), ("second", &Some(out.clone()), Some((100, 300))));
        assert_eq!((&queue[1].folder, queue[1].done), (&node.downloads_dir().ok(), None));

        // Clearing the history leaves what is to go on.
        node.clear_history(&[]).unwrap();
        let cancel = DownloadCancel::new();
        let first =
            |_: &[_], pending: &std::collections::BTreeSet<_>| Ok(Turn::new(*pending.first().unwrap(), cancel.clone()));
        let mut done = vec![];
        node.download_queued(again, &cancel, first, |p| done.push(p.folder.unwrap().done), |_, _| {}).unwrap();
        assert!(done[0] >= 100 && done.is_sorted() && done.last() == Some(&300), "{done:?}");
        let mut names: Vec<_> = fs::read_dir(out.join("album")).unwrap().map(|f| f.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, ["a", "b", "c"]);
        let past = node.history_order().unwrap();
        assert_eq!(past, [crate::Past::Folder(item.id)]);
        let Some(Err(past)) = node.history_entries(&past).unwrap().remove(0) else { panic!() };
        assert_eq!((past.done, past.failed, past.folder.size), (300, 0, 300));

        node.forget_queued(item.id).unwrap();
        node.forget_queued(other.id).unwrap();
        assert!(node.queued().unwrap().is_empty());
        node.clear_history(&[]).unwrap();
        assert!(node.history_order().unwrap().is_empty());
    }

    #[test]
    fn a_finished_file_is_not_downloaded_twice() {
        let dir = tempfile::tempdir().unwrap();
        let node = Nova::open(dir.path().join("node")).unwrap();
        let hit = folder(&node, dir.path(), &["a"]);
        let file = dir.path().join("one.txt");
        fs::write(&file, "one").unwrap();
        node.add_files(&hit.index_id, &[file], &Default::default()).unwrap();
        let hit = (1..=2).filter_map(|i| node.file(&hit.index_id, i).ok()).find(|h| !h.file.is_folder()).unwrap();
        let out = dir.path().join("out");
        let get = |item: &Queued| {
            let cancel = DownloadCancel::new();
            let next = |_: &[_], _: &std::collections::BTreeSet<_>| Ok(Turn::new(0, cancel.clone()));
            node.download_queued(item, &cancel, next, |_| {}, |_, _| {}).unwrap()
        };
        let first = get(&node.enqueue(&hit, &[], Some(&out), String::new()));
        // Nova was stopped right after the file was saved.
        let again = node.queued().unwrap().remove(0);
        assert_eq!(get(&again), first);
        assert_eq!(fs::read_dir(&out).unwrap().count(), 1);
        // Asking for it again on purpose still makes another copy.
        assert_ne!(get(&node.enqueue(&hit, &[], Some(&out), String::new())), first);
    }

    #[test]
    fn interactive_download_marks_only_the_gap_and_recovers_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let holder = Nova::open(dir.path().join("holder")).unwrap();
        let mut node = Nova::open(dir.path().join("reader")).unwrap();
        let unit = crate::files::RANGE_BYTES as usize;
        let bytes = vec![7u8; 3 * unit];
        let (root, _) = holder.files.import_bytes(&bytes).unwrap();
        let path = holder.files.path(&root);
        let mut damaged = bytes.clone();
        damaged[unit + 7] ^= 1;
        fs::write(&path, damaged).unwrap();
        let server = holder.serve_direct().unwrap();
        node.set_peers(vec![(std::net::Ipv4Addr::LOCALHOST, server.port).into()]);
        let mut hit = folder(&node, dir.path(), &["a"]);
        hit.file.files = None;
        hit.file.size = bytes.len() as u64;
        hit.file.root = Some(hex::encode(root));
        let item = Queued::new(&hit, &[], Some(&dir.path().join("out")));
        let cancel = DownloadCancel::new();
        let (mut repaired, mut cleared) = (false, false);
        let begun = Instant::now();
        let got = node
            .download_queued_with_retry(
                &item,
                &cancel,
                true,
                |_, _| Ok(Turn::new(0, cancel.child_token())),
                |p| {
                    if begun.elapsed() > Duration::from_secs(20) {
                        cancel.cancel();
                    }
                    let map = p.blocks.unwrap();
                    if p.via == WAITING && p.done == 2 * unit as u64 && !repaired {
                        assert_eq!(map.unavailable(), &[1]);
                        assert_eq!(map.groups(3).iter().map(|g| g.downloaded).collect::<Vec<_>>(), [1, 0, 1]);
                        fs::write(&path, &bytes).unwrap();
                        repaired = true;
                    }
                    if p.done == p.total && map.unavailable().is_empty() {
                        cleared = true;
                    }
                },
                |_, _| {},
            )
            .unwrap();
        assert!(repaired && cleared);
        assert_eq!(fs::read(&got[0]).unwrap(), bytes);
        assert!(node.history().unwrap()[0].error.is_none());
    }

    #[test]
    fn only_a_resumed_download_waits_for_peers() {
        let dir = tempfile::tempdir().unwrap();
        let node = Arc::new(Nova::open(dir.path().join("node")).unwrap());
        let mut hit = folder(&node, dir.path(), &["a"]);
        // Nobody has this one.
        hit.file.files = None;
        hit.file.root = Some(hex::encode([7; 32]));
        let mut item = Queued::new(&hit, &[], Some(&dir.path().join("out")));
        let next = |cancel: &DownloadCancel| {
            let cancel = cancel.clone();
            move |_: &[_], _: &std::collections::BTreeSet<_>| Ok(Turn::new(0, cancel.clone()))
        };
        let cancel = DownloadCancel::new();
        let error = node.download_queued(&item, &cancel, next(&cancel), |_| {}, |_, _| {}).unwrap_err();
        assert_ne!(error, crate::DOWNLOAD_CANCELLED);
        assert_eq!(node.history().unwrap().len(), 1);

        item.resumed = true;
        let waits = Arc::new(AtomicUsize::new(0));
        let (seen, stop) = (waits.clone(), cancel.clone());
        let progress = move |p: crate::Progress| {
            if p.via == WAITING && seen.fetch_add(1, Ordering::Relaxed) == 1 {
                stop.cancel();
            }
        };
        let begun = Instant::now();
        let error = node.download_queued(&item, &cancel, next(&cancel), progress, |_, _| {}).unwrap_err();
        assert_eq!((error.as_str(), waits.load(Ordering::Relaxed)), (crate::DOWNLOAD_CANCELLED, 2));
        assert!(begun.elapsed() > Duration::from_millis(900) && begun.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn patience_ends_some_time_after_a_peer_was_met() {
        let cancel = DownloadCancel::new();
        let online = AtomicBool::new(false);
        let mut patience = Patience { tries: 9, met: None };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(300));
                online.store(true, Ordering::Relaxed);
            });
            let begun = Instant::now();
            assert!(patience.wait(|| online.load(Ordering::Relaxed), &cancel));
            assert!(begun.elapsed() < Duration::from_secs(5), "a peer ends the wait");
        });
        assert_eq!(patience.tries, 0);
        patience.met = Instant::now().checked_sub(PATIENCE + Duration::from_secs(1));
        assert!(patience.met.is_none() || !patience.wait(|| true, &cancel));
    }
}
