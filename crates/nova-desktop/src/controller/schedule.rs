//! A shared queue for desktop transfers. Equal-priority downloads run together.
//! Each folder has one worker and its own ordered set of unfinished files.
use super::{Bus, Event};
use crate::view::{Action, Percent, Priority};
use nova_core::{DownloadCancel, FileEntry, Turn, DOWNLOAD_CANCELLED};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};

#[derive(Clone, Copy, Default, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub paused: bool,
    pub priority: Priority,
}

impl Settings {
    fn apply(&mut self, action: Action) {
        match action {
            Action::Pause => self.paused = true,
            Action::Resume => self.paused = false,
            Action::Priority(p) | Action::FilePriority(p) => self.priority = p,
            _ => (),
        }
    }
}

/// What is kept of a download for the next start.
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    pub settings: Settings,
    /// Files of a folder that have their own.
    pub files: HashMap<String, Settings>,
    /// All transfers were paused.
    pub held: bool,
    // Preserve the whole-percent field for queues written by older versions.
    pub(super) percent: u8,
    pub(super) decimal: u8,
}

impl Saved {
    pub fn progress(&self) -> Percent {
        Percent::from_parts(self.percent, self.decimal)
    }
}

pub fn write(saved: &Saved) -> String {
    serde_json::to_string(saved).unwrap_or_default()
}

/// The file that a download is at.
struct Attempt {
    path: String,
    /// A torrent downloads all files of the same priority together.
    together: bool,
    cancel: DownloadCancel,
}

#[derive(Default)]
struct Job {
    download: bool,
    settings: Settings,
    files: HashMap<String, Settings>,
    revision: u64,
    // All remaining files are individually paused.
    blocked: bool,
    queued: bool,
    attempt: Option<Attempt>,
}

#[derive(Default)]
struct State {
    paused: bool,
    jobs: BTreeMap<u64, Job>,
}

impl State {
    fn schedule(&mut self) {
        let highest = self
            .jobs
            .values()
            .filter(|j| j.download && !j.settings.paused && !j.blocked)
            .map(|j| j.settings.priority)
            .max();
        for job in self.jobs.values_mut() {
            job.queued = job.download && highest.is_some_and(|p| p > job.settings.priority);
            if self.paused || job.settings.paused || job.queued {
                if let Some(attempt) = job.attempt.take() {
                    attempt.cancel.cancel();
                }
            }
        }
    }
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

#[derive(Default, Clone)]
pub struct Queue(Arc<Shared>);

#[derive(Default, Clone, Copy)]
pub struct Status {
    pub settings: Settings,
    pub held: Option<&'static str>,
}

impl Queue {
    fn change(&self, f: impl FnOnce(&mut State)) {
        let mut state = self.0.state.lock().unwrap();
        f(&mut state);
        state.schedule();
        self.0.wake.notify_all();
    }

    pub fn register(&self, id: u64, download: bool, saved: Saved) {
        let Saved { settings, files, .. } = saved;
        self.change(|s| {
            s.jobs.insert(id, Job { download, settings, files, ..Default::default() });
        });
    }

    pub fn saved(&self, id: u64, percent: Percent) -> Option<Saved> {
        let state = self.0.state.lock().unwrap();
        let job = state.jobs.get(&id)?;
        let files = job.files.iter().filter(|(_, s)| **s != Settings::default());
        let files = files.map(|(path, settings)| (path.clone(), *settings)).collect();
        Some(Saved {
            settings: job.settings,
            files,
            held: state.paused,
            percent: (percent.tenths() / 10) as u8,
            decimal: (percent.tenths() % 10) as u8,
        })
    }

    pub fn remove(&self, id: u64) {
        self.change(|s| {
            s.jobs.remove(&id);
        });
    }

    pub fn all_action(&self) -> Action {
        if self.0.state.lock().unwrap().paused {
            Action::ResumeAll
        } else {
            Action::PauseAll
        }
    }

    pub fn pause_all(&self, paused: bool) {
        self.change(|s| s.paused = paused);
    }

