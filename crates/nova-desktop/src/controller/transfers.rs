//! Actions on a whole download, including an expanded folder.
use super::{keys, schedule, Action, Controller, Field, Row, Ui, MOVING};
use nova_core::{Past, TransferChange, TransferTarget};

pub(super) enum Target {
    Running(u64),
    Finished(TransferTarget),
}

pub(super) fn choose(ui: &dyn Ui, row: &Row, action: Action) -> Option<(Target, TransferChange)> {
    let target = target(row)?;
    let name = &row.cells[0];
    let change = match action {
        Action::SetLocation => TransferChange::SetLocation(ui.files(action).into_iter().next()?),
        Action::DeleteTransfer => {
            let prompt = if row.job.is_some() {
                format!("Stop downloading “{name}” and remove it from Transfers?")
            } else {
                format!("Remove “{name}” from Transfers?")
            };
            let hint = match &row.saved {
                Some(path) => format!("{prompt}\n\n{}", path.display()),
                None => prompt,
            };
            deletion(ui, "Delete transfer", &hint, row.saved.is_some() || row.job.is_some())?
        }
        _ => return None,
    };
    Some((target, change))
}

fn deletion(ui: &dyn Ui, title: &str, hint: &str, has_files: bool) -> Option<TransferChange> {
    let hint = format!("{hint}\n\nNova also stops BitTorrent seeding for files saved by these transfers and frees any unneeded seed copies.");
    let files = if has_files {
        let label = if title == "Delete transfer" {
            "Also permanently delete all files downloaded by this transfer"
        } else {
            "Also permanently delete all files downloaded by these transfers"
        };
        let fields = [Field::Check(label, false)];
        let values = ui.form(title, &hint, &fields, "Delete")?;
        values.first().is_some_and(|v| v == "true")
    } else {
        if !ui.confirm(title, &hint, "Delete") {
            return None;
        }
        false
    };
    Some(TransferChange::Delete { files })
}

fn target(row: &Row) -> Option<Target> {
    let name = &row.cells[0];
    Some(if let Some(id) = row.job {
        Target::Running(id)
    } else {
        let id = row.folder_id.map(Past::Folder).or_else(|| row.history_id.map(Past::File))?;
        Target::Finished(TransferTarget::History { row: id, name: name.clone(), path: row.saved.clone() })
    })
}

impl Controller {
    pub(super) fn batch_transfers(&mut self, ui: &dyn Ui, action: Action, rows: &[std::sync::Arc<Row>]) {
        use Action::*;
        let eligible: Vec<_> = rows
            .iter()
            .filter(|row| row.actions.iter().any(|a| *a == action || matches!((a, action), (Priority(_), Priority(_)))))
            .collect();
        if eligible.is_empty() {
            return;
        }
        let jobs: Vec<_> = eligible.iter().filter_map(|r| r.job).collect();
        match action {
            Pause | Resume | Priority(_) => {
                for id in jobs {
                    self.queue.edit(id, None, action);
                    self.keep(id);
                }
                self.mark_downloads(ui);
            }
            Cancel => self.cancel(jobs),
            CancelMove => jobs.into_iter().for_each(|id| self.cancel_move(ui, id)),
            DeleteTransfer | SetLocation => {
                let change = if action == SetLocation {
                    let Some(path) = ui.files(action).into_iter().next() else { return };
                    TransferChange::SetLocation(path)
                } else {
                    let mut hint = format!("Remove {} transfers and stop any unfinished downloads?", eligible.len());
                    for row in eligible.iter().take(5) {
                        hint.push_str("\n");
                        hint.push_str(&row.cells[0]);
                    }
                    if eligible.len() > 5 {
                        hint.push_str(&format!("\n…and {} more", eligible.len() - 5))
                    }
                    let any = eligible.iter().any(|r| r.saved.is_some() || r.job.is_some());
                    let Some(change) = deletion(ui, "Delete transfers", &hint, any) else { return };
                    change
                };
                let mut completed = vec![];
                for row in eligible {
                    match (target(row), &change) {
                        (Some(Target::Finished(t)), TransferChange::Delete { .. }) => completed.push(t),
                        (Some(target), _) => self.change_transfer(ui, row, target, change.clone()),
                        (None, _) => (),
                    }
                }
                if completed.is_empty() {
                    return;
                }
                let node = self.node.clone();
                let total = completed.len();
                let errors: Vec<_> = keys::wait(ui, move || {
                    completed.into_iter().filter_map(|t| node.change_transfer(&t, &change).err()).collect()
                });
                self.status = format!("Updated {} of {total} completed transfers", total - errors.len());
                if !errors.is_empty() {
                    ui.alert(
                        "Transfers",
                        &format!(
                            "{} transfers could not be updated.\n\n{}",
                            errors.len(),
                            errors.into_iter().take(4).collect::<Vec<_>>().join("\n")
                        ),
                    );
                }
                self.refresh_transfers(ui);
            }
            _ => (),
        }
    }

