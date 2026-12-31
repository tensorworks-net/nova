mod ipc;
mod queue;
use crate::{Args, Command};
use clap::Parser;
use nova_core::{DownloadCancel, Nova};
use queue::Queue;
pub use queue::QueueAction;
use serde_json::{json, Value};
use std::{
    fs::File,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};
use tokio::time::timeout;

pub static STOP: OnceLock<DownloadCancel> = OnceLock::new();
type Reply = Result<Value, String>;
type Request = (Vec<String>, Option<String>);

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

pub fn acquire(dir: &Path) -> Result<File, String> {
    let lease = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("serve.lock"))
        .map_err(err)?;
    lease.try_lock().map_err(|e| format!("Cannot acquire service lock (already serving this profile?): {e}"))?;
    if STOP.get().is_none() {
        let token = STOP.get_or_init(DownloadCancel::new).clone();
        ctrlc::set_handler(move || token.cancel()).map_err(err)?;
    }
    Ok(lease)
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread().enable_all().thread_stack_size(8 * 1024 * 1024).build().map_err(err)
}

pub fn request(dir: &Path, command: &Command) -> Reply {
    use Command::*;
    let invite = match command {
        Follow { version: text, .. } | Replicate { index: text, .. } => {
            let value = crate::target(text.clone())?;
            (text == "-").then(|| value.to_string())
        }
        _ => None,
    };
    let argv = std::env::args_os()
        .map(|s| s.into_string().map_err(|_| "Remote arguments must be Unicode"))
        .collect::<Result<Vec<_>, _>>()?;
    let body = zeroize::Zeroizing::new(serde_json::to_vec(&(argv, invite)).map_err(err)?);
    let limit = if matches!(command, Health | Stop) { 5 } else { 300 };
    runtime()?.block_on(async {
        timeout(Duration::from_secs(limit), async {
            let mut stream =
                ipc::Listener::connect(dir).await.map_err(|e| format!("Cannot reach Nova service: {e}"))?;
            ipc::write(&mut stream, &body).await.map_err(err)?;
            let bytes = ipc::read(&mut stream, 64 * 1024 * 1024).await.map_err(err)?;
            serde_json::from_slice::<Reply>(&bytes).map_err(err)?
        })
        .await
        .map_err(|_| "Service request timed out. Check status before retrying.")?
    })
}

struct Service {
    node: Arc<Nova>,
    queue: Arc<Mutex<Queue>>,
    started: Instant,
    stop: DownloadCancel,
}

impl Service {
    fn enqueue(&self, hit: nova_core::Hit, only: &[String], output: Option<&Path>, paused: bool) -> Reply {
        if output.is_some_and(|p| !p.is_absolute()) {
            return Err("Use an absolute service download directory".into());
        }
        let dir = output.map(Path::to_owned).unwrap_or_else(|| self.node.directory().join("downloads"));
        let state = json!({"settings":{"paused":paused,"priority":"Normal"}});
        let id = self.node.enqueue_durable(&hit, only, Some(&dir), state.to_string())?;
        Ok(json!({"queued":id}))
    }

    fn health(&self) -> Reply {
        let mut workers = self.node.service_workers()?;
        workers["downloads"] = json!(!self.stop.is_cancelled());
        let ready = workers.as_object().unwrap().values().all(|v| v == true);
        let snapshot = self.node.replication_snapshot()?;
        Ok(json!({"ready":ready, "workers":workers,"pid":std::process::id(),
            "peer_id":self.node.peer_id(),"data_dir":self.node.directory(),"uptime_seconds":self.started.elapsed().as_secs(),
            "peers":self.node.peers().len(),"replication_failures":snapshot.datasets.iter().filter(|d| d.failed>0).count()}))
    }