    pub fn edit(&self, id: u64, path: Option<&str>, action: Action) {
        self.change(|s| {
            let Some(job) = s.jobs.get_mut(&id) else { return };
            if let Some(path) = path {
                let previous = job.files.get(path).copied().unwrap_or_default();
                let mut new = previous;
                new.apply(action);
                if new == previous {
                    return;
                }
                job.files.insert(path.to_owned(), new);
                job.revision += 1;
                if action == Action::Resume {
                    job.blocked = false;
                }
                // Leave an unrelated in-flight file alone unless another file takes precedence.
                if let Some(Attempt { path: current, together, cancel }) = &job.attempt {
                    let priority = job.files.get(current).copied().unwrap_or_default().priority;
                    let beside = |s: Settings| !s.paused && s.priority == priority;
                    let ends = if current == path {
                        new.paused || new.priority < previous.priority || *together
                    } else {
                        (!new.paused && new.priority > priority) || (*together && beside(previous) != beside(new))
                    };
                    if ends {
                        cancel.cancel();
                    }
                }
            } else {
                job.settings.apply(action);
                if action == Action::Resume && job.blocked {
                    job.files.values_mut().for_each(|f| f.paused = false);
                    job.revision += 1;
                    job.blocked = false;
                }
            }
        });
    }

    /// Read a folder's overrides once, outside the loop over its files.
    pub fn files(&self, id: u64) -> HashMap<String, Settings> {
        self.0.state.lock().unwrap().jobs.get(&id).map(|j| j.files.clone()).unwrap_or_default()
    }

    pub fn status(&self, id: u64, path: Option<&str>) -> Status {
        let state = self.0.state.lock().unwrap();
        let Some(job) = state.jobs.get(&id) else { return Status::default() };
        let mut settings = match path {
            Some(path) => job.files.get(path).copied().unwrap_or_default(),
            None => job.settings,
        };
        settings.paused |= path.is_none() && job.blocked;
        let held = if state.paused || job.settings.paused || settings.paused {
            Some("Paused")
        } else if job.queued {
            Some("Queued")
        } else {
            None
        };
        Status { settings, held }
    }

    /// Index and preservation workers yield at their existing progress checkpoints.
    pub fn wait(&self, id: u64) {
        let Shared { state: lock, wake } = &*self.0;
        let mut state = lock.lock().unwrap();
        while state.jobs.get(&id).is_some_and(|j| state.paused || j.settings.paused || j.queued) {
            state = wake.wait(state).unwrap();
        }
    }