    pub(super) fn change_transfer(&mut self, ui: &dyn Ui, row: &Row, target: Target, change: TransferChange) {
        match target {
            Target::Finished(target) => match change {
                TransferChange::SetLocation(to) => {
                    self.next_job += 1;
                    self.move_transfer(self.next_job, row.clone(), target, to, None);
                    self.mark_downloads(ui);
                }
                TransferChange::Delete { .. } => self.delete_transfer(ui, target, change, true),
            },
            Target::Running(id) => {
                let Some(job) = self.downloads.get(&id) else { return };
                if job.cancel.is_cancelled() {
                    return;
                }
                if let TransferChange::SetLocation(path) = &change {
                    if job.destination.get().is_some_and(|p| p.as_ref().ok() == Some(path)) {
                        return;
                    }
                }
                // Stop writes first. Event::Finished applies the edit before retiring
                // or resuming this same queue entry, including any files just saved.
                self.keep(id);
                let job = self.downloads.get_mut(&id).unwrap();
                job.change = Some(change);
                job.cancel.cancel();
                self.queue.remove(id);
                if let Some(active) = self.active.get_mut(&id) {
                    active.status =
                        if matches!(job.change, Some(TransferChange::SetLocation(_))) { MOVING } else { "Deleting…" }
                            .into();
                }
                self.mark_downloads(ui);
            }
        }
    }

    pub(super) fn delete_transfer(
        &mut self,
        ui: &dyn Ui,
        target: TransferTarget,
        change: TransferChange,
        finished: bool,
    ) {
        let node = self.node.clone();
        let result = keys::wait(ui, || node.change_transfer(&target, &change));
        if let TransferTarget::Queued(id) = target {
            if finished {
                if let Err(e) = self.node.forget_queued(id) {
                    ui.alert("Download queue", &e);
                }
            } else if result.is_err() {
                self.resume(ui, id, true);
            }
        }
        match result {
            Ok(()) if matches!(change, TransferChange::Delete { files: true }) => {
                self.status = "Deleted the transfer and its downloaded files".into()
            }
            Ok(()) => self.status = "Removed the transfer".into(),
            Err(e) => {
                self.status = "Could not update the transfer".into();
                ui.alert("Delete transfer", &e);
            }
        }
        self.refresh_transfers(ui);
    }

    /// Go on with a download that was stopped to change it, in the folder that the queue has for it now.
    pub(super) fn resume(&mut self, ui: &dyn Ui, id: i64, paused: bool) {
        match self
            .node
            .queued()
            .and_then(|items| items.into_iter().find(|q| q.id == id).ok_or("Missing download in the queue.".into()))
        {
            Ok(item) => {
                let mut saved: schedule::Saved = serde_json::from_str(&item.state).unwrap_or_default();
                saved.settings.paused |= paused;
                self.begin(item, saved);
                if paused {
                    self.keep(self.next_job);
                }
            }
            Err(e) => ui.alert("Download queue", &e),
        }
    }

    pub(super) fn refresh_transfers(&mut self, ui: &dyn Ui) {
        // Saved folder trees contain absolute paths and must be read again.
        self.folders.clear();
        if self.detail.take().is_some() {
            ui.detail(None);
        }
        self.navigation.invalidate();
        self.refresh(true);
    }
}