    fn handle(&self, (args, invite): Request) -> Reply {
        use Command::*;
        let mut cmd = Args::try_parse_from(args).map_err(err)?.command;
        let node = &self.node;
        match &mut cmd {
            Health => return self.health(),
            Stop => {
                self.stop.cancel();
                return Ok(json!({"stopping":true}));
            }
            Queue { action } => return self.queue.lock().unwrap().manage(node, action.take()),
            Download { index, file, only, output, paused } => {
                return self.enqueue(node.file(index, *file)?, only, output.as_deref(), *paused);
            }
            DownloadTorrent { source, only, output, paused } => {
                if !source.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("magnet:"))
                    && !Path::new(source).is_absolute()
                {
                    return Err("Use an absolute torrent file path or magnet link".into());
                }
                return self.enqueue(crate::torrent_hit(node, source, &self.stop)?, only, output.as_deref(), *paused);
            }
            Follow { version: text, .. } | Replicate { index: text, .. } => {
                if text == "-" {
                    *text = invite.ok_or("No invite supplied")?;
                }
            }
            Connection { route, .. } | Bittorrent { route, .. } if route.proxy_password_stdin => {
                return Err("Configure proxy credentials offline".into())
            }
            Peers { .. }
            | Indexes
            | Unfollow { .. }
            | Replication { .. }
            | Search { .. }
            | Files { .. }
            | Settings
            | Bridge { .. }
            | Usenet { .. }
            | PrivateOnly { .. }
            | Bandwidth { .. }
            | SeedingLimits { .. }
            | Compression { .. }
            | Seeding { .. }
            | TorrentStatus { .. }
            | Connection { .. }
            | Bittorrent { .. }
            | History { clear: false, move_from: None, delete: None, .. } => (),
            _ => return Err("Command unavailable over the service connection".into()),
        }
        crate::prepare_peers(node, &cmd)?;
        crate::execute(node, cmd)
    }
}

async fn exchange(mut stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin, service: Arc<Service>) {
    let Ok(Ok(bytes)) = timeout(Duration::from_secs(5), ipc::read(&mut stream, 256 * 1024)).await else { return };
    let request = serde_json::from_slice::<Request>(&zeroize::Zeroizing::new(bytes)).map_err(err);
    let result = tokio::task::spawn_blocking(move || request.and_then(|r| service.handle(r)))
        .await
        .unwrap_or_else(|e| Err(err(e)));
    if let Ok(data) = serde_json::to_vec(&result) {
        let _ = timeout(Duration::from_secs(5), ipc::write(&mut stream, &data)).await;
    }
}

async fn listen(service: Arc<Service>, worker: &thread::JoinHandle<Result<(), String>>) -> Result<(), String> {
    let mut listener = ipc::Listener::bind(service.node.directory()).map_err(err)?;
    let mut clients = tokio::task::JoinSet::new();
    let mut check = tokio::time::interval(Duration::from_secs(2));
    if service.stop.is_cancelled() {
        return Ok(());
    }
    crate::service::ready()?;
    println!("{}", json!({"ready":true,"peer_id":service.node.peer_id(),"data_dir":service.node.directory()}));
    loop {
        tokio::select! {
            biased;
            _ = service.stop.cancelled() => break,
            _ = check.tick() => {
                if worker.is_finished() || !service.node.service_workers_running() {
                    return Err(format!("Service worker stopped: {}",service.node.service_workers()?));
                }
            }
            Some(result) = clients.join_next() => { result.map_err(err)?; }
            next = listener.accept(), if clients.len()<16 => {
                clients.spawn(exchange(next.map_err(err)?,service.clone()));
            }
        }
    }
    crate::service::stopping();
    drop(listener);
    while clients.join_next().await.is_some() {}
    Ok(())
}

pub fn serve(node: Nova) -> Reply {
    node.rebuild_search_dbs()?;
    node.queued()?;
    node.start_service_workers()?;
    let node = Arc::new(node);
    let stop = STOP.get().unwrap().clone();
    let service =
        Arc::new(Service { node: node.clone(), queue: Arc::default(), started: Instant::now(), stop: stop.clone() });
    let queue = service.queue.clone();
    let owner = node.clone();
    let token = stop.clone();
    let worker =
        thread::Builder::new().name("nova-queue".into()).spawn(move || Queue::run(queue, owner, token)).map_err(err)?;
    let result = runtime().and_then(|rt| rt.block_on(listen(service, &worker)));
    stop.cancel();
    let downloads = worker.join();
    node.shutdown_service();
    result?;
    downloads.map_err(|_| "Queue worker panicked")??;
    Ok(json!({"stopped":true}))
}