    pub fn worker(&self, id: u64, cancel: DownloadCancel, bus: Bus) -> Worker {
        Worker { queue: self.clone(), id, cancel, bus, revision: None, order: vec![], tiers: BTreeMap::new() }
    }
}

pub struct Worker {
    queue: Queue,
    id: u64,
    cancel: DownloadCancel,
    bus: Bus,
    revision: Option<u64>,
    /// Files that are not paused, the next one last.
    order: Vec<(Priority, usize)>,
    tiers: BTreeMap<Priority, Arc<HashSet<usize>>>,
}

impl Worker {
    pub fn next(&mut self, rows: &[FileEntry], pending: &BTreeSet<usize>) -> Result<Turn, String> {
        let Shared { state: lock, wake } = &*self.queue.0;
        let mut state = lock.lock().unwrap();
        loop {
            if self.cancel.is_cancelled() {
                return Err(DOWNLOAD_CANCELLED.into());
            }
            let paused = state.paused;
            let job = state.jobs.get_mut(&self.id).ok_or(DOWNLOAD_CANCELLED)?;
            if self.revision != Some(job.revision) {
                let settings =
                    |i: usize| rows[i].path.as_ref().and_then(|p| job.files.get(p)).copied().unwrap_or_default();
                let runs = pending.iter().map(|&i| (settings(i), i)).filter(|(s, _)| !s.paused);
                self.order = runs.map(|(s, i)| (s.priority, i)).collect();
                self.order.sort_by_key(|&(priority, _)| std::cmp::Reverse(priority));
                self.order.reverse();
                let mut tiers = BTreeMap::<_, HashSet<_>>::new();
                for &(priority, i) in &self.order {
                    tiers.entry(priority).or_default().insert(i);
                }
                self.tiers = tiers.into_iter().map(|(priority, files)| (priority, Arc::new(files))).collect();
                self.revision = Some(job.revision);
            }
            while self.order.last().is_some_and(|(_, i)| !pending.contains(i)) {
                self.order.pop();
            }
            if self.order.is_empty() && !job.blocked {
                job.blocked = true;
                state.schedule();
                wake.notify_all();
                self.bus.send(Event::Schedule);
                continue;
            }
            if !paused && !job.settings.paused && !job.queued {
                if let Some(&(priority, file)) = self.order.last() {
                    let cancel = self.cancel.child_token();
                    job.attempt = Some(Attempt {
                        path: rows[file].path.clone().unwrap_or_default(),
                        together: rows[file].source.is_some(),
                        cancel: cancel.clone(),
                    });
                    return Ok(Turn { file, cancel, beside: self.tiers.get(&priority).cloned() });
                }
            }
            state = wake.wait(state).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_highest_runnable_tier_runs_and_cancel_wakes_waiters() {
        let queue = Queue::default();
        let bus = Bus(Arc::new(|_| {}));
        let cancel = DownloadCancel::new();
        let mut worker = queue.worker(1, cancel.clone(), bus);
        queue.register(1, true, Saved::default());
        queue.register(2, true, Saved::default());
        let pending = BTreeSet::from([0]);
        let rows = [FileEntry::default()];
        let attempt = worker.next(&rows, &pending).unwrap().cancel;
        queue.edit(2, None, Action::Priority(Priority::High));
        assert!(attempt.is_cancelled());
        assert!(!cancel.is_cancelled());
        assert_eq!(queue.status(1, None).held, Some("Queued"));
        queue.edit(2, None, Action::Pause);
        assert_eq!(queue.status(1, None).held, None);
        let resumed = worker.next(&rows, &pending).unwrap().cancel;
        queue.edit(2, None, Action::Resume);
        assert!(resumed.is_cancelled());
        queue.remove(2);
        assert_eq!(queue.status(1, None).held, None);
        queue.pause_all(true);
        let thread = std::thread::spawn(move || worker.next(&rows, &pending));
        cancel.cancel();
        queue.remove(1);
        assert_eq!(thread.join().unwrap().err().unwrap(), DOWNLOAD_CANCELLED);
    }

    #[test]
    fn files_of_a_torrent_run_with_those_of_the_same_priority() {
        let queue = Queue::default();
        let mut worker = queue.worker(1, DownloadCancel::new(), Bus(Arc::new(|_| {})));
        let of = |name: &str, torrent: bool| FileEntry {
            path: Some(name.into()),
            source: torrent.then(|| serde_json::json!({})),
            ..Default::default()
        };
        let set = |action, path| queue.edit(1, Some(path), action);
        let paused = Settings { paused: true, ..Default::default() };
        let files = HashMap::from([("c".to_string(), paused), ("d".to_string(), Settings::default())]);
        for torrent in [true, false] {
            let saved = Saved { files: files.clone(), ..Default::default() };
            queue.register(1, true, saved.clone());
            worker.revision = None;
            let rows = ["a", "b", "c", "d"].map(|name| of(name, torrent));
            let all = BTreeSet::from_iter(0..4);
            let mut next = |pending: &BTreeSet<usize>| {
                let turn = worker.next(&rows, pending).unwrap();
                let mut beside: Vec<_> = turn.beside.unwrap().iter().copied().collect();
                beside.sort_unstable();
                (turn.file, beside, turn.cancel)
            };
            let (file, beside, turn) = next(&all);
            assert_eq!((file, beside), (0, vec![0, 1, 3]));
            // Only a torrent has to be told about the files beside this one.
            set(Action::Pause, "b");
            assert_eq!(turn.is_cancelled(), torrent);
            let (file, beside, turn) = next(&all);
            assert_eq!((file, beside), (0, vec![0, 3]));
            set(Action::FilePriority(Priority::Low), "c");
            assert!(!turn.is_cancelled(), "it is paused anyway");
            set(Action::FilePriority(Priority::High), "d");
            assert!(turn.is_cancelled());
            let (file, beside, _) = next(&all);
            assert_eq!((file, beside), (3, vec![3]));
            let (file, beside, _) = next(&BTreeSet::from([0, 1, 2]));
            assert_eq!((file, beside), (0, vec![0]));

            queue.pause_all(true);
            queue.edit(1, None, Action::Priority(Priority::High));
            let kept = queue.saved(1, Percent::of(407, 1000)).unwrap();
            queue.pause_all(false);
            assert_eq!((kept.held, kept.percent, kept.settings.priority), (true, 40, Priority::High));
            assert_eq!(kept.files.len(), 3, "a has nothing of its own");
            let read: Saved = serde_json::from_str(&serde_json::to_string(&kept).unwrap()).unwrap();
            assert_eq!(read, kept);
            assert_eq!(read.progress().to_string(), "40.7%");
            let older: Saved = serde_json::from_str(r#"{"percent":40}"#).unwrap();
            assert_eq!(older.progress().to_string(), "40.0%");
            assert_eq!(serde_json::from_str::<Saved>("{}").unwrap(), Saved::default());
        }
    }
}
