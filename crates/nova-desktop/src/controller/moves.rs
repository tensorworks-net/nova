//! Moving downloads and preserved data in the background, with a progress bar in Transfers.
use super::{Controller, DownloadCancel, Outcome, Progress, Ui};
use crate::view::{Active, Kind, Percent, Row, MOVING};
use nova_core::{TransferChange, TransferTarget, DOWNLOAD_CANCELLED};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

/// Downloads move one after the other, as a drive is slower with several at once.
#[derive(Default)]
pub(super) struct Moves {
    jobs: BTreeMap<u64, Move>,
    waiting: VecDeque<(u64, TransferTarget, PathBuf)>,
    running: Option<u64>,
    /// What has moved and what could not, until nothing is left to move.
    moved: Vec<PathBuf>,
    errors: Vec<String>,
    /// The job that saves other preservation locations.
    storage: Option<(u64, DownloadCancel)>,
    /// Held for reading by work that has to tidy up before Nova quits.
    busy: Arc<RwLock<()>>,
}

/// Keeps all moves from starting until it is dropped.
#[cfg(test)]
struct Hold(Option<std::sync::mpsc::Sender<()>>, Option<std::thread::JoinHandle<()>>);

#[cfg(test)]
impl Drop for Hold {
    fn drop(&mut self) {
        self.0.take();
        self.1.take().unwrap().join().unwrap();
    }
}

struct Move {
    cancel: DownloadCancel,
    to: PathBuf,
    /// The place in the queue of an unfinished download, and whether it finished before it could be stopped.
    queued: Option<(i64, bool)>,
}

impl Moves {
    pub fn holds(&self, id: u64) -> bool {
        self.jobs.contains_key(&id)
    }

    pub fn is_waiting(&self, id: u64) -> bool {
        self.running != Some(id) && self.holds(id)
    }

    /// The token of a move of either kind.
    fn token(&self, id: u64) -> Option<&DownloadCancel> {
        let storage = self.storage.as_ref().filter(|(job, _)| *job == id);
        self.jobs.get(&id).map(|job| &job.cancel).or(storage.map(|(_, cancel)| cancel))
    }

    pub fn is_cancelled(&self, id: u64) -> bool {
        self.token(id).is_some_and(DownloadCancel::is_cancelled)
    }

    pub fn moves_storage(&self) -> bool {
        self.storage.is_some()
    }

    #[cfg(test)]
    pub fn hold(&self) -> impl Drop {
        let (send, held) = std::sync::mpsc::channel();
        let (busy, (release, wait)) = (self.busy.clone(), std::sync::mpsc::channel::<()>());
        let thread = std::thread::spawn(move || {
            let _busy = busy.write();
            send.send(()).unwrap();
            let _ = wait.recv();
        });
        held.recv().unwrap();
        Hold(Some(release), Some(thread))
    }

    /// The job that saves preservation locations is over.
    pub fn end_storage(&mut self, id: u64) {
        self.storage.take_if(|(job, _)| *job == id);
    }
}

fn report(name: &str, done: u64, total: u64) -> Progress {
    Progress { name: name.into(), via: MOVING, done, total, position: 1, count: 1, folder: None, blocks: None }
}

/// The row for all that this device preserves, while it moves to other locations.
pub(super) fn preserved() -> Row {
    let cells = ["Preserved data", "", "", "Preservation", ""].map(String::from);
    Row { copy: cells[0].clone(), cells, kind: Kind::Folder, ..Default::default() }
}

impl Controller {
    /// Move a download that is not running. Its row shows how far that is.
    pub(super) fn move_transfer(
        &mut self,
        id: u64,
        mut row: Row,
        target: TransferTarget,
        to: PathBuf,
        queued: Option<(i64, bool)>,
    ) {
        row.facts.push(["Moving to".into(), to.display().to_string()]);
        let active = Active {
            name: row.cells[0].clone(),
            status: "Waiting".into(),
            via: MOVING.into(),
            percent: Some(Percent::default()),
            kind: row.kind,
            moving: Some(Arc::new(row)),
            ..Default::default()
        };
        self.active.insert(id, active);
        self.moves.jobs.insert(id, Move { cancel: DownloadCancel::new(), to: to.clone(), queued });
        self.moves.waiting.push_back((id, target, to));
        self.next_move();
    }

