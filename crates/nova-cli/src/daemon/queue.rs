//! Keep the desktop queue format, including paused jobs and individual files.
use clap::Subcommand;
use nova_core::{DownloadCancel, Nova, Queued, Turn};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

#[derive(Subcommand)]
pub enum QueueAction {
    Pause {
        id: i64,
    },
    Resume {
        id: i64,
    },
    /// Remove the job without deleting completed files.
    Cancel {
        id: i64,
    },
}

#[derive(Default)]
pub struct Queue {
    active: HashMap<i64, (DownloadCancel, thread::JoinHandle<Result<(), String>>)>,
    failed: HashMap<i64, (Instant, String)>,
}

fn saved(q: &Queued) -> Result<Value, String> {
    if q.state.is_empty() {
        return Ok(json!({}));
    }
    let v: Value = serde_json::from_str(&q.state).map_err(super::err)?;
    if !v.is_object() {
        return Err("Invalid download settings".into());
    }
    Ok(v)
}

fn paused(v: &Value) -> bool {
    v["held"] == true || v["settings"]["paused"] == true
}

fn priority(v: &Value) -> u8 {
    match v["priority"].as_str() {
        Some("High") => 2,
        Some("Low") => 0,
        _ => 1,
    }
}

impl Queue {
    pub fn manage(&mut self, node: &Nova, action: Option<QueueAction>) -> Result<Value, String> {
        let items = node.queued()?;
        if let Some(action) = action {
            use QueueAction::*;
            let id = match action {
                Pause { id } | Resume { id } | Cancel { id } => id,
            };
            let item = items.iter().find(|q| q.id == id).ok_or("Unknown queued download")?;
            if matches!(action, Cancel { .. }) {
                node.forget_queued(id)?;
            } else {
                let mut s = saved(item)?;
                s["settings"]["paused"] = json!(matches!(action, Pause { .. }));
                if s["settings"]["priority"].is_null() {
                    s["settings"]["priority"] = json!("Normal");
                }
                s["held"] = json!(false);
                node.set_queued(id, &s.to_string())?;
            }
            if !matches!(action, Resume { .. }) {
                if let Some((cancel, _)) = self.active.get(&id) {
                    cancel.cancel();
                }
            }
            self.failed.remove(&id);
            return Ok(json!({"ok":true}));
        }
        let mut jobs = vec![];
        for item in items {
            jobs.push(json!({"id":item.id,"name":item.hit.file.name,"folder":item.folder,
                "paused":paused(&saved(&item)?),"active":self.active.contains_key(&item.id),
                "error":self.failed.get(&item.id).map(|e| &e.1)}));
        }
        Ok(json!({"jobs":jobs,"progress":nova_core::live::downloads(node.directory()).into_iter()
            .map(|(hit,progress)|json!({"name":hit.file.name,"progress":progress})).collect::<Vec<_>>()}))
    }

    fn tick(&mut self, node: &Arc<Nova>, stop: &DownloadCancel) -> Result<(), String> {
        let finished: Vec<_> = self.active.iter().filter(|(_, (_, h))| h.is_finished()).map(|(&id, _)| id).collect();
        for id in finished {
            let (cancel, handle) = self.active.remove(&id).unwrap();
            match handle.join().map_err(|_| "Download worker panicked")? {
                Ok(()) => node.forget_queued(id)?,
                Err(e) if !cancel.is_cancelled() => {
                    self.failed.insert(id, (Instant::now(), e));
                }
                _ => (),
            }
        }
        if stop.is_cancelled() || self.active.len() >= 3 {
            return Ok(());
        }
        let mut waiting = vec![];
        for item in node.queued()? {
            let settings = saved(&item)?;
            if !paused(&settings)
                && !self.active.contains_key(&item.id)
                && self.failed.get(&item.id).is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(30))
            {
                waiting.push((item, settings));
            }
        }
        waiting.sort_by_key(|(_, s)| std::cmp::Reverse(priority(&s["settings"])));
        for (item, state) in waiting.into_iter().take(3 - self.active.len()) {
            let node = node.clone();
            let id = item.id;
            let cancel = stop.child_token();
            let token = cancel.clone();
            let worker = thread::Builder::new()
                .name("nova-download".into())
                .spawn(move || {
                    let mut reporter = nova_core::live::Reporter::start(node.directory(), &item.hit);
                    node.download_queued(
                        &item,
                        &token,
                        |rows, pending| {
                            let settings = |i: usize| &state["files"][rows[i].path.as_deref().unwrap_or("")];
                            let allowed: Vec<_> =
                                pending.iter().copied().filter(|&i| settings(i)["paused"] != true).collect();
                            let first = allowed
                                .iter()
                                .copied()
                                .min_by_key(|&i| std::cmp::Reverse(priority(settings(i))))
                                .ok_or("Remaining files are paused")?;
                            let mut turn = Turn::new(first, token.child_token());
                            turn.beside = Some(Arc::new(
                                allowed
                                    .into_iter()
                                    .filter(|&i| priority(settings(i)) == priority(settings(first)))
                                    .collect(),
                            ));
                            Ok(turn)
                        },
                        |p| {
                            if let Some(r) = &mut reporter {
                                r.report(&p);
                            }
                        },
                        |_, _| {},
                    )
                    .map(|_| ())
                })
                .map_err(super::err)?;
            self.failed.remove(&id);
            self.active.insert(id, (cancel, worker));
        }
        Ok(())
    }

    pub fn run(queue: Arc<Mutex<Self>>, node: Arc<Nova>, stop: DownloadCancel) -> Result<(), String> {
        let result = loop {
            let mut q = queue.lock().unwrap();
            if let Err(e) = q.tick(&node, &stop) {
                break Err(e);
            }
            if stop.is_cancelled() && q.active.is_empty() {
                break Ok(());
            }
            drop(q);
            thread::sleep(Duration::from_millis(350));
        };
        if result.is_err() {
            stop.cancel();
            for (_, (token, worker)) in queue.lock().unwrap().active.drain() {
                token.cancel();
                let _ = worker.join();
            }
        }
        result
    }
}