    fn next_move(&mut self) {
        if self.moves.running.is_some() {
            return;
        }
        let Some((id, target, to)) = self.moves.waiting.pop_front() else { return };
        self.moves.running = Some(id);
        let active = self.active.get_mut(&id).unwrap();
        active.status = MOVING.into();
        let name = active.name.clone();
        let (cancel, busy) = (self.moves.jobs[&id].cancel.clone(), self.moves.busy.clone());
        self.work(id, false, false, move |_, node, tell| {
            let _busy = busy.read();
            let change = TransferChange::SetLocation(to);
            let mut tell = |done, total| tell(report(&name, done, total), None);
            node.change_transfer_with_progress(&target, &change, &cancel, &mut tell)?;
            Ok(Outcome::Message(String::new()))
        });
    }

    pub(super) fn moved(&mut self, ui: &dyn Ui, id: u64, result: Result<(), String>) {
        let Some(job) = self.moves.jobs.remove(&id) else { return };
        self.moves.running.take_if(|running| *running == id);
        self.active.remove(&id);
        self.downloads.remove(&id);
        match job.queued {
            Some((queued, true)) => {
                if let Err(e) = self.node.forget_queued(queued) {
                    ui.alert("Download queue", &e);
                }
            }
            // It goes on in the new folder, or in the old one if the move failed.
            Some((queued, false)) => self.resume(ui, queued, false),
            None => (),
        }
        match result {
            Ok(()) => self.moves.moved.push(job.to),
            Err(e) if e == DOWNLOAD_CANCELLED => (),
            Err(e) => self.moves.errors.push(e),
        }
        self.next_move();
        self.mark_downloads(ui);
        if self.moves.running.is_some() {
            return;
        }
        let (moved, errors) = (std::mem::take(&mut self.moves.moved), std::mem::take(&mut self.moves.errors));
        self.status = match (&moved[..], errors.len()) {
            ([], 0) => "Move cancelled".into(),
            ([], _) => "Could not move the transfer".into(),
            ([to], 0) => format!("Moved to {}", to.display()),
            (_, failed) => format!("Moved {} of {} transfers", moved.len(), moved.len() + failed),
        };
        match &errors[..] {
            [] => (),
            [error] => ui.alert("Set location", error),
            _ => {
                let shown = errors.iter().take(4).map(String::as_str).collect::<Vec<_>>().join("\n");
                ui.alert("Set location", &format!("{} transfers could not be moved.\n\n{shown}", errors.len()));
            }
        }
        self.refresh_transfers(ui);
    }

    pub(super) fn cancel_move(&mut self, ui: &dyn Ui, id: u64) {
        if self.moves.is_waiting(id) {
            self.moves.waiting.retain(|(other, ..)| *other != id);
            return self.moved(ui, id, Err(DOWNLOAD_CANCELLED.into()));
        }
        let Some(cancel) = self.moves.token(id) else { return };
        cancel.cancel();
        if let Some(active) = self.active.get_mut(&id) {
            active.status = "Cancelling…".into();
        }
        self.mark_downloads(ui);
    }

    /// Run work that saves the preservation locations. It reports what it moves.
    pub(super) fn move_storage(
        &mut self,
        run: impl FnOnce(&DownloadCancel, &mut dyn FnMut(u64, u64)) -> Outcome + Send + 'static,
    ) -> u64 {
        let (cancel, busy) = (DownloadCancel::new(), self.moves.busy.clone());
        let token = cancel.clone();
        let id = self.start_job("Saving settings", "", move |_, _, tell| {
            let _busy = busy.read();
            Ok(run(&token, &mut |done, total| tell(report("Preserved data", done, total), None)))
        });
        self.moves.storage = Some((id, cancel));
        id
    }

    /// Stop all moves, and wait until what they had copied is gone again.
    pub(super) fn end_moves(&mut self, ui: &dyn Ui) {
        self.moves.waiting.clear();
        let storage = self.moves.storage.iter().map(|(_, cancel)| cancel);
        self.moves.jobs.values().map(|job| &job.cancel).chain(storage).for_each(DownloadCancel::cancel);
        let busy = self.moves.busy.clone();
        super::keys::wait(ui, move || drop(busy.write()));
    }

    pub(super) fn is_moving(&self) -> bool {
        self.active.values().any(|active| active.moving.is_some())
    }
}
