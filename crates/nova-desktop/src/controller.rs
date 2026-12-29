pub mod create;
mod index;
mod keys;
mod locations;
mod moves;
mod navigation;
pub mod preservation;
mod publishing;
mod schedule;
mod settings;
#[cfg(test)]
mod tests;
mod torrents;
mod transfers;
mod watch;

use crate::columns::{Column, Picker};
use crate::detail::{Detail, FileActivity, Files, Shared, Tree};
use crate::filters;
use crate::history::{self, Told, View};
use crate::limit::Limit;
use crate::metadata::{self, Table};
use crate::preview;
use crate::rows::{Rows, Source};
use crate::shield::{Shield, Shields};
use crate::view::*;
use nova_core::{DownloadCancel, DownloadLocation, Hit, Nova, Progress, Queued, SearchMode};
pub use settings::Pages;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

type Metadata = serde_json::Map<String, serde_json::Value>;

/// The zero-width column takes the remaining space. Each row is built
/// from the original values, so punctuation in a name stays in its cell.
#[derive(Default)]
pub struct Grid {
    pub colors: Vec<crate::graph::Color>,
    pub check_height: Option<i32>,
    pub columns: &'static [(&'static str, i32)],
    pub rows: Vec<Vec<String>>,
    /// Full permanent IDs by row, empty when a row has no unambiguous index.
    pub index_ids: Vec<String>,
}

impl Grid {
    pub fn new<const N: usize>(
        columns: &'static [(&'static str, i32); N],
        rows: impl IntoIterator<Item = [String; N]>,
    ) -> Self {
        Self {
            colors: vec![],
            check_height: None,
            columns,
            rows: rows.into_iter().map(Vec::from).collect(),
            index_ids: vec![],
        }
    }

    pub fn indexes<'a>(entries: impl Iterator<Item = (&'a str, &'a str)>) -> Self {
        let mut ids = vec![];
        let mut grid = Self::new(
            &[("Name", 0), ("Index ID", 150)],
            entries.map(|(name, root)| {
                ids.push(root.to_owned());
                [name.to_owned(), short(root).to_owned()]
            }),
        );
        grid.index_ids = ids;
        grid
    }
}

#[derive(Clone)]
pub enum Editor {
    Text,
    Password,
    Choice(Vec<String>),
}
#[derive(Clone)]
pub enum Field<'a> {
    Heading(&'a str),
    Row(&'a str, &'a str, Editor),
    Text(&'a str, &'a str),
    IndexId(&'a str, &'a str),
    Folder {
        label: &'a str,
        value: &'a str,
        reset: &'a str,
        default: &'a str,
    },
    Path(&'a str, &'a str),
    /// Label, read-only value and whether the copy button shows confirmation.
    Copyable(&'a str, &'a str, bool),
    /// Label, amount and the slider beside it.
    Limit(&'a str, &'a str, &'a Limit),
    Secret(&'a str),
    Choice(&'a str, Vec<String>),
    Read(&'a str),
    /// Label, rows, selected row and height.
    List(&'a str, &'a Grid, usize, i32),
    /// Rows with a check mark. The value has a 1 or 0 for each.
    Checks(&'a str, &'a Grid, &'a [bool]),
    Buttons(&'a [&'a str]),
    Check(&'a str, bool),
    /// Applies the new state immediately and redraws the current page.
    Toggle(&'a str, bool),
    /// Rows of names, types and values, encoded by [`metadata::encode`].
    Table(Table, &'a str, metadata::Picks),
    /// Heading, value and the counts for each segment when known.
    Meter(&'a str, &'a str, Option<&'a crate::graph::Meter>),
    /// Names and values to read.
    Facts(&'a [[String; 2]]),
    /// Versions and their changes. Only a window with a side menu shows it, alone in a section.
    History(&'a View),
}

impl Field<'_> {
    pub const COPY: &'static str = "Copy";

    pub fn pressed(&self, value: &str) -> Option<String> {
        match self {
            Self::Buttons(_) | Self::Copyable(..) if !value.is_empty() => Some(value.to_owned()),
            Self::Toggle(label, active) if (value == "true") != *active => Some(label.to_string()),
            _ => None,
        }
    }

    pub fn is_search(fields: &[Self]) -> bool {
        matches!(fields, [Self::Text(..), Self::Table(Table::Filters, ..)])
    }

    #[cfg(any(windows, target_os = "macos"))]
    pub fn copy_caption(copied: bool) -> &'static str {
        if copied {
            "Copied"
        } else {
            Self::COPY
        }
    }

    /// The same field with another value.
    pub fn with<'b>(&'b self, value: &'b str) -> Field<'b> {
        match self {
            Field::Row(label, _, editor) => Field::Row(label, value, editor.clone()),
            Field::Text(label, _) => Field::Text(label, value),
            Field::IndexId(label, _) => Field::IndexId(label, value.trim()),
            Field::Table(table, _, picks) => Field::Table(*table, value, picks.clone()),
            Field::Folder { label, reset, default, .. } => Field::Folder { label, value, reset, default },
            Field::Limit(label, _, limit) => Field::Limit(label, value, limit),
            Field::Check(label, _) => Field::Check(label, value == "true"),
            Field::Choice(label, choices) => {
                // A choice starts at its first option.
                let (first, rest) = choices.iter().cloned().partition::<Vec<_>, _>(|c| c == value);
                Field::Choice(label, [first, rest].concat())
            }
            _ => self.clone(),
        }
    }
}

/// The fields with what was typed in them before, if anything was.
pub fn with_values<'a>(fields: &'a [Field], values: &'a [String]) -> Vec<Field<'a>> {
    let values = values.iter().map(Some).chain(std::iter::repeat(None));
    fields.iter().zip(values).map(|(field, value)| value.map_or_else(|| field.clone(), |v| field.with(v))).collect()
}

/// Keep the field quiet until the user starts entering an address.
pub fn follow_warning(input: &str) -> &'static str {
    let text = input.trim();
    if text.is_empty() || nova_core::validate_invite(text).is_ok() {
        ""
    } else if text.starts_with("nova-invite-") {
        "This invite is incomplete or damaged. Copy the entire invite again."
    } else if text.starts_with("nova:") {
        "This Nova link is invalid. Copy the full index or entry link."
    } else {
        "An index ID needs 64 hexadecimal characters (0–9, A–F)."
    }
}

/// The form that a page shows instead of a list, and its button.
pub fn page_form(page: &Page) -> Option<(Vec<Field<'static>>, &'static str)> {
    use Field::*;
    Some(match page {
        Page::Create => (vec![Text("Index name", "")], "Create index"),
        Page::Follow => (
            vec![
                IndexId("Index ID, URL or invite", ""),
                Check("Lightweight follow · fetch metadata only when needed", false),
            ],
            "Follow",
        ),
        _ => return None,
    })
}

/// The height of a box that fits this text without growing past `most`.
pub fn read_height(text: &str, most: i32) -> i32 {
    let lines: usize = text.trim_end().lines().map(|l| l.chars().count().div_ceil(64).max(1)).sum();
    (lines as i32 * 17 + 16).clamp(54, most)
}

pub trait Ui {
    fn transfer_selection(&self) -> Vec<usize> {
        vec![]
    }
    fn quit(&self);
    fn draw(&self, screen: &Screen);
    fn transfer(&self, index: usize, row: &Row);
    /// The Transfers sidebar menu is available even when another page is open.
    fn transfers_paused(&self, _: bool) {}
    /// Move the keyboard to the first field of the page.
    fn focus_form(&self) {}
    fn add_signer(&self, _: create::Key) {}
    /// Other rows of the same list are held now.
    fn rows(&self, _: &Rows) {}
    /// Put a query in the search box.
    fn searched(&self, _: &str) {}
    /// Select a row and scroll to it.
    fn pick(&self, _: usize) {}
    fn status(&self, text: &str, network: NetworkStatus);
    fn edit_columns(&self, picker: Picker) -> Option<Vec<Column>>;
    fn form(&self, title: &str, hint: &str, fields: &[Field], ok: &str) -> Option<Vec<String>>;
    /// Show a window with a side menu. True means the user saved.
    fn settings(&self, pages: &mut dyn Pages, section: usize) -> bool;
    fn alert(&self, title: &str, message: &str);
    fn copy(&self, value: &str) {
        self.try_copy(value);
    }
    fn try_copy(&self, value: &str) -> bool;
    /// Show another entry below the list.
    fn detail(&self, detail: Option<&Shared>);
    /// Repaint after its checks, download states or text changed.
    fn detail_changed(&self);
    /// Repaint after its download went on.
    fn download_changed(&self);
    /// Pick files, one folder or torrents, depending on the action.
    fn files(&self, kind: Action) -> Vec<PathBuf>;
    /// Pick a key file to open, or where to save one under a suggested name.
    fn key_file(&self, title: &str, save: Option<&str>) -> Option<PathBuf>;
    /// Run slow work while the windows keep painting.
    fn wait(&self, work: &mut (dyn FnMut() + Send)) {
        work()
    }
    /// How far preservation is, by index.
    fn shields(&self, _: &Shields) {}
    /// Show a file beside the page, in place of the last one.
    fn preview(&self, _: Arc<preview::Session>) {}
    fn confirm(&self, title: &str, hint: &str, ok: &str) -> bool {
        self.form(title, hint, &[], ok).is_some()
    }
}

#[derive(Clone)]
pub struct Bus(pub Arc<dyn Fn(Event) + Send + Sync>);
impl Bus {
    pub fn send(&self, event: Event) {
        (self.0)(event);
    }
}

pub enum Event {
    Quit,
    Go(Page),
    /// Primary button pressed in a visible column of the main list.
    Sort(usize),
    /// File > Open link explicitly requests a download for a live entry.
    OpenLink,
    /// Follow a Nova URL that another program opened.
    Open(String),
    /// Show a page while the keyboard stays in the sidebar.
    Browse(Page),
    AddSigner(create::Input, String),
    /// The button of a page's form, with its values.
    Submit(Page, Zeroizing<Vec<String>>),
    Search(String),
    /// Explicit selection in a metadata menu, even on pages without a search box.
    SearchValue(String),
    Run(Action, Option<usize>),
    Select(Option<usize>),
    /// Rows of a long list arrived.
    Rows(Arc<Source>),
    /// The end of a peer search came into view.
    More,
    /// All rows of the list on the screen, and whether there are more than can be listed.
    Whole(u64, Result<All, String>),
    /// Run an action on a row of the file tree.
    Node(u64, usize, Action),
    /// Add the index of a page to one of your own, by its local ID.
    /// An action from the menu of a page in the sidebar.
    OnPage(Page, Action),
    Listed(u64, Result<Box<Tree>, String>),
    /// Copy one metadata property or all of them for the selection that opened the menu.
    CopyMetadata(u64, metadata::Export),
    /// What an entry refers to, and its metadata with names. The links come later.
    Relationships(u64, Option<Vec<metadata::Shown>>, Vec<metadata::Shown>),
    /// Preservation of an index has begun.
    Preserving,
    /// The indexes that are preserved, and how far each was in percent. The number says which read this is.
    Preserved(u64, BTreeMap<String, u8>),
    Resolved(u64, bool, Result<Option<Box<nova_core::ResolvedEntry>>, String>),
    Tick,
    External(Vec<Row>),
    ProfileChanged {
        catalog: bool,
        history: bool,
    },
    Locations(u64, Vec<Option<PathBuf>>),
    ItemActivity(u64, Arc<nova_core::PeerScope>, Vec<metadata::Shown>, Vec<crate::detail::ActivePeer>),
    Loaded(u64, Result<Box<Screen>, String>),
    Prepared(Box<Screen>),
    Finished(u64, Result<Outcome, String>),
    Progress(u64, Arc<Mutex<Option<Active>>>),
    Schedule,
    Saved(u64, String, PathBuf),
    Updated(String),
    RevealFailed(String),
}

fn reveal(path: PathBuf, folder: bool) -> Result<(), String> {
    if folder {
        std::fs::create_dir_all(&path).map_err(|e| e.to_string())?;
    } else if !path.is_file() {
        return Err("This file is no longer there.".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut explorer = std::process::Command::new("explorer.exe");
        if folder {
            explorer.arg(path);
        } else {
            explorer.raw_arg(format!("/select,\"{}\"", path.display()));
        }
        explorer.status().map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "macos")]
    {
        let mut finder = std::process::Command::new("/usr/bin/open");
        if !folder {
            finder.arg("-R");
        }
        if !finder.arg(path).status().map_err(|e| e.to_string())?.success() {
            return Err("Could not open the folder.".into());
        }
    }
    #[cfg(target_os = "linux")]
    if !std::process::Command::new("xdg-open")
        .arg(if folder { &path } else { path.parent().ok_or("Missing folder")? })
        .status()
        .map_err(|e| e.to_string())?
        .success()
    {
        return Err("Could not open the folder.".into());
    }
    Ok(())
}

/// The speed over the last seconds.
#[derive(Default)]
struct Pace {
    via: &'static str,
    seen: VecDeque<(Instant, u64)>,
}

impl Pace {
    const WINDOW: Duration = Duration::from_secs(5);

    fn at(&mut self, via: &'static str, done: u64) -> u64 {
        let now = Instant::now();
        if self.via != via || self.seen.back().is_some_and(|(_, last)| *last > done) {
            self.via = via;
            self.seen.clear();
        }
        self.seen.push_back((now, done));
        while self.seen.len() > 2 && now - self.seen[1].0 > Self::WINDOW {
            self.seen.pop_front();
        }
        let (begun, first) = self.seen[0];
        ((done - first) as f64 / (now - begun).as_secs_f64().max(0.1)) as u64
    }
}

/// How far a preservation job is.
struct Kept {
    metadata: u64,
    chunks: u64,
    percent: u8,
}

struct DownloadJob {
    key: String,
    /// Its ID in the queue that outlives a restart.
    queued: i64,
    /// Apply after the worker has released its current output.
    change: Option<nova_core::TransferChange>,
    /// Identifies a folder by index, entry and file list.
    folder: Option<(String, u64, String)>,
    /// Chosen files and directories in the folder. Empty means all.
    only: HashSet<String>,
    destination: Destination,
    cancel: DownloadCancel,
    /// By path within a folder, or by download key.
    saved: BTreeMap<String, PathBuf>,
    progress: BTreeMap<String, (crate::graph::Bar, u64)>,
}

impl DownloadJob {
    fn covers(&self, path: &str) -> bool {
        self.only.is_empty() || nova_core::covers(&self.only, path)
    }

    fn at_folder(&self, hit: &Hit, folder: Option<&Path>) -> bool {
        self.within(hit)
            && folder.is_none_or(|path| {
                self.destination.get().and_then(|d| d.as_deref().ok()).is_some_and(|base| path.parent() == Some(base))
            })
    }

    fn shown_in(&self, detail: &Detail) -> bool {
        detail.hit.as_ref().is_some_and(|hit| self.at_folder(hit, detail.folder_path.as_deref()))
    }

    fn within(&self, hit: &Hit) -> bool {
        self.folder.as_ref().is_some_and(|(index, file, root)| {
            *index == hit.index_id && *file == hit.file.id && hit.file.files.as_ref().is_some_and(|f| *root == f.root)
        })
    }
}

/// Mark the files of a folder that running downloads cover.
fn sync_tree(
    tree: &mut Tree,
    hit: &Hit,
    folder: Option<&Path>,
    jobs: &BTreeMap<u64, DownloadJob>,
    queue: &schedule::Queue,
) {
    if !hit.file.is_folder() {
        return;
    }
    let jobs: Vec<_> = jobs
        .iter()
        .filter(|(_, job)| job.at_folder(hit, folder))
        .map(|(&id, job)| (job, queue.status(id, None).held, queue.files(id)))
        .collect();
    if jobs.is_empty() && tree.state(0) != Some(DownloadState::InProgress) {
        return;
    }
    tree.sync(|path| {
        let mut saved = None;
        let mut active = None;
        for (job, held, files) in &jobs {
            if !job.covers(path) {
                continue;
            }
            if let Some(local) = job.saved.get(path) {
                saved = Some(local.clone());
            } else {
                let settings = files.get(path).copied().unwrap_or_default();
                active = Some(FileActivity {
                    priority: settings.priority,
                    paused: settings.paused,
                    held: if settings.paused { Some("Paused") } else { *held },
                    bar: job.progress.get(path).cloned(),
                });
            }
        }
        (saved, active)
    });
}

fn list_files(node: &Nova, hit: &Hit, folder: Option<&Path>) -> Result<Box<Tree>, String> {
    let files = node.folder_files(hit)?;
    let saved = locations(node, hit, &files, folder);
    Ok(Box::new(Tree::new(hit.file.name.clone(), files, saved)))
}

fn locations(node: &Nova, hit: &Hit, files: &[nova_core::FolderFile], folder: Option<&Path>) -> Vec<Option<PathBuf>> {
    if let Some(path) = folder {
        return node.folder_download_paths(hit, files, path).unwrap_or_else(|_| vec![None; files.len()]);
    }
    let mut saved = Vec::with_capacity(files.len());
    for part in files.chunks(1000) {
        let hits: Vec<_> = part.iter().map(|f| Hit { file: hit.file.member(f), ..hit.clone() }).collect();
        saved.extend(node.download_paths(&hits).unwrap_or_else(|_| vec![None; hits.len()]));
    }
    saved
}

/// Apply the same controls to a transfer and its corresponding library entry.
fn controls(row: &mut Row, queue: &schedule::Queue, download: bool) {
    let Some(id) = row.job.filter(|_| !row.is_moving()) else { return };
    let status = queue.status(id, None);
    let at = row.actions.iter().position(|a| *a == Action::Cancel).unwrap_or(row.actions.len());
    row.actions.insert(at, if status.settings.paused { Action::Resume } else { Action::Pause });
    if download {
        let priority = status.settings.priority;
        row.actions.insert(at + 1, Action::Priority(priority));
    }
    row.held = status.held;
    if let Some(held) = row.held {
        if row.file.is_none() {
            row.cells[1] = held.into();
            row.eta = None;
            for metric in row.metrics.iter_mut().take(2) {
                metric.clear();
            }
        }
        row.facts.retain(|[name, _]| !matches!(name.as_str(), "Speed" | "Status" | "Time left"));
        row.facts.insert(0, ["Status".into(), held.into()]);
    }
}

fn sync_downloads(
    rows: &mut Rows,
    jobs: &BTreeMap<u64, DownloadJob>,
    active: &BTreeMap<u64, Active>,
    queue: &schedule::Queue,
) -> bool {
    let mut changed = false;
    let mut running = HashMap::<&str, u64>::new();
    for (&id, job) in jobs.iter().filter(|(_, job)| !job.saved.contains_key(&job.key)) {
        running.entry(&job.key).or_insert(id);
    }
    let partly: Vec<_> = jobs.iter().filter(|(_, job)| !job.saved.is_empty()).collect();
    // Finished downloads that move to another folder.
    let moves = active.iter().filter_map(|(&id, a)| Some((a.moving.as_ref()?.saved.as_deref()?, id)));
    let moves: HashMap<&Path, u64> = moves.collect();
    for (_, row) in rows.arcs_mut() {
        let Some(hit) = &row.file else { continue };
        let index = !active.is_empty() && row.kind == Kind::Index;
        if jobs.is_empty() && moves.is_empty() && !index && row.job.is_none() {
            continue;
        }
        if row.kind == Kind::Index {
            let job = active.iter().find(|(_, a)| a.index_id.as_ref() == Some(&row.copy));
            if job.is_none() && row.job.is_none() {
                continue;
            }
            let mut next = (**row).clone();
            next.actions.retain(|a| !matches!(a, Action::Pause | Action::Resume | Action::FollowRow));
            next.held = None;
            next.job = job.map(|(&id, _)| id);
            if let Some((&id, active)) = job {
                next.cells[PROGRESS] = active.progress();
                next.follow(active.row(id, false));
                controls(&mut next, queue, false);
            } else {
                next.cells[PROGRESS].clear();
                next.facts.clear();
                if next.page.is_none() {
                    next.actions.insert(0, Action::FollowRow);
                }
            }
            if !row.same(&next) {
                *row = Arc::new(next);
                changed = true;
            }
            continue;
        }
        let key = hit.file.download_key(&hit.index_id);
        let moving = || row.saved.as_deref().and_then(|path| moves.get(path));
        let job = running.get(key.as_str()).or_else(moving).copied();
        let before = partly.iter().take_while(|(id, _)| job.is_none_or(|job| **id < job));
        let saved = before.filter_map(|(_, job)| job.saved.get(&key)).last().or(row.saved.as_ref()).cloned();
        if job.is_some() || row.job != job || row.saved != saved {
            let progress = job.and_then(|id| active.get(&id)).map(Active::progress).unwrap_or_default();
            let mut next = (**row).clone();
            next.set_download(job, saved, &progress);
            if let Some((id, active)) = job.and_then(|id| Some((id, active.get(&id)?))) {
                next.follow(active.row(id, true));
                if active.moving.is_some() {
                    next.actions.iter_mut().filter(|a| **a == Action::Cancel).for_each(|a| *a = Action::CancelMove);
                }
                controls(&mut next, queue, true);
            }
            if !row.same(&next) {
                *row = Arc::new(next);
                changed = true;
            }
        }
    }
    changed
}

/// Show a form until its values pass the check or the user cancels. Typed values stay.
fn ask<T>(
    ui: &dyn Ui,
    title: &str,
    hint: &str,
    fields: &[Field],
    ok: &str,
    mut check: impl FnMut(&[String]) -> Result<T, String>,
) -> Option<T> {
    let mut typed = Zeroizing::new(vec![]);
    loop {
        let shown = with_values(fields, &typed);
        let values = Zeroizing::new(ui.form(title, hint, &shown, ok)?);
        match check(&values) {
            Ok(result) => return Some(result),
            Err(e) => ui.alert(title, &e),
        }
        drop(shown);
        typed = values;
    }
}

fn read_metadata(typed: &str, old: &Metadata, config: &nova_core::protocol::Config) -> Result<Metadata, String> {
    let rows = metadata::decode(typed);
    let mut fields = metadata::fields(&rows, old)?;
    for row in rows.iter().filter(|r| r.kind == metadata::REFERENCE && !r.value.trim().is_empty()) {
        let key = row.name.trim();
        if nova_core::semantic::is_property(key) {
            fields.insert(key.into(), serde_json::json!({"@id": row.value.trim()}));
        } else if config.schema.get(key) != Some(&nova_core::query::FieldType::Reference) {
            return Err(format!("Set {key} to Reference in Index details → Metadata first."));
        }
    }
    config.check_fields(&fields)?;
    Ok(fields)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LinkMode {
    Show,
    Download,
}

/// Keep an explicit version pinned across navigation and the signer approval prompt.
#[derive(Clone)]
pub struct LinkedEntry {
    mode: LinkMode,
    id: u64,
    version: Option<String>,
}

/// What to follow.
enum Target {
    /// An index ID, invite, or explicit version, whether to follow it lightly, and the file or folder to show then.
    Text(String, bool, Option<LinkedEntry>),
    /// An index listed in another one.
    Listed(Box<Hit>),
}

pub enum Outcome {
    Settings(Box<settings::Settings>, Option<String>),
    Message(String),
    Preview(Arc<preview::Session>),
    /// Show a page, and one file or folder in it.
    Go(Page, Option<LinkedEntry>, String),
    /// Queue a standalone torrent once its metadata has been verified.
    Torrent(Box<Hit>),
    FirstPublish {
        index_id: String,
        private: bool,
    },
}

/// How much of a list to read.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Want {
    /// The first rows, to show at once.
    First,
    /// All of it, holding the rows around this place.
    Whole(usize),
    /// The rest of the list on the screen.
    Rest,
}

type Read = (u64, Location, Option<Arc<Catalog>>, Want, ProgressOrder);

fn reader(node: Arc<Nova>, bus: Bus, latest: Arc<AtomicU64>, local: bool) -> mpsc::Sender<Read> {
    let (tx, rx) = mpsc::channel::<Read>();
    std::thread::spawn(move || {
        if local {
            if let Err(e) = node.rebuild_search_dbs() {
                eprintln!("Database repair: {e}");
            }
            let node = node.clone();
            std::thread::spawn(move || {
                if let Err(e) = node.complete_history() {
                    eprintln!("Transfer history: {e}");
                }
            });
        }
        while let Ok(request) = rx.recv() {
            let (generation, loc, cache, want, live) = rx.try_iter().last().unwrap_or(request);
            let stop = || latest.load(Ordering::Acquire) != generation;
            if want == Want::Rest {
                let Some(catalog) = cache else { continue };
                match Screen::list(&node, &loc, &catalog, 0, &stop, &live) {
                    Ok(Some(list)) => bus.send(Event::Whole(generation, Ok(list))),
                    Ok(None) => (),
                    Err(e) => bus.send(Event::Whole(generation, Err(e))),
                }
                continue;
            }
            let mut want = want;
            // One pass finds the first and the last matches, unless they are in order already.
            let one_pass = match loc.remote {
                None | Some(SearchMode::Local) => !nova_core::starts_at_once(&loc.query),
                Some(SearchMode::Verify) => true,
                Some(SearchMode::Distributed) => false,
            };
            if want == Want::First && (one_pass || loc.sort.is_some()) {
                want = Want::Whole(0);
            }
            let result = match want {
                Want::Whole(at) => Screen::load_whole(&node, loc, cache, at, &stop, &live).transpose(),
                _ => Some(Screen::load(&node, loc, cache)),
            };
            let Some(result) = result.map(|r| r.map(Box::new)) else { continue };
            bus.send(Event::Loaded(generation, result));
        }
    });
    tx
}

const NOT_HERE: &str = "The linked file is not in this index";

pub struct Controller {
    watcher: mpsc::SyncSender<()>,
    changed: Option<bool>,
    node: Arc<Nova>,
    bus: Bus,
    reads: mpsc::Sender<Read>,
    peer_reads: mpsc::Sender<Read>,
    navigation: navigation::Navigation,
    generation: u64,
    reading: bool,
    order_dirty: bool,
    /// The generation, for the threads that read lists.
    latest: Arc<AtomicU64>,
    /// The selected row, and whether it still has to be read.
    selected: Option<usize>,
    waiting: bool,
    target: Location,
    current: Option<Box<Screen>>,
    detail: Option<Shared>,
    /// Recently viewed folders, including file lists still being read.
    folders: VecDeque<Shared>,
    next_detail: u64,
    reading_activity: Option<u64>,
    peer_scope: Option<(u64, Arc<nova_core::PeerScope>)>,
    relationships: mpsc::Sender<(u64, Hit)>,
    next_job: u64,
    active: BTreeMap<u64, Active>,
    downloads: BTreeMap<u64, DownloadJob>,
    queue: schedule::Queue,
    moves: moves::Moves,
    status: String,
    offline: Option<String>,
    /// Settings are being read, changed or saved.
    configuring: Option<u64>,
    /// The keyboard goes to the page's form once it shows.
    typing: bool,
    /// The last form that was sent, and its job.
    submitted: Option<(u64, Zeroizing<Vec<String>>)>,
    /// A link that came before the first page.
    link: Option<(String, LinkMode)>,
    /// The page and entry that a link leads to, until its row is there.
    sought: Option<(Page, LinkedEntry)>,
    shields: Shields,
    shield_reads: u64,
    /// The indexes that a preservation pass was working on.
    passes: BTreeMap<String, u8>,
    /// How many passes had ended when the shields were last read.
    ended: u64,
    /// The last field, as fields are dropped in order.
    #[cfg(test)]
    threads: tests::Threads,
}

/// A profile that is ready to show. Reading one can wait for the system keystore to be unlocked.
pub struct Opened {
    node: Nova,
    unreadable: bool,
    offline: Option<String>,
}

impl Opened {
    pub fn read(bus: &Bus, profile: PathBuf) -> Result<Self, String> {
        let mut node = Nova::open(profile)?;
        // Without a keystore, Settings says how keys are stored.
        let _ = node.use_keystore();
        let unreadable = node.unreadable_keys() > 0;
        let updates = bus.clone();
        let offline = node
            .connect(move |u| updates.send(Event::Updated(format!("Synced {} to version {}", u.name, u.seq))))
            .err();
        node.keep_seeding();
        Ok(Self { node, unreadable, offline })
    }
}

impl Controller {
    #[cfg(windows)]
    pub fn start(bus: Bus, profile: PathBuf) -> Result<Self, String> {
        Opened::read(&bus, profile).map(|opened| Self::new(bus, opened))
    }

    pub fn new(bus: Bus, Opened { node, unreadable, offline }: Opened) -> Self {
        let node = Arc::new(node);
        let latest = Arc::<AtomicU64>::default();
        let relationships = metadata::reader(node.clone(), bus.clone());
        let mut this = Self {
            watcher: watch::start(node.directory().into(), bus.clone()),
            changed: None,
            reads: reader(node.clone(), bus.clone(), latest.clone(), true),
            peer_reads: reader(node.clone(), bus.clone(), latest.clone(), false),
            navigation: navigation::Navigation::new(node.clone(), bus.clone()),
            node,
            bus,
            generation: 0,
            reading: false,
            order_dirty: false,
            latest,
            selected: None,
            waiting: false,
            target: Location::default(),
            current: None,
            detail: None,
            folders: VecDeque::new(),
            next_detail: 0,
            reading_activity: None,
            peer_scope: None,
            relationships,
            next_job: 0,
            active: BTreeMap::new(),
            downloads: BTreeMap::new(),
            queue: Default::default(),
            moves: Default::default(),
            status: if unreadable { "Some keys cannot be read · open Settings > Keys" } else { "Ready" }.into(),
            offline,
            configuring: None,
            typing: false,
            submitted: None,
            link: None,
            sought: None,
            shields: Shields::new(),
            shield_reads: 0,
            passes: BTreeMap::new(),
            ended: 0,
            #[cfg(test)]
            threads: Default::default(),
        };
        this.go_on();
        this.refresh(true);
        this.read_shields();
        this
    }

    fn apply_changes(&mut self) {
        if self.reading || self.target.page.has_form() || self.current.as_ref().is_some_and(|s| s.more && !s.rows.open)
        {
            return;
        }
        if let Some(full) = self.changed.take() {
            if full {
                self.read_shields();
            }
            self.refresh(full);
        }
    }
    fn refresh(&mut self, full: bool) {
        self.generation += 1;
        self.reading = true;
        self.order_dirty = false;
        self.latest.store(self.generation, Ordering::Release);
        let cache = if full { None } else { self.navigation.catalog.clone() };
        // A list that is on the screen stays until all of the new one is there, so it keeps its place.
        let shown = self.current.as_ref().filter(|s| s.location.same_list(&self.target) && s.searchable() && !s.more);
        // Peers were only asked for the best matches, unless the list was scrolled to its end.
        let shown = shown.filter(|s| s.location.remote != Some(SearchMode::Distributed) || s.rows.len() > RANKED);
        let want = shown.map_or(Want::First, |s| {
            Want::Whole(if s.location.sort == self.target.sort { s.rows.middle() } else { 0 })
        });
        self.read(cache, want);
    }

    fn read(&self, cache: Option<Arc<Catalog>>, want: Want) {
        let reads = if self.target.remote.is_some() { &self.peer_reads } else { &self.reads };
        let mut live = ProgressOrder::default();
        if self.target.page != Page::Peers
            && self.target.page != Page::Transfers
            && self.target.sort.is_some_and(|s| s.column == PROGRESS)
        {
            for (&id, active) in &self.active {
                let value = active.progress_value().unwrap_or_default();
                if let Some(index) = &active.index_id {
                    live.indexes.entry(index.clone()).or_insert(value);
                }
                if let Some(hit) = active.moving.as_ref().and_then(|row| row.entry.as_ref()) {
                    live.files.insert(hit.file.download_key(&hit.index_id), value);
                }
                if let Some(job) = self.downloads.get(&id) {
                    for saved in job.saved.keys() {
                        live.files.entry(saved.clone()).or_insert(Percent::FULL);
                    }
                    live.files.entry(job.key.clone()).or_insert(value);
                }
            }
        }
        let _ = reads.send((self.generation, self.target.clone(), cache, want, live));
    }

    /// Read what follows the first rows of a list.
    fn read_rest(&mut self) {
        if let Some(screen) = self.current.as_ref().filter(|s| s.more && s.location == self.target) {
            self.read(Some(screen.catalog.clone()), Want::Rest);
        }
    }

    fn present(&mut self, ui: &dyn Ui, mut screen: Box<Screen>) {
        self.navigation.accept(&mut screen);
        if screen.location.page == Page::Transfers {
            screen.buttons = vec![self.queue.all_action(), Action::Clear];
            if !self.active.is_empty() || screen.rows.is_empty() {
                self.arrange(&mut screen);
            }
            // The two preservation columns disappear when the last preservation job ends.
            screen.location.sort = screen.location.sort.filter(|s| s.column < screen.columns.len());
        } else if screen.searchable() {
            sync_downloads(&mut screen.rows, &self.downloads, &self.active, &self.queue);
        }
        self.target = screen.location.clone();
        if self.current.as_ref().is_some_and(|s| !s.location.same_list(&screen.location))
            && self.detail.take().is_some()
        {
            ui.detail(None);
        }
        if self.current.is_none() && self.queue.all_action() == Action::ResumeAll {
            ui.transfers_paused(true);
        }
        if self.current.as_ref().is_none_or(|s| !Arc::ptr_eq(&s.catalog, &screen.catalog) || !s.same_view(&screen)) {
            ui.draw(&screen);
        }
        if screen.location.page.has_form() && std::mem::take(&mut self.typing) {
            ui.focus_form();
        }
        if let Some(previous) = self.current.replace(screen) {
            self.navigation.remember(previous, &self.target);
        }
        if self.current.as_ref().is_some_and(|s| s.more && !s.rows.open) {
            self.read_rest();
        }
    }

    fn whole(&mut self, ui: &dyn Ui, list: All) {
        let Some(screen) = self.current.as_mut().filter(|s| s.more && s.location == self.target) else { return };
        (screen.rows, screen.capped, screen.more) = (list.rows, list.capped, false);
        sync_downloads(&mut screen.rows, &self.downloads, &self.active, &self.queue);
        ui.draw(screen);
    }

    fn arrived(&mut self, ui: &dyn Ui, source: &Arc<Source>) {
        let Some(screen) = self.current.as_mut().filter(|s| s.rows.is_from(source)) else { return };
        if screen.rows.adopt(self.selected) {
            sync_downloads(&mut screen.rows, &self.downloads, &self.active, &self.queue);
            ui.rows(&screen.rows);
            if self.waiting {
                self.select(ui, self.selected);
            }
        }
    }

    fn arrange(&self, screen: &mut Screen) {
        screen.buttons = vec![self.queue.all_action(), Action::Clear];
        let running = self.active.iter().rev().filter(|(_, a)| !a.via.is_empty());
        let running = running.map(|(&id, a)| {
            let download = self.downloads.contains_key(&id);
            let mut row = a.row(id, download);
            controls(&mut row, &self.queue, download);
            row
        });
        if let Err(e) = screen.arrange(&self.node, running.collect()) {
            eprintln!("Transfers: {e}");
        }
    }

    fn redraw_downloads(&mut self, ui: &dyn Ui) {
        if let Some(screen) = &mut self.current {
            if sync_downloads(&mut screen.rows, &self.downloads, &self.active, &self.queue) {
                ui.draw(screen);
            }
        }
    }

    /// Coalesce changes to live values so a fast download cannot continuously move rows.
    fn update_order(&mut self, ui: &dyn Ui) {
        if self.reading || !std::mem::take(&mut self.order_dirty) {
            return;
        }
        let Some(screen) = self.current.as_mut() else { return };
        let Some(sort) = screen.location.sort else { return };
        if screen.location.page == Page::Transfers {
            let mut screen = self.current.take().unwrap();
            self.arrange(&mut screen);
            ui.draw(&screen);
            self.current = Some(screen);
        } else if screen.searchable() && sort.column == PROGRESS {
            if screen.rows.is_long() {
                self.refresh(false);
            } else if screen.rows.order_progress(sort.descending) {
                ui.draw(screen);
            }
        }
    }

    fn mark_downloads(&mut self, ui: &dyn Ui) {
        if self.current.as_ref().is_some_and(|s| s.location.page == Page::Transfers) {
            let mut screen = self.current.take().unwrap();
            self.arrange(&mut screen);
            ui.draw(&screen);
            self.current = Some(screen);
        } else {
            self.redraw_downloads(ui);
        }
        if let Some(detail) = &self.detail {
            let mut guard = detail.borrow_mut();
            let detail = &mut *guard;
            if let (Files::Tree(tree), Some(hit)) = (&mut detail.files, &detail.hit) {
                sync_tree(tree, hit, detail.folder_path.as_deref(), &self.downloads, &self.queue);
                drop(guard);
                ui.detail_changed();
            }
        }
        self.follow_download(ui, None);
    }

    /// Show how the download of the selected row stands. With a job, only if the row belongs to it.
    fn follow_download(&self, ui: &dyn Ui, job: Option<u64>) {
        let row = self.current.as_ref().zip(self.selected).and_then(|(s, i)| s.rows.get(i));
        let Some((row, detail)) = row.zip(self.detail.as_ref()) else { return };
        let shown = detail.borrow().matches(row.file.as_ref().or(row.entry.as_ref()));
        if !shown || (job.is_some() && row.job != job) {
            return;
        }
        let (had, changed) = {
            let mut detail = detail.borrow_mut();
            (detail.download.is_some(), detail.follow(row))
        };
        if had != detail.borrow().download.is_some() {
            ui.detail_changed();
        } else if changed {
            ui.download_changed();
        }
    }

    fn select(&mut self, ui: &dyn Ui, row: Option<usize>) {
        self.selected = row;
        let found = self.current.as_ref().zip(row).map(|(s, i)| (i < s.rows.len(), s.rows.get(i)));
        // A row that is still being read is selected again once it arrives.
        self.waiting = matches!(found, Some((true, None)));
        if self.waiting {
            return;
        }
        let row = found.and_then(|(_, row)| row);
        let own = row.is_some_and(|r| r.actions.contains(&Action::Fields));
        let hit = row.and_then(|r| r.file.clone().or_else(|| r.entry.clone()));
        let add = self.current.as_ref().zip(hit.as_ref());
        let add = add.map(|(s, hit)| s.catalog.add_options(hit)).unwrap_or_default();
        let download = row.and_then(Row::download);
        if hit.is_none() && download.is_none() {
            if self.detail.take().is_some() {
                ui.detail(None);
            }
            return;
        }
        let details = if let Some(hit) = &hit {
            let index_id = self.current.as_ref().and_then(|s| s.catalog.index_id(&hit.index_id));
            Detail::entry_fields(hit, row.and_then(|r| r.unpublished.as_deref()), index_id)
        } else {
            row.map(|r| vec![metadata::Shown::field("Name", &r.cells[0])]).unwrap_or_default()
        };
        let transfers = self.current.as_ref().is_some_and(|s| s.location.page == Page::Transfers);
        let folder_path = row.filter(|r| transfers && r.folder_id.is_some()).and_then(|r| r.saved.clone());
        let same = |d: &Shared| {
            let d = d.borrow();
            d.folder_path == folder_path && d.matches(hit.as_ref())
        };
        if let Some(detail) = self.detail.as_ref().filter(|d| same(d)) {
            let mut detail = detail.borrow_mut();
            let refresh = detail
                .hit
                .as_ref()
                .zip(hit.as_ref())
                .is_some_and(|(a, b)| a.version != b.version || a.file.fields != b.file.fields);
            let metadata = if refresh {
                self.next_detail += 1;
                detail.id = self.next_detail;
                if let Some(h) = &hit {
                    let _ = self.relationships.send((detail.id, h.clone()));
                }
                hit.as_ref().map(|h| metadata::shown(&h.file)).unwrap_or_default()
            } else {
                detail.metadata.clone()
            };
            let name = hit.as_ref().map(|hit| hit.file.name.clone()).unwrap_or_default();
            let mut changed = detail.details != details
                || detail.hit.as_ref().is_some_and(|hit| hit.file.name != name)
                || detail.metadata != metadata
                || detail.transfers != transfers;
            if let Some(row) = row {
                changed |= detail.follow(row);
            }
            if let Some(tree) = detail.tree_mut() {
                tree.rename(&name);
            }
            (detail.hit, detail.details, detail.add, detail.metadata, detail.own) = (hit, details, add, metadata, own);
            detail.transfers = transfers;
            drop(detail);
            if changed {
                ui.detail_changed();
            }
            return;
        }
        self.next_detail += 1;
        let id = self.next_detail;
        let whole = hit.as_ref().filter(|hit| hit.file.is_folder());
        let folder = whole.is_some();
        let files = if let Some(i) = self.folders.iter().position(|d| whole.is_some() && same(d)) {
            // Reuse the prepared tree or pending read, but give actions a fresh selection ID.
            let previous = self.folders.remove(i).unwrap();
            let mut files = std::mem::replace(&mut previous.borrow_mut().files, Files::None);
            if let (Files::Tree(tree), Some(hit)) = (&mut files, whole) {
                tree.clear_filter();
                tree.rename(&hit.file.name);
                sync_tree(tree, hit, folder_path.as_deref(), &self.downloads, &self.queue);
            }
            files
        } else if let Some(hit) = whole {
            let (node, bus, hit) = (self.node.clone(), self.bus.clone(), hit.clone());
            let folder = folder_path.clone();
            std::thread::spawn(move || bus.send(Event::Listed(id, list_files(&node, &hit, folder.as_deref()))));
            Files::Loading(id)
        } else {
            Files::None
        };
        if let Some(h) = &hit {
            let _ = self.relationships.send((id, h.clone()));
        }
        let mut detail = Detail { add, own, transfers, folder_path, ..Detail::new(id, hit, details, files) };
        if let Some(row) = row {
            detail.follow(row);
        }
        let detail = Shared::new(detail.into());
        if folder {
            self.remember_folder(detail.clone());
        }
        ui.detail(Some(&detail));
        self.detail = Some(detail);
    }

    // Keep up to 100 recent folders, bounded by the size of one large file list.
    fn remember_folder(&mut self, detail: Shared) {
        self.folders.push_front(detail);
        self.folders.truncate(100);
        let (mut files, mut bytes) = (0u64, 0u64);
        for (i, folder) in self.folders.iter().enumerate() {
            let entry = folder.borrow();
            let Some(list) = entry.hit.as_ref().and_then(|hit| hit.file.files.as_ref()) else { continue };
            files = files.saturating_add(list.count);
            bytes = bytes.saturating_add(list.size);
            if i > 0 && (files > 250_000 || bytes > 64 * 1024 * 1024) {
                drop(entry);
                self.folders.truncate(i);
                break;
            }
        }
    }

    fn listed(&mut self, ui: &dyn Ui, id: u64, result: Result<Box<Tree>, String>) {
        let Some(i) = self.folders.iter().position(|d| matches!(d.borrow().files, Files::Loading(n) if n == id)) else {
            return;
        };
        let detail = self.folders[i].clone();
        let files = match result {
            Ok(mut tree) => {
                let d = detail.borrow();
                if let Some(hit) = &d.hit {
                    tree.rename(&hit.file.name);
                    sync_tree(&mut tree, hit, d.folder_path.as_deref(), &self.downloads, &self.queue);
                }
                Files::Tree(tree)
            }
            Err(error) => {
                self.folders.remove(i);
                Files::Failed(error)
            }
        };
        detail.borrow_mut().files = files;
        if self.detail.as_ref().is_some_and(|d| Rc::ptr_eq(d, &detail)) {
            if let Some(row) = self.current.as_ref().and_then(|s| s.rows.get(self.selected?)) {
                detail.borrow_mut().follow(row);
            }
            ui.detail(Some(&detail));
        }
    }

    fn node_action(&mut self, ui: &dyn Ui, id: u64, node: usize, action: Action) {
        let Some(detail) = self.detail.clone().filter(|d| d.borrow().id == id) else { return };
        let detail = detail.borrow();
        let (Some(tree), Some(hit)) = (detail.tree(), detail.hit.clone()) else { return };
        if action == Action::Preview && !tree.is_dir(node) {
            let path = tree.paths(node).pop();
            drop(detail);
            self.preview(hit, path);
            return;
        }
        let root = node == 0 && matches!(action, Action::Priority(_) | Action::Pause | Action::Resume);
        let reveal_destination = node == 0 && action == Action::Reveal && tree.local(node).is_none();
        if !hit.file.is_folder() || root || reveal_destination {
            drop(detail);
            self.action(ui, action, self.selected);
            return;
        }
        match action {
            Action::Pause | Action::Resume | Action::FilePriority(_) if !tree.is_dir(node) => {
                let path = tree.paths(node).pop().unwrap();
                let job = self
                    .downloads
                    .iter()
                    .find(|(_, j)| j.shown_in(&detail) && !j.saved.contains_key(&path) && j.covers(&path))
                    .map(|(&id, _)| id);
                drop(detail);
                if let Some(id) = job {
                    self.queue.edit(id, Some(&path), action);
                    self.keep(id);
                    self.mark_downloads(ui);
                } else if let Action::FilePriority(p) = action {
                    if let Some(d) = &self.detail {
                        d.borrow_mut().tree_mut().unwrap().set_priority(node, p);
                        ui.detail_changed();
                    }
                }
            }
            Action::Reveal => {
                let Some(path) = tree.local(node) else { return };
                let (folder, bus) = (tree.is_dir(node), self.bus.clone());
                std::thread::spawn(move || {
                    if let Err(error) = reveal(path, folder) {
                        bus.send(Event::RevealFailed(error));
                    }
                });
            }
            Action::Cancel => {
                let Some(path) = tree.active(node) else { return };
                let jobs = self.downloads.iter().filter(|(_, job)| job.shown_in(&detail) && job.covers(path));
                self.cancel(jobs.map(|(&id, _)| id).collect());
            }
            Action::Download | Action::DownloadTo(_) => {
                if tree.active(node).is_some() {
                    return;
                }
                let only = tree.paths(node);
                drop(detail);
                self.download_to(ui, action, hit, only);
            }
            Action::AddTo(own) => {
                let path = tree.paths(node).pop();
                let text = if path.is_some() {
                    let amount =
                        if tree.is_dir(node) { format!("Folder  ·  {}", tree.size(node)) } else { tree.size(node) };
                    format!("{}\n{amount}\nFrom “{}” in “{}”\n", tree.name(node), hit.file.name, hit.index_name)
                } else {
                    history::entry(&hit.file, &hit.index_name)
                };
                drop(detail);
                self.add_to(ui, own, &text, move |n, id| n.add_entry(id, &hit, path.as_deref()));
            }
            _ => (),
        }
    }

    /// Show what is added to one of your indexes, then run `add`. It returns whether this device holds the contents.
    fn add_to(
        &mut self,
        ui: &dyn Ui,
        own: u64,
        text: &str,
        add: impl FnOnce(&Nova, &str) -> Result<bool, String> + Send + 'static,
    ) {
        let id = format!("{own:016x}");
        let Some(name) = self.current.as_ref().and_then(|s| s.catalog.own(&id)).map(|i| i.name.clone()) else { return };
        let hint = format!("Add this to “{name}”? Readers see it once you publish.");
        if ui.form("Add to index", &hint, &[Field::Read(text)], "Add").is_none() {
            return;
        }
        self.job("Adding to index", move |n, _| {
            let hint = if add(n, &id)? { "" } else { " · Download it too, so that readers can get it from you" };
            Ok(Outcome::Message(format!("Added to “{name}”{hint}")))
        });
    }

    fn cancel(&mut self, jobs: Vec<u64>) {
        for id in jobs.into_iter().filter(|&id| !self.moves.holds(id)).collect::<Vec<_>>() {
            let Some(job) = self.downloads.get(&id) else { continue };
            job.cancel.cancel();
            self.queue.remove(id);
            if let Some(active) = self.active.get_mut(&id) {
                active.status = "Cancelling…".into();
            }
        }
    }

    fn download_to(&mut self, ui: &dyn Ui, action: Action, hit: Hit, only: Vec<String>) {
        let destination = if let Action::DownloadTo(i) = action {
            let locations = self.current.as_ref().map(|s| &s.catalog.other_locations);
            let Some(location) = locations.and_then(|l| l.get(i)) else { return };
            Some(location.path.clone())
        } else {
            None
        };
        self.download(ui, hit, only, destination);
    }

    fn go(&mut self, ui: &dyn Ui, page: Page) {
        self.typing = page.has_form();
        self.show(ui, page);
    }

    fn show(&mut self, ui: &dyn Ui, page: Page) {
        if let Some(screen) = self.navigation.take(&self.node, &page) {
            self.present(ui, screen);
        } else {
            self.target = Location { page, ..Default::default() };
        }
        self.refresh(true);
    }

    /// An existing subscription can be newer than the version being opened.
    /// Never ask the follow code to replace it with an older head.
    fn link_target(&self, text: &str, mode: LinkMode) -> Result<Option<(String, Option<LinkedEntry>)>, String> {
        if let Some((version, id)) = nova_core::parse_version_url(text) {
            let index = self.node.version_index(&version)?.unwrap_or_else(|| version.clone());
            return Ok(Some((index, Some(LinkedEntry { id, version: Some(version), mode: LinkMode::Show }))));
        }
        Ok(nova_core::parse_url(text)
            .map(|(root, entry)| (root, entry.map(|id| LinkedEntry { id, version: None, mode }))))
    }

    fn prompt_link(&mut self, ui: &dyn Ui) {
        let hint = "File and folder links start a download. Index links open the index.";
        let Some(values) = ui.form("Open link", hint, &[Field::Text("Magnet or Nova link", "")], "Open") else {
            return;
        };
        let text = values[0].trim();
        // The shell also accepts local torrent paths. This dialog accepts only links.
        if !(crate::system::is_magnet(text) || text.starts_with("nova:")) {
            return ui.alert("Open link", "Enter a magnet: or nova: link.");
        }
        let Some(url) = crate::system::opened(text) else {
            return ui.alert("Open link", "This link is too long.");
        };
        self.open(ui, url, LinkMode::Download);
    }

    /// Go where a Nova URL leads, or start a torrent download.
    fn open(&mut self, ui: &dyn Ui, url: String, mode: LinkMode) {
        let Some(screen) = &self.current else {
            self.link = Some((url, mode));
            return;
        };
        if crate::system::is_torrent(&url) {
            return self.open_torrent(ui, &url);
        }
        let (id, entry) = match self.link_target(&url, mode) {
            Ok(Some(target)) => target,
            Ok(None) => return ui.alert("Open link", "This link is incomplete, or not one to an index or file."),
            Err(e) => return ui.alert("Open link", &e),
        };
        if let Some(page) = screen.catalog.page(&id) {
            return self.reveal(ui, page, entry);
        }
        self.fetch(Target::Text(id, false, entry));
    }

    fn reveal(&mut self, ui: &dyn Ui, page: Page, entry: Option<LinkedEntry>) {
        self.status = "Ready".into();
        self.sought = entry.map(|entry| (page.clone(), entry));
        self.go(ui, page);
    }

    /// Live links select the current row. Historical records are read separately
    /// so they can never be mistaken for editable or downloadable current rows.
    // Only use a fresh list. A cached page may still contain a removed entry.
    fn find(&mut self, ui: &dyn Ui) {
        let Some((page @ Page::Index(id), entry)) = &self.sought else { return };
        let screen = self.current.as_ref().filter(|s| s.location.page == *page && s.location.is_whole());
        if entry.version.is_none() {
            let key = RowKey::Entry(id.clone(), entry.id as i64);
            if let Some(row) = screen.and_then(|s| s.rows.position(&key)) {
                ui.pick(row);
                let download = entry.mode == LinkMode::Download;
                self.sought = None;
                if download {
                    self.download_link(ui, row, key);
                }
                return;
            }
            if screen.is_some_and(|s| s.more) {
                return;
            }
        }
        if screen.is_some() {
            self.status = "Looking up the published entry…".into();
            let (generation, node, bus) = (self.generation, self.node.clone(), self.bus.clone());
            let (id, entry) = (id.clone(), entry.clone());
            std::thread::spawn(move || {
                let result = node.resolve_entry(&id, entry.id, entry.version.as_deref()).map(|r| r.map(Box::new));
                bus.send(Event::Resolved(generation, entry.version.is_some(), result));
            });
        }
        self.sought = None;
    }

    /// The linked row can be far outside the loaded part of a large index.
    fn download_link(&mut self, ui: &dyn Ui, at: usize, expected: RowKey) {
        let Some(screen) = &self.current else { return };
        let row = if let Some(row) = screen.rows.arc(at) {
            row.clone()
        } else {
            let rows = screen.rows.clone();
            match keys::wait(ui, move || rows.selected_rows(&[at]).map(|mut rows| rows.pop())) {
                Ok(Some(row)) => row,
                Ok(None) => return ui.alert("Open link", NOT_HERE),
                Err(e) => return ui.alert("Open link", &e),
            }
        };
        if row.key() != expected {
            return ui.alert("Open link", NOT_HERE);
        }
        let Some(hit) = &row.file else { return };
        let key = hit.file.download_key(&hit.index_id);
        if self.downloads.values().any(|job| job.key == key) {
            self.status = "Already queued".into();
        } else if row.saved.is_some() {
            self.status = "Already downloaded".into();
        } else if row.actions.contains(&Action::Download) {
            self.status = format!("Queued {}", hit.file.name);
            self.download(ui, hit.clone(), vec![], None);
        } else {
            self.status = "This entry is not available for download".into();
        }
    }

    fn show_record(&mut self, ui: &dyn Ui, record: &nova_core::ResolvedEntry) {
        let (title, notice) = match record.removed_in {
            Some(n) => {
                ("Removed entry", format!("Removed in version {n}  ·  Last published in version {}", record.seq))
            }
            None => ("Published entry", format!("Version {}  ·  Published metadata", record.seq)),
        };
        self.status = notice.clone();
        let mut details = history::entry(&record.file, &record.index_name);
        if let Some(hash) = &record.file.root {
            details.push_str(&format!("\n\nBLAKE3\n{hash}"));
        }
        let link = record.version_url();
        details.push_str(&format!(
            "\n\nPermanent URL\n{}\n\nVersion URL\n{link}",
            nova_core::url(&record.index_id, Some(record.file.id))
        ));
        if ui.form(title, &notice, &[Field::Read(&details)], Action::CopyVersionUrl.label()).is_some() {
            self.copy(ui, &link);
        }
    }

    fn job(
        &mut self,
        name: &str,
        run: impl FnOnce(&Nova, &mut (dyn FnMut(Progress) + Send)) -> Result<Outcome, String> + Send + 'static,
    ) {
        self.start_job(name, "", move |_, node, report| run(node, &mut |p| report(p, None)));
    }

    fn start_job(
        &mut self,
        name: &str,
        via: &str,
        run: impl FnOnce(u64, &Nova, &mut (dyn FnMut(Progress, Option<Kept>) + Send)) -> Result<Outcome, String>
            + Send
            + 'static,
    ) -> u64 {
        self.start_scheduled(name, via, Default::default(), run)
    }

    fn start_scheduled(
        &mut self,
        name: &str,
        via: &str,
        saved: schedule::Saved,
        run: impl FnOnce(u64, &Nova, &mut (dyn FnMut(Progress, Option<Kept>) + Send)) -> Result<Outcome, String>
            + Send
            + 'static,
    ) -> u64 {
        self.next_job += 1;
        let id = self.next_job;
        let checkpoint = matches!(via, "Index" | "Preservation");
        let transfer = !via.is_empty();
        if transfer {
            self.queue.register(id, !checkpoint, saved);
        }
        self.active.insert(
            id,
            Active {
                name: name.into(),
                status: "Working…".into(),
                via: via.into(),
                percent: (!matches!(via, "" | "Preservation")).then_some(Percent::default()),
                kind: if matches!(via, "Index" | "Preservation") { Kind::Index } else { Kind::File },
                ..Default::default()
            },
        );
        if !via.is_empty() && self.target.page == Page::Transfers {
            self.refresh(false);
        }
        self.work(id, transfer, checkpoint, run);
        id
    }

    /// Run a job that is in `active`, and in the queue if it waits for its turn there.
    fn work(
        &self,
        id: u64,
        transfer: bool,
        checkpoint: bool,
        run: impl FnOnce(u64, &Nova, &mut (dyn FnMut(Progress, Option<Kept>) + Send)) -> Result<Outcome, String>
            + Send
            + 'static,
    ) {
        let (node, bus, queue) = (self.node.clone(), self.bus.clone(), self.queue.clone());
        std::thread::spawn(move || {
            if transfer {
                queue.wait(id);
            }
            let mut last: Option<(Instant, bool)> = None;
            let mut pace = Pace::default();
            // Coalesce progress updates to keep the UI responsive.
            let latest = Arc::new(Mutex::new(None));
            let mut report = |p: Progress, preservation: Option<Kept>| {
                if checkpoint {
                    queue.wait(id);
                }
                // Never coalesce the first received byte away behind a zero-byte report.
                let started = p.done > 0;
                if p.blocks.is_none()
                    && last.is_some_and(|(t, was_started)| {
                        (was_started || !started) && t.elapsed() < Duration::from_millis(200)
                    })
                    && p.done != p.total
                {
                    return;
                }
                last = Some((Instant::now(), started));
                // Several files of a folder can arrive at once.
                let pace = pace.at(p.via, p.folder.as_ref().map_or(p.done, |f| f.done));
                let mut speed = String::new();
                let share = Percent::of(p.done, p.total);
                let file = if p.count > 1 { format!("File {} of {}  ", p.position, p.count) } else { String::new() };
                let (status, note, percent) = match p.via {
                    // The preservation total is a storage allocation, not the size of the index.
                    "Preservation" => (
                        "Transferring".into(),
                        downloaded(p.via, p.done, p.total),
                        preservation.as_ref().map(|k| Percent::whole(k.percent)),
                    ),
                    "Index" => ("Transferring".into(), downloaded(p.via, p.done, p.total), Some(share)),
                    nova_core::WAITING => (p.via.into(), String::new(), Some(share)),
                    MOVING => {
                        speed = format!("{}/s", size(pace));
                        (MOVING.into(), share.to_string(), Some(share))
                    }
                    _ => {
                        speed = format!("{}/s", size(pace));
                        ("Downloading".into(), format!("{file}{share}"), Some(share))
                    }
                };
                let kind = match p.via {
                    "Preservation" | "Index" => Kind::Index,
                    _ if p.folder.is_some() => Kind::Folder,
                    _ => Kind::File,
                };
                let chart = p.blocks.map(Arc::new);
                let remaining = p
                    .folder
                    .as_ref()
                    .map_or_else(|| p.total.saturating_sub(p.done), |f| f.total.saturating_sub(f.done));
                let eta = (pace > 0 && !speed.is_empty()).then(|| remaining.div_ceil(pace));
                let folder = p.folder;
                let active = Active {
                    name: p.name,
                    index_id: None,
                    speed,
                    rate: pace,
                    amount: p.done,
                    eta,
                    preservation: preservation.map(|k| (k.metadata, k.chunks)),
                    status,
                    via: if p.via == nova_core::WAITING { "Nova" } else { p.via }.into(),
                    note,
                    total: Some(p.total),
                    percent,
                    kind,
                    folder,
                    chart,
                    entry: None,
                    moving: None,
                };
                if latest.lock().unwrap().replace(active).is_none() {
                    bus.send(Event::Progress(id, latest.clone()));
                }
            };
            bus.send(Event::Finished(id, run(id, &node, &mut report)));
        });
    }

    fn submit(&mut self, ui: &dyn Ui, page: Page, v: Zeroizing<Vec<String>>) {
        // A second press while the first is at work.
        if self.submitted.as_ref().is_some_and(|(id, values)| self.active.contains_key(id) && *values == v) {
            return;
        }
        let job = match page {
            Page::Create => {
                let Some([name, encoded]) = v.first_chunk::<2>() else {
                    return ui.alert("Create index", "Missing key table.");
                };
                if let Err(e) = self.node.check_index_name(name) {
                    return ui.alert("Create index", &e);
                }
                let Ok(draft) = serde_json::from_str::<create::Draft>(encoded) else {
                    return ui.alert("Create index", "Could not read the key table.");
                };
                let (keys, policy) = match draft.resolve(&self.node) {
                    Ok(keys) => keys,
                    Err(e) => return ui.alert("Create index", &e),
                };
                let name = v[0].clone();
                self.start_job("Creating index", "", move |_, n, _| {
                    Ok(Outcome::Go(
                        Page::Index(n.create_index_with_policy(&name, &keys, policy)?.id),
                        None,
                        "Index created".into(),
                    ))
                })
            }
            Page::Follow => {
                let (text, light) = (v[0].trim(), v[1] == "true");
                let (id, entry) = match self.link_target(text, LinkMode::Show) {
                    Ok(target) => target.unwrap_or_else(|| (text.into(), None)),
                    Err(e) => {
                        self.status = format!("Could not follow index · {e}");
                        return;
                    }
                };
                let known = self.current.as_ref().and_then(|s| s.catalog.page(&id));
                match known {
                    // A followed index keeps itself up to date.
                    Some(page) if !light || entry.as_ref().is_some_and(|e| e.version.is_some()) => {
                        self.reveal(ui, page, entry);
                        self.status = "This index is already in your library".into();
                        return;
                    }
                    None => {
                        if let Err(e) = self.node.check_invite(&id) {
                            self.status = format!("Could not follow index · {e}");
                            return;
                        }
                    }
                    _ => (),
                }
                self.fetch(Target::Text(id, light, entry))
            }
            _ => return,
        };
        self.submitted = Some((job, v));
    }

    fn fetch(&mut self, target: Target) -> u64 {
        let root = match &target {
            Target::Listed(hit) => hit.file.index().map(|i| i.index_id),
            Target::Text(id, ..) => self.current.as_ref().and_then(|s| s.catalog.index_id(id)).map(str::to_owned),
        };
        let job = self.start_job("Following index", "Index", move |_, node, report| {
            // Never display invites in status messages.
            let label = match &target {
                Target::Text(id, ..) if id.len() == 64 => format!("Index {}", short(id)),
                Target::Text(..) => "Index".into(),
                Target::Listed(hit) => hit.file.name.clone(),
            };
            let mut last = None;
            let progress = |done, total| {
                if done != total && last.is_some_and(|time: Instant| time.elapsed() < Duration::from_millis(200)) {
                    return;
                }
                last = Some(Instant::now());
                report(
                    Progress {
                        name: label.clone(),
                        via: "Index",
                        done,
                        total,
                        position: 1,
                        count: 1,
                        folder: None,
                        blocks: None,
                    },
                    None,
                )
            };
            let (result, entry) = match target {
                Target::Text(id, light, entry) => (node.follow_index(&id, light, progress), entry),
                Target::Listed(hit) => (node.follow_listed_index(&hit, progress), None),
            };
            Ok(match result {
                Ok(index) => Outcome::Go(Page::Index(index.index_id), entry, format!("Following {}", index.name)),
                Err(error) => Outcome::Message(format!("Could not follow index · {error}")),
            })
        });
        self.active.get_mut(&job).unwrap().index_id = root;
        job
    }

    fn status(&self, ui: &dyn Ui) {
        let network = NetworkStatus::from_peers(&self.node.peers());
        let text = if let Some((&id, active)) = self.active.iter().rfind(|(&id, _)| !self.moves.is_waiting(id)) {
            if let Some(held) = self.queue.status(id, None).held {
                ui.status(&format!("{}  ·  {held}", active.name), network);
                return;
            }
            let extra = active
                .preservation
                .map_or_else(|| active.speed.clone(), |(metadata, chunks)| preservation::held_counts(metadata, chunks));
            format!("{}  ·  {}  {extra}  {}", active.name, active.status, active.note)
        } else if let Some(e) = &self.offline {
            format!("Offline  ·  {e}")
        } else {
            self.status.clone()
        };
        ui.status(&text, network);
    }

    pub fn handle(&mut self, event: Event, ui: &dyn Ui) {
        match event {
            Event::Quit => {
                let text = if self.is_moving() {
                    "Nova is moving files. If you quit now, those that have not arrived stay in their old folder."
                } else if self.active.keys().all(|id| self.downloads.contains_key(id)) {
                    "Downloads continue the next time you start Nova. Until then, this device shares no files."
                } else {
                    "Work is still in progress. Quitting will interrupt it and stop sharing files."
                };
                if self.active.is_empty() || ui.confirm("Quit Nova?", text, "Quit") {
                    self.downloads.keys().for_each(|&id| self.keep(id));
                    self.end_moves(ui);
                    ui.quit();
                }
                return;
            }
            Event::Go(page) => self.go(ui, page),
            Event::Sort(column) => {
                let Some(screen) = self.current.as_ref() else { return };
                let Some(header) = screen.columns.get(column) else { return };
                if screen.location.page != self.target.page || self.target.page.has_form() {
                    return;
                }
                // Use the requested order so repeated presses also work during a long read.
                self.target.cycle(header.slot);
                self.refresh(false);
            }
            Event::OpenLink => self.prompt_link(ui),
            Event::Open(url) => self.open(ui, url, LinkMode::Show),
            Event::CopyMetadata(id, export) => {
                let Some(hit) = self.detail.as_ref().and_then(|d| {
                    let d = d.borrow();
                    d.hit.clone().filter(|_| d.id == id)
                }) else {
                    return;
                };
                let node = self.node.clone();
                match keys::wait(ui, || export.jsonld(&node, &hit)) {
                    Ok(json) if ui.try_copy(&json) => self.status = "JSON-LD copied to clipboard".into(),
                    Ok(_) => (),
                    Err(error) => ui.alert("Copy metadata", &error),
                }
            }
            Event::Browse(page) => self.show(ui, page),
            Event::AddSigner(input, text) => {
                if self.target.page != Page::Create {
                    return;
                }
                let text = text.trim();
                match input {
                    create::Input::Generate => match keys::generate_named(ui, &self.node, text) {
                        Ok(Some(key)) => {
                            ui.add_signer(create::Key::signer(&key.name, &key.public_key));
                            self.status = format!("Signing key {} saved and added.", key.name);
                            self.refresh(true);
                        }
                        Ok(None) => (),
                        Err(e) => ui.alert("Generate signing key", &e),
                    },
                    create::Input::External => {
                        let public = text.to_ascii_lowercase();
                        if let Err(e) = nova_core::PublishingPolicy::single(public.clone()).normalize() {
                            return ui.alert("Add public key", &e);
                        }
                        ui.add_signer(create::Key::external(public));
                    }
                }
            }
            Event::Submit(page, values) => self.submit(ui, page, values),
            Event::Prepared(screen) => {
                self.navigation.remember(screen, &self.target);
                return;
            }
            Event::ItemActivity(id, scope, rows, peers) => {
                if self.reading_activity == Some(id) {
                    self.reading_activity = None;
                }
                if let Some(shared) = &self.detail {
                    let mut detail = shared.borrow_mut();
                    if detail.id != id {
                        return;
                    }
                    self.peer_scope = Some((id, scope));
                    if detail.torrent != rows || detail.peers != peers {
                        detail.peers = peers;
                        detail.torrent = rows;
                        drop(detail);
                        ui.download_changed();
                    }
                }
                return;
            }
            Event::External(rows) => {
                // Only bytes changed. Keep the current search, scroll position and selection.
                let Some(screen) = self.current.as_mut() else { return };
                for (i, row) in screen.rows.arcs_mut().filter(|(_, r)| r.external.is_some() && r.job.is_none()) {
                    let Some(hit) = row.file.as_ref().or(row.entry.as_ref()) else { continue };
                    let Some(live) = rows.iter().find(|r| r.observes(hit)) else { continue };
                    if row.file.is_some() {
                        Arc::make_mut(row).observe(live);
                    } else {
                        let mut next = live.clone();
                        next.actions.clone_from(&row.actions);
                        *row = Arc::new(next);
                    }
                    ui.transfer(i, row);
                    self.order_dirty |= self.target.sort.is_some();
                }
                self.follow_download(ui, None);
                return;
            }
            Event::Locations(id, saved) => {
                if let Some(detail) = self.detail.as_ref().filter(|d| d.borrow().id == id) {
                    let mut guard = detail.borrow_mut();
                    let d = &mut *guard;
                    if let (Files::Tree(tree), Some(hit)) = (&mut d.files, &d.hit) {
                        tree.locations(saved);
                        sync_tree(tree, hit, d.folder_path.as_deref(), &self.downloads, &self.queue);
                    }
                    drop(guard);
                    self.follow_download(ui, None);
                    ui.detail_changed();
                }
                return;
            }
            Event::ProfileChanged { catalog, history } => {
                self.changed = Some(self.changed.unwrap_or(false) || catalog);
                if history {
                    self.folders.retain(|d| self.detail.as_ref().is_some_and(|s| Rc::ptr_eq(s, d)));
                    if let Some(detail) = &self.detail {
                        let d = detail.borrow();
                        if let Some(hit) = d.hit.clone().filter(|h| {
                            h.file.is_folder()
                                && d.tree().is_some()
                                && !self.downloads.values().any(|job| job.shown_in(&d))
                        }) {
                            let (id, node, bus) = (d.id, self.node.clone(), self.bus.clone());
                            let folder = d.folder_path.clone();
                            std::thread::spawn(move || {
                                if let Ok(files) = node.folder_files(&hit) {
                                    bus.send(Event::Locations(id, locations(&node, &hit, &files, folder.as_deref())));
                                }
                            });
                        }
                    }
                }
                self.apply_changes();
                return;
            }
            Event::Tick => {
                let _ = self.watcher.try_send(());
                self.apply_changes();
                self.refresh_activity();
                self.watch_passes(ui);
                if self.target.page == Page::Peers && !self.reading {
                    self.refresh(false);
                } else {
                    self.update_order(ui);
                }
            }
            Event::SearchValue(query) => {
                if query.is_empty() {
                    return;
                }
                let page = match &self.target.page {
                    Page::Index(id) => Page::Index(id.clone()),
                    _ => Page::Library,
                };
                self.typing = false;
                ui.searched(&query);
                let changed = page != self.target.page;
                let sort = if changed { None } else { self.target.sort };
                self.target = Location { page, query, sort, ..Default::default() };
                self.refresh(changed);
            }
            Event::Search(query) => {
                if self.target.query == query || !matches!(self.target.page, Page::Library | Page::Index(_)) {
                    return;
                }
                self.target.remote = None;
                self.target.query = query;
                self.refresh(false);
            }
            Event::Run(action, selected) => self.action(ui, action, selected),
            Event::Select(row) => {
                self.select(ui, row);
                self.refresh_activity();
                return;
            }
            Event::Resolved(generation, pinned, result) => {
                if generation != self.generation {
                    return;
                }
                match result {
                    Ok(Some(record)) => self.show_record(ui, &record),
                    Ok(None) if pinned => self.status = "This entry is absent from the linked version".into(),
                    Ok(None) => self.status = NOT_HERE.into(),
                    Err(error) => {
                        self.status = "Could not read the linked entry".into();
                        ui.alert("Open link", &error);
                    }
                }
            }
            Event::Preserving => self.read_shields(),
            Event::Preserved(read, stored) => {
                // An earlier read can come in later.
                if read == self.shield_reads {
                    self.show_shields(ui, stored);
                }
                return;
            }
            Event::Relationships(id, related, fields) => {
                if let Some(d) = self.detail.as_ref().filter(|d| d.borrow().id == id) {
                    let mut d = d.borrow_mut();
                    if let Some(related) = related {
                        d.related = related;
                    }
                    d.metadata = fields;
                    drop(d);
                    ui.detail_changed();
                }
                return;
            }
            Event::Listed(id, result) => {
                self.listed(ui, id, result);
                self.refresh_activity();
                return;
            }
            Event::Node(id, node, action) => self.node_action(ui, id, node, action),
            Event::OnPage(Page::Transfers, action @ (Action::PauseAll | Action::ResumeAll)) => {
                self.action(ui, action, None);
            }
            Event::OnPage(Page::Index(id), Action::Manage) => self.index_details(ui, id),
            Event::OnPage(Page::Index(id), Action::CopyUrl) => {
                if let Some(root) = self.current.as_ref().and_then(|s| s.catalog.index_id(&id)) {
                    ui.copy(&nova_core::url(root, None));
                    self.status = "URL copied".into();
                }
            }
            Event::OnPage(Page::Index(id), Action::Preserve) => self.preserve(ui, id),
            Event::OnPage(Page::Index(id), Action::Unfollow) => {
                let name = self.current.as_ref().and_then(|s| Some(s.catalog.followed(&id)?.name.clone()));
                if name.is_some_and(|name| index::confirm_removal(ui, &name, false)) {
                    self.remove_index(id, false, vec![]);
                }
            }
            Event::OnPage(Page::Index(source), Action::AddTo(own)) => {
                let Some(cat) = self.current.as_ref().map(|s| s.catalog.clone()) else { return };
                let (name, about) = match (cat.own(&source), cat.followed(&source)) {
                    (Some(i), _) => {
                        let seq = i.published.as_ref().map_or(0, |p| p.seq);
                        (&i.name, format!("Version {seq}\nYour index"))
                    }
                    (_, Some(i)) => (&i.name, format!("Version {}\nFounding key {}", i.seq, i.signer)),
                    _ => return,
                };
                let text = format!("{name}\nIndex  ·  {about}\n");
                self.add_to(ui, own, &text, move |n, id| {
                    n.add_indexes(id, &[source], &Default::default()).map(|_| true)
                });
            }
            Event::OnPage(..) => (),
            Event::Rows(source) => {
                self.arrived(ui, &source);
                return;
            }
            Event::More => {
                self.read_rest();
                return;
            }
            Event::Whole(generation, result) => {
                if generation != self.generation {
                    return;
                }
                match result {
                    Ok(list) => {
                        self.whole(ui, list);
                        self.find(ui);
                    }
                    Err(e) => self.status = format!("Only the first items are listed · {e}"),
                }
            }
            Event::Loaded(generation, result) => {
                if generation != self.generation {
                    return;
                }
                self.reading = false;
                match result {
                    Ok(screen) => {
                        self.present(ui, screen);
                        self.find(ui);
                        if let Some((url, mode)) = self.link.take() {
                            self.open(ui, url, mode);
                        }
                    }
                    Err(e) => {
                        self.target = self.current.as_ref().map(|s| s.location.clone()).unwrap_or_default();
                        self.status = e.clone();
                        ui.alert("Could not load view", &e);
                    }
                }
            }
            Event::Schedule => self.mark_downloads(ui),
            Event::Saved(id, key, path) => {
                if let Some(job) = self.downloads.get_mut(&id) {
                    if job.folder.is_none() {
                        job.saved.insert(key, path);
                        self.redraw_downloads(ui);
                        return;
                    }
                    job.progress.remove(&key);
                    for detail in self.folders.iter().filter(|d| job.shown_in(&d.borrow())) {
                        if let Some(tree) = detail.borrow_mut().tree_mut() {
                            tree.save(&key, path.clone());
                        }
                        if self.detail.as_ref().is_some_and(|d| Rc::ptr_eq(d, detail)) {
                            ui.detail_changed();
                        }
                    }
                    job.saved.insert(key, path);
                }
            }
            Event::Progress(id, latest) => {
                let Some(mut active) = latest.lock().unwrap().take() else { return };
                let stopped = |job: &DownloadJob| job.cancel.is_cancelled() && !self.moves.holds(id);
                if self.moves.is_cancelled(id) || self.downloads.get(&id).is_some_and(stopped) {
                    return;
                }
                let Some(entry) = self.active.get_mut(&id) else { return };
                active.moving = entry.moving.take();
                // Settings can be opened again while what it changed is still moving.
                let begun = active.via == MOVING && active.moving.is_none();
                if begun {
                    active.moving = Some(Arc::new(moves::preserved()));
                    self.configuring.take_if(|job| *job == id);
                }
                let map = |a: &Active| a.chart.as_ref().map(|c| c.id());
                let folder = |a: &Active| a.folder.as_ref().map(|f| f.id);
                let changed_file =
                    begun || (map(entry).is_some() && map(entry) != map(&active)) || folder(entry) != folder(&active);
                if let Some(sort) = self.target.sort {
                    self.order_dirty |= match self.target.page {
                        Page::Transfers => sort.changed(entry, &active),
                        Page::Library | Page::Index(_) if sort.column == PROGRESS => {
                            entry.progress_value() != active.progress_value()
                        }
                        _ => false,
                    };
                }
                active.entry = entry.entry.take();
                active.index_id = entry.index_id.take();
                *entry = active;
                let download = self.downloads.contains_key(&id);
                if let (Some(job), Some(folder)) = (self.downloads.get_mut(&id), &entry.folder) {
                    let bar = crate::graph::Bar {
                        chart: entry.chart.clone(),
                        percent: entry.percent.unwrap_or_default(),
                        state: Some(DownloadState::InProgress),
                        held: None,
                    };
                    let beside = folder.beside.iter().map(|(path, done, total)| {
                        let percent = Percent::of(*done, *total);
                        (path, (crate::graph::Bar { chart: None, percent, ..bar.clone() }, *done))
                    });
                    let bars =
                        beside.chain((!folder.file.is_empty()).then_some((&folder.file, (bar.clone(), entry.amount))));
                    let bars: Vec<_> = bars.filter(|(path, _)| !job.saved.contains_key(*path)).collect();
                    if !bars.is_empty() {
                        let shown = |d: &&Shared| job.shown_in(&d.borrow());
                        let detail = self.detail.as_ref().filter(shown);
                        if let Some(tree) = detail.map(|d| d.borrow_mut()).as_mut().and_then(|d| d.tree_mut()) {
                            bars.iter().for_each(|(path, (bar, done))| tree.report(path, bar.clone(), *done));
                        }
                        if detail.is_some() {
                            ui.download_changed();
                        }
                        job.progress.extend(bars.into_iter().map(|(path, bar)| (path.clone(), bar)));
                    }
                }
                let Some(screen) = &mut self.current else { return };
                let transfers = screen.location.page == Page::Transfers;
                let progress = entry.progress();
                for (i, row) in screen.rows.arcs_mut().filter(|(_, row)| row.job == Some(id)) {
                    if !transfers {
                        let mut next = entry.row(id, download);
                        controls(&mut next, &self.queue, download);
                        let repaint = next.chart.is_some() || row.chart.is_some() || row.cells[PROGRESS] != progress;
                        Arc::make_mut(row).follow(next);
                        if !progress.is_empty() {
                            Arc::make_mut(row).cells[PROGRESS].clone_from(&progress);
                        }
                        if repaint {
                            ui.transfer(i, row);
                        }
                        continue;
                    }
                    let mut new = entry.row(id, download);
                    controls(&mut new, &self.queue, download);
                    *row = Arc::new(new);
                    ui.transfer(i, row);
                }
                self.follow_download(ui, Some(id));
                if changed_file && transfers && self.target.page == Page::Transfers {
                    self.refresh(false);
                }
            }
            Event::Updated(message) => {
                self.status = message;
                self.navigation.invalidate();
                self.refresh(true);
            }
            Event::RevealFailed(error) => ui.alert(Action::Reveal.label(), &error),
            Event::Finished(id, result) if self.moves.holds(id) => self.moved(ui, id, result.map(|_| ())),
            Event::Finished(id, result) => {
                self.queue.remove(id);
                let active = self.active.remove(&id);
                let moving = active.as_ref().is_some_and(|a| a.moving.is_some());
                self.moves.end_storage(id);
                self.submitted.take_if(|(job, _)| *job == id);
                if self.configuring == Some(id) && !matches!(result, Ok(Outcome::Settings(..))) {
                    self.configuring = None;
                }
                if let Some(mut job) = self.downloads.remove(&id) {
                    let change = job.change.take();
                    if let (Some(nova_core::TransferChange::SetLocation(to)), Some(active)) = (&change, &active) {
                        // It stays in the lists, where it cannot be downloaded a second time now.
                        let target = nova_core::TransferTarget::Queued(job.queued);
                        let queued = Some((job.queued, result.is_ok()));
                        self.downloads.insert(id, job);
                        self.move_transfer(id, active.row(id, true), target, to.clone(), queued);
                        self.mark_downloads(ui);
                        self.status(ui);
                        return;
                    }
                    if let Some(change) = change {
                        self.delete_transfer(ui, nova_core::TransferTarget::Queued(job.queued), change, result.is_ok());
                        self.status(ui);
                        return;
                    }
                    if let Err(e) = self.node.forget_queued(job.queued) {
                        eprintln!("Download queue: {e}");
                    }
                    self.mark_downloads(ui);
                } else {
                    // It may have changed what is preserved.
                    self.read_shields();
                    if self.current.as_ref().is_some_and(|s| s.searchable()) {
                        self.redraw_downloads(ui);
                    }
                }
                match result {
                    Ok(Outcome::Settings(_, Some(error))) if moving => {
                        if error == nova_core::DOWNLOAD_CANCELLED {
                            self.status = "Move cancelled".into();
                        } else {
                            self.status = "Could not move the preserved data".into();
                            ui.alert("Preservation", &error);
                        }
                    }
                    Ok(Outcome::Settings(draft, error)) => {
                        self.status(ui);
                        self.settings(ui, draft, error);
                        self.navigation.invalidate();
                        self.refresh(true);
                        self.status(ui);
                        return;
                    }
                    Ok(Outcome::Preview(session)) => {
                        self.status = "Ready".into();
                        ui.preview(session);
                        self.status(ui);
                        return;
                    }
                    Ok(Outcome::Message(msg)) => self.status = msg,
                    Ok(Outcome::Go(page, entry, msg)) => {
                        self.status = msg;
                        self.sought = entry.map(|entry| (page.clone(), entry));
                        self.target = Location { page, ..Default::default() };
                    }
                    Ok(Outcome::Torrent(hit)) => {
                        let key = hit.file.download_key(&hit.index_id);
                        if self.downloads.values().any(|job| job.key == key) {
                            self.status = "Torrent already queued".into();
                        } else if self
                            .node
                            .download_paths(std::slice::from_ref(&hit))
                            .is_ok_and(|paths| paths.first().is_some_and(Option::is_some))
                        {
                            self.status = "Torrent already downloaded".into();
                        } else {
                            self.status = format!("Queued {}", hit.file.name);
                            self.download(ui, *hit, vec![], None);
                        }
                    }
                    Ok(Outcome::FirstPublish { index_id, private }) => {
                        self.status = "Published successfully".into();
                        let hint = if private {
                            "This is the permanent index ID. To grant access, share an invite from Index details."
                        } else {
                            "Share this permanent index ID. Followers will receive future updates automatically."
                        };
                        if ui
                            .form("Index published", hint, &[Field::Read(&index_id)], Action::CopyIndexId.label())
                            .is_some()
                        {
                            ui.copy(&index_id);
                            self.status = "Index ID copied".into();
                        }
                    }
                    Err(e) if e == nova_core::DOWNLOAD_CANCELLED => self.status = e,
                    Err(e) => {
                        self.status = "Operation failed".into();
                        ui.alert("Nova", &e);
                    }
                }
                self.navigation.invalidate();
                self.refresh(true);
            }
        }
        self.status(ui);
    }

    /// Open an entry, or one file of a folder, beside the page.
    fn preview(&mut self, hit: Hit, member: Option<String>) {
        let node = self.node.clone();
        self.start_job("Opening preview", "", move |_, _, _| {
            let library = preview::Library::load(node.directory());
            Ok(Outcome::Preview(preview::Session::open(node, &library, hit, member.as_deref())?))
        });
    }

    fn copy(&mut self, ui: &dyn Ui, text: &str) {
        ui.copy(text);
        self.status = "Copied to clipboard".into();
    }

    fn download(&mut self, ui: &dyn Ui, hit: Hit, only: Vec<String>, folder: Option<PathBuf>) {
        let files = self
            .detail
            .as_ref()
            .filter(|d| d.borrow().matches(Some(&hit)))
            .and_then(|d| {
                let d = d.borrow();
                Some(
                    d.tree()?
                        .priorities()
                        .map(|(path, priority)| (path.to_owned(), schedule::Settings { priority, paused: false }))
                        .collect(),
                )
            })
            .unwrap_or_default();
        let held = self.queue.all_action() == Action::ResumeAll;
        let saved = schedule::Saved { files, held, ..Default::default() };
        let item = self.node.enqueue(&hit, &only, folder.as_deref(), schedule::write(&saved));
        self.begin(item, saved);
        self.mark_downloads(ui);
    }

    /// Start what the last run left unfinished.
    fn go_on(&mut self) {
        let queue = self.node.queued().unwrap_or_else(|e| {
            eprintln!("Download queue: {e}");
            vec![]
        });
        for item in queue {
            let saved: schedule::Saved = serde_json::from_str(&item.state).unwrap_or_default();
            if saved.held {
                self.queue.pause_all(true);
            }
            self.begin(item, saved);
        }
    }

    /// Note down how a download is set and how far it is, for the next start.
    fn keep(&self, id: u64) {
        let Some((job, active)) = self.downloads.get(&id).zip(self.active.get(&id)) else { return };
        let Some(saved) = self.queue.saved(id, active.progress_value().unwrap_or_default()) else { return };
        if let Err(e) = self.node.set_queued(job.queued, &schedule::write(&saved)) {
            eprintln!("Download queue: {e}");
        }
    }

    fn begin(&mut self, item: Queued, saved: schedule::Saved) {
        let hit = &item.hit;
        let destination = Destination::default();
        if let Some(path) = &item.folder {
            let _ = destination.set(Ok(path.clone()));
        }
        let job = DownloadJob {
            key: hit.file.download_key(&hit.index_id),
            queued: item.id,
            change: None,
            folder: hit.file.files.as_ref().map(|f| (hit.index_id.clone(), hit.file.id, f.root.clone())),
            only: item.only.iter().cloned().collect(),
            destination: destination.clone(),
            cancel: DownloadCancel::new(),
            saved: BTreeMap::new(),
            progress: BTreeMap::new(),
        };
        let token = job.cancel.clone();
        let bus = self.bus.clone();
        let queue = self.queue.clone();
        let via = if hit.file.root.is_some() || hit.file.is_folder() { "Nova" } else { "Nova pieces" };
        let name = hit.file.name.clone();
        let entry = (hit.clone(), destination.clone());
        let folder = item.done.map(|(done, total)| nova_core::FolderProgress {
            id: item.id,
            name: name.clone(),
            file: String::new(),
            done,
            total,
            beside: vec![],
        });
        let (resumed, percent) = (item.resumed, saved.progress());
        let id = self.start_scheduled(&name, via, saved, move |id, n, report| {
            let folder = destination.get_or_init(|| n.downloads_dir()).clone()?;
            let mut worker = queue.worker(id, token.clone(), bus.clone());
            let item = Queued { folder: Some(folder), ..item };
            let hit = &item.hit;
            let paths = n.download_queued_with_retry(
                &item,
                &token,
                true,
                |rows, pending| worker.next(rows, pending),
                |p| report(p, None),
                |entry, path| {
                    let key = entry.path.clone().unwrap_or_else(|| entry.download_key(&hit.index_id));
                    bus.send(Event::Saved(id, key, path.to_owned()))
                },
            )?;
            Ok(Outcome::Message(if paths.len() == 1 {
                format!("Saved {}", paths[0].display())
            } else {
                format!("Saved {} files", paths.len())
            }))
        });
        if let Some(active) = self.active.get_mut(&id) {
            if !resumed && job.folder.is_none() {
                active.total = Some(entry.0.file.size);
            }
            active.entry = Some(entry);
            if job.folder.is_some() {
                active.kind = Kind::Folder;
            }
            if resumed {
                (active.status, active.percent, active.folder) = (nova_core::WAITING.into(), Some(percent), folder);
            }
        }
        self.downloads.insert(id, job);
    }

    /// Fill in a search of the page field by field, starting from the present one.
    fn advanced_search(&mut self, ui: &dyn Ui) {
        let title = Action::AdvancedSearch.label();
        let scope = match &self.target.page {
            Page::Library => None,
            Page::Index(id) => Some(id.clone()),
            _ => return,
        };
        let (node, mut fields) = (self.node.clone(), Ok(vec![]));
        ui.wait(&mut || fields = node.search_fields(scope.as_deref()));
        let picks = match fields {
            Ok(fields) => filters::picks(fields),
            Err(error) => return ui.alert(title, &error),
        };
        let (keywords, rows) = filters::read(&self.target.query, &picks);
        let query = ask(
            ui,
            title,
            "",
            &[
                Field::Text("Keywords", &keywords),
                Field::Table(Table::Filters, &metadata::encode(&rows), picks.clone()),
            ],
            "Search",
            |v| filters::query(&v[0], &metadata::decode(&v[1]), &picks),
        );
        if let Some(query) = query {
            ui.searched(&query);
            self.handle(Event::Search(query), ui);
        }
    }

    /// Read which indexes are preserved. The disk may be slow.
    fn read_shields(&mut self) {
        self.shield_reads += 1;
        self.ended = self.node.preserving().ended;
        let (node, bus, read) = (self.node.clone(), self.bus.clone(), self.shield_reads);
        std::thread::spawn(move || match node.replication_snapshot() {
            Ok(report) => {
                let stored = report.datasets.into_iter().map(|d| (d.index_id, d.percent)).collect();
                bus.send(Event::Preserved(read, stored));
            }
            Err(error) => eprintln!("Preservation: {error}"),
        });
    }

    fn show_shields(&mut self, ui: &dyn Ui, stored: BTreeMap<String, u8>) {
        self.passes = self.node.preserving().running;
        let shield = |(id, percent): (String, u8)| (id, Shield { percent, working: false });
        let mut shields: Shields = stored.into_iter().map(shield).collect();
        for (id, &percent) in &self.passes {
            // Checking what is already complete is not worth a mention.
            shields.insert(id.clone(), Shield { percent, working: percent < 100 });
        }
        if shields != self.shields {
            ui.shields(&shields);
            self.shields = shields;
        }
    }

    /// Nova also preserves in the background, without a job.
    fn watch_passes(&mut self, ui: &dyn Ui) {
        let now = self.node.preserving();
        if now.running != self.passes {
            self.show_shields(ui, self.shields.iter().map(|(id, s)| (id.clone(), s.percent)).collect());
        }
        if now.ended != self.ended {
            self.read_shields();
        }
    }

    fn action(&mut self, ui: &dyn Ui, a: Action, selected: Option<usize>) {
        use Action::*;
        use Field::*;
        use Outcome::Message;
        let Some(s) = self.current.as_ref() else {
            return;
        };
        let row = selected.and_then(|i| s.rows.get(i));
        // The desktop Delete key also goes through the transfer confirmation.
        let a = if a == Remove && s.location.page == Page::Transfers { DeleteTransfer } else { a };
        if s.location.page == Page::Transfers
            && matches!(a, SetLocation | DeleteTransfer | Cancel | CancelMove | Pause | Resume | Priority(_))
        {
            let group = ui.transfer_selection();
            if group.len() > 1 && selected.is_some_and(|i| group.contains(&i)) {
                let rows = s.rows.clone();
                match keys::wait(ui, move || rows.selected_rows(&group)) {
                    Ok(rows) => self.batch_transfers(ui, a, &rows),
                    Err(e) => ui.alert("Transfers", &e),
                }
                return;
            }
        }
        let id = match &s.location.page {
            Page::Index(id) => id.clone(),
            _ => String::new(),
        };
        match a {
            EditColumns => {
                if !s.searchable() || self.target.page != s.location.page {
                    return;
                }
                let page = &s.location.page;
                let node = &self.node;
                let catalog = &s.catalog;
                let picker = match keys::wait(ui, || Picker::read(node, catalog, page)) {
                    Ok(picker) => picker,
                    Err(e) => return ui.alert(a.label(), &e),
                };
                let Some(keys) = ui.edit_columns(picker) else { return };
                let columns = catalog.columns.get(page.scope());
                if keys.is_empty() || keys == columns.keys {
                    return;
                }
                let sort = self.target.sort.and_then(|sort| columns.remap_sort(sort, &keys));
                if let Err(e) = crate::layout::save_columns(node.directory(), page.scope(), keys) {
                    return ui.alert(a.label(), &e);
                }
                self.target.sort = sort;
                self.navigation.invalidate();
                self.refresh(true);
            }
            SetLocation | DeleteTransfer => {
                if s.location.page != Page::Transfers {
                    return;
                }
                let Some(row) = row.filter(|r| r.actions.contains(&a)) else { return };
                if let Some((target, change)) = transfers::choose(ui, row, a) {
                    let row = row.clone();
                    self.change_transfer(ui, &row, target, change);
                }
            }
            CancelMove => {
                if let Some(job) = row.filter(|r| r.is_moving()).and_then(|r| r.job) {
                    self.cancel_move(ui, job);
                }
            }
            PauseAll | ResumeAll => {
                if selected.is_some() {
                    return;
                }
                self.queue.pause_all(a == PauseAll);
                self.downloads.keys().for_each(|&id| self.keep(id));
                ui.transfers_paused(a == PauseAll);
                self.mark_downloads(ui);
            }
            Pause | Resume | Priority(_) | FilePriority(_) => {
                let Some(row) = row else { return };
                let Some(job) = row.job else { return };
                self.queue.edit(job, None, a);
                self.keep(job);
                self.mark_downloads(ui);
            }
            Fields => {
                let Some(hit) = row.and_then(|r| r.file.as_ref()) else { return };
                let (id, file) = (hit.index_id.clone(), hit.file.id);
                let config = match self.node.index_config(&id) {
                    Ok(config) => config,
                    Err(error) => return ui.alert("Metadata", &error),
                };
                let old = &hit.file.fields;
                let rows = metadata::rows(old, &config.schema);
                let picks = metadata::Picks::new(metadata::Table::Values, &rows, Some(&config.semantics));
                let kind = row.map(|r| r.kind).unwrap_or_default();
                let Some(fields) = ask(
                    ui,
                    match kind {
                        Kind::File | Kind::Peer => "File metadata",
                        Kind::Folder => "Folder metadata",
                        Kind::Index => "Index metadata",
                    },
                    "Choose a property or type a custom IRI or local field. Publish to share changes.",
                    &[Table(metadata::Table::Values, &metadata::encode(&rows), picks)],
                    "Save",
                    |v| read_metadata(&v[0], old, &config),
                ) else {
                    return;
                };
                self.job("Saving fields", move |node, _| {
                    node.set_fields(&id, file, fields)?;
                    Ok(Message("Metadata saved".into()))
                })
            }
            SearchDetails => {
                let text = format!("{}\n\nData folder\n{}", s.warnings.join("\n\n"), self.node.directory().display());
                let mut warnings =
                    Grid::new(&[("Index", 154), ("Warning", 0)], s.warnings.iter().map(|w| s.catalog.warning_cells(w)));
                warnings.index_ids = warnings
                    .rows
                    .iter()
                    .map(|r| s.catalog.unique_index_id(&r[0]).unwrap_or_default().to_owned())
                    .collect();
                let path = self.node.directory().display().to_string();
                if ui
                    .form(
                        "Search details",
                        "Nova could not confirm complete results.",
                        &[List("Search results", &warnings, 0, 170), Path("Data folder", &path)],
                        "Copy details",
                    )
                    .is_some()
                {
                    self.copy(ui, &text);
                }
            }
            PeerSearch => {
                let methods = Grid::new(
                    &[("Method", 140), ("Coverage", 0)],
                    [
                        ["Search peers".into(), "Peers may omit results".into()],
                        ["Verify".into(), "Download and check all metadata".into()],
                    ],
                );
                let Some(v) = ui.form(
                    "Search replicas",
                    "Peer search shares this query with hosts. Verify reads every record locally and keeps your query private.",
                    &[Read(&s.location.query), List("Search method", &methods, 0, 106)],
                    "Search",
                ) else { return };
                self.target = s.location.clone();
                self.target.remote = Some(if v[1] == "1" { SearchMode::Verify } else { SearchMode::Distributed });
                self.refresh(false)
            }
            Settings => self.open_settings(),
            Preserve => self.preserve(ui, id),
            AdvancedSearch => self.advanced_search(ui),
            About => {
                let hint = format!(
                    "Nova {} · Peer-to-peer file sharing\n{}",
                    env!("CARGO_PKG_VERSION"),
                    crate::system::HOMEPAGE
                );
                // Let the native text view wrap each paragraph at the current font size.
                let license = include_str!("../../../LICENSE")
                    .replace("\r\n", "\n")
                    .split("\n\n")
                    .map(|paragraph| paragraph.replace('\n', " "))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                let fields =
                    [Field::Read(&license), Field::Path("Data directory", &self.node.directory().to_string_lossy())];
                if ui.form("About Nova", &hint, &fields, "Visit homepage").is_some() {
                    if let Err(error) = crate::system::open_homepage() {
                        ui.alert("Nova homepage", &format!("{}\n{error}", crate::system::HOMEPAGE));
                    }
                }
            }
            Create => self.go(ui, Page::Create),
            Follow => self.go(ui, Page::Follow),
            Add => {}
            CreateTorrent => self.create_torrent(ui, id),
            SeedExisting => {
                if let Some(hit) = row.filter(|r| r.actions.contains(&a)).and_then(|r| r.file.clone()) {
                    self.seed_existing(ui, hit);
                }
            }
            AddFiles | AddFolder | Import => {
                let paths = ui.files(a);
                if paths.is_empty() {
                    return;
                }
                let hint = match a {
                    AddFiles if paths.len() > 1 => "Optional metadata for all of these files.",
                    AddFiles => "Optional metadata for this file.",
                    AddFolder => "Optional metadata for the whole folder.",
                    _ => "Optional metadata for each torrent.",
                };
                let config = match self.node.index_config(&id) {
                    Ok(config) => config,
                    Err(error) => return ui.alert("Metadata", &error),
                };
                let none = Default::default();
                let rows = metadata::rows(&none, &config.schema);
                let picks = metadata::Picks::new(metadata::Table::Values, &rows, Some(&config.semantics));
                let rows = metadata::encode(&rows);
                let read = |v: &[String]| read_metadata(&v[0], &none, &config);
                let Some(fields) =
                    ask(ui, a.label(), hint, &[Table(metadata::Table::Values, &rows, picks)], a.label(), read)
                else {
                    return;
                };
                self.job(if a == AddFolder { "Adding folder" } else { "Adding files" }, move |n, _| {
                    let result = if a == Import {
                        n.import_torrents(&id, &paths, &fields)?
                    } else {
                        n.add_files(&id, &paths, &fields)?
                    };
                    let mut parts = vec![];
                    if result.added > 0 {
                        parts.push(format!(
                            "Added {} {}",
                            result.added,
                            if result.added == 1 { "item" } else { "items" }
                        ));
                    }
                    if result.linked > 0 {
                        parts.push("Joined with the matching folder in this index".into());
                    }
                    if result.skipped > 0 {
                        parts.push(format!("{} links left out", result.skipped));
                    }
                    Ok(Message(parts.join(" · ")))
                });
            }
            AddIndex => {
                let known = match self.node.addable_indexes(&id) {
                    Ok(known) => known,
                    Err(e) => return ui.alert(a.label(), &e),
                };
                if known.is_empty() {
                    return ui.alert(
                        a.label(),
                        "Publish or follow another index first. Private and encrypted indexes need an invite, so they cannot be added.",
                    );
                }
                let indexes = Grid::indexes(known.iter().map(|i| (i.name.as_str(), i.index_id.as_str())));
                let hint = "People who open this index can follow the ones you add.";
                let checks = vec![false; indexes.rows.len()];
                let Some(v) = ui.form(a.label(), hint, &[Checks("Indexes", &indexes, &checks)], "Add") else { return };
                let chosen: Vec<_> = known
                    .iter()
                    .zip(v[0].bytes())
                    .filter(|(_, on)| *on == b'1')
                    .map(|(i, _)| i.index_id.clone())
                    .collect();
                if chosen.is_empty() {
                    return;
                }
                self.job("Adding indexes", move |n, _| {
                    let added = n.add_indexes(&id, &chosen, &Default::default())?.added;
                    Ok(Message(format!("Added {added} {}", if added == 1 { "index" } else { "indexes" })))
                });
            }
            Keygen => {
                if let Some(key) = keys::ask_new(ui, &self.node) {
                    self.job("Generating key", move |n, _| {
                        key.create(n)?;
                        Ok(Message("Signing key created".into()))
                    });
                }
            }
            Publish => {
                let Some(i) = s.catalog.own(&id) else {
                    return;
                };
                if s.unchanged {
                    return;
                }
                let policy = match self.node.publishing_policy(&id) {
                    Ok(p) => p,
                    Err(e) => return ui.alert("Publishing keys", &e),
                };
                if let (None, Some(p)) = (&i.published, &policy) {
                    let keys = s.catalog.keys.clone();
                    let usable: Vec<_> = keys
                        .iter()
                        .filter(|k| p.root.keys.contains(&k.public_key) || p.publish.keys.contains(&k.public_key))
                        .collect();
                    return self.sign_together(
                        ui,
                        id,
                        &usable,
                        &format!(
                            "Publish “{}” with the saved permissions. Requires {} root and {} publishing approvals.",
                            i.name, p.root.required, p.publish.required
                        ),
                        Some((None, p.clone())),
                        i.peered || i.encrypted,
                    );
                }
                let usable =
                    |k: &&nova_core::KeyInfo| policy.as_ref().is_none_or(|p| p.publish.keys.contains(&k.public_key));
                let available: Vec<_> = s.catalog.keys.iter().filter(usable).cloned().collect();
                let usable: Vec<_> = available.iter().collect();
                if let Some(p) = policy.filter(|p| p.publish.required > 1) {
                    return self.sign_together(
                        ui,
                        id,
                        &usable,
                        &format!("Publishing “{}” needs {} signatures.", i.name, p.publish.required),
                        None,
                        i.peered || i.encrypted,
                    );
                }
                let choices: Vec<_> = usable.iter().map(|k| k.name.clone()).collect();
                if choices.is_empty() {
                    if i.published.is_some() {
                        ui.alert(
                            "Signing key unavailable",
                            "Import an authorized publisher in Settings > Keys or review Publishing keys in Index details.",
                        );
                    } else if ui.confirm(
                        "Create a signing key",
                        "Publishing requires a signing key. Generate one now?",
                        "Generate key",
                    ) {
                        self.action(ui, Keygen, None);
                    }
                    return;
                }
                let mut fields = vec![Choice("Signing key", choices)];
                if usable.iter().any(|k| k.protection == nova_core::Protection::Passphrase) {
                    fields.push(Secret("Passphrase (if protected)"));
                }
                if i.published.is_none() {
                    fields.push(Check("Set up shared publishing first", false));
                }
                let items = if i.file_count == 1 { "1 item".into() } else { format!("all {} items", i.file_count) };
                let node = &self.node;
                if let Some((owner, v)) = ask(
                    ui,
                    "Publish index",
                    &format!("Sign and share {items} in “{}”.", i.name),
                    &fields,
                    "Publish",
                    |v| {
                        let key = usable.iter().find(|k| k.name == v[0]).ok_or("Select a signing key")?;
                        if i.published.is_none() && v.len() == fields.len() && v.last().is_some_and(|s| s == "true") {
                            return Ok((Some(key.public_key.clone()), Zeroizing::new(Vec::new())));
                        }
                        let mut input = Zeroizing::new(vec![v[0].clone()]);
                        if key.protection == nova_core::Protection::Passphrase {
                            let passphrase = v.get(1).ok_or("Enter the passphrase")?;
                            keys::wait(ui, || node.check_passphrase(&v[0], Some(passphrase)))?;
                            input.push(passphrase.clone());
                        }
                        Ok((None, input))
                    },
                ) {
                    if owner.is_some() {
                        return self.publishing_keys(ui, id, owner);
                    }
                    let private = i.peered || i.encrypted;
                    self.job("Publishing index", move |n, _| {
                        let published = n.publish(&id, &v[0], v.get(1).map(|s| s.as_str()))?;
                        if published.seq == 0 {
                            Ok(Outcome::FirstPublish { index_id: published.index_id, private })
                        } else {
                            Ok(Message("Published successfully".into()))
                        }
                    });
                }
            }
            CopyIndexId => {
                if let Some(root) = s.catalog.index_id(&id) {
                    ui.copy(root);
                    self.status = "Index ID copied".into();
                }
            }
            CopyVersionUrl => {
                let Some(hit) = row.filter(|r| r.actions.contains(&CopyVersionUrl)).and_then(|r| r.file.as_ref())
                else {
                    return;
                };
                let Some(version) = hit.version.as_deref().or_else(|| s.catalog.version(&hit.index_id)) else { return };
                if hit.version.is_none() {
                    match self.node.unpublished_among(&hit.index_id, &[hit.file.id]) {
                        Ok(changes) if changes.get(&hit.file.id) == Some(&nova_core::ChangeKind::Added) => {
                            return ui.alert("Copy version URL", "Publish this entry first.");
                        }
                        Err(e) => return ui.alert("Copy version URL", &e),
                        _ => (),
                    }
                }
                ui.copy(&nova_core::version_url(version, hit.file.id));
                self.status = "Version URL copied".into();
            }
            Preview => {
                if let Some(hit) = row.and_then(|r| r.file.clone()) {
                    self.preview(hit, None);
                }
            }
            CopyUrl => {
                let url = row.filter(|r| r.actions.contains(&CopyUrl)).and_then(|r| {
                    if r.kind == Kind::Index {
                        return Some(nova_core::url(&r.copy, None));
                    }
                    let hit = r.file.as_ref()?;
                    Some(nova_core::url(s.catalog.index_id(&hit.index_id)?, Some(hit.file.id)))
                });
                if let Some(url) = url {
                    ui.copy(&url);
                    self.status = "URL copied".into();
                }
            }
            Manage => self.index_details(ui, id),
            // Only offered in the sidebar.
            Unfollow => (),
            Clear => {
                if ui.confirm(
                    "Clear transfer history",
                    "Clear finished transfers from this list? Downloaded files and their checkmarks will stay.",
                    "Clear",
                ) {
                    let running: Vec<_> = self.active.values().filter_map(|a| Some(a.folder.as_ref()?.id)).collect();
                    self.job("Clearing history", move |n, _| {
                        n.clear_history(&running)?;
                        Ok(Message("History cleared".into()))
                    });
                }
            }
            AddTo(own) => {
                let Some(hit) = row.and_then(|r| r.file.clone()) else { return };
                let text = history::entry(&hit.file, &hit.index_name);
                self.add_to(ui, own, &text, move |n, id| n.add_entry(id, &hit, None));
            }
            Info | Copy | Reveal | Download | DownloadTo(_) | Cancel | StopSeeding | Remove | FollowRow | Open => {
                let required = if matches!(a, DownloadTo(_)) { Download } else { a };
                let Some(row) = row.filter(|row| row.actions.contains(&required)) else { return };
                match a {
                    Info => {
                        if ui.form("Details", &row.cells[0], &[Read(&row.details)], "Copy details").is_some() {
                            self.copy(ui, &row.details.clone());
                        }
                    }
                    Copy => self.copy(ui, &row.copy.clone()),
                    FollowRow => {
                        let Some(hit) = row.file.clone() else { return };
                        self.fetch(Target::Listed(hit.into()));
                        self.redraw_downloads(ui);
                    }
                    Open => {
                        if let Some(page) = row.page.clone() {
                            self.go(ui, page);
                        }
                    }
                    Reveal => {
                        let destination =
                            row.job.and_then(|id| self.downloads.get(&id)).map(|job| job.destination.clone());
                        let path = row.saved.clone();
                        let node = self.node.clone();
                        let bus = self.bus.clone();
                        std::thread::spawn(move || {
                            let result = if let Some(dir) = destination {
                                dir.get_or_init(|| node.downloads_dir()).clone().and_then(|p| reveal(p, true))
                            } else {
                                path.ok_or_else(|| "Missing download location".to_string()).and_then(|p| {
                                    let folder = p.is_dir();
                                    reveal(p, folder)
                                })
                            };
                            if let Err(error) = result {
                                bus.send(Event::RevealFailed(error));
                            }
                        });
                    }
                    Cancel => {
                        let same = |job: &DownloadJob| row.file.as_ref().is_some_and(|hit| job.within(hit));
                        let jobs = self.downloads.iter().filter(|(id, job)| row.job == Some(**id) || same(job));
                        self.cancel(jobs.map(|(&id, _)| id).collect());
                    }
                    Download | DownloadTo(_) => {
                        let Some(hit) = row.file.clone() else { return };
                        let detail = self.detail.as_ref().map(|d| d.borrow());
                        let same = |own: &Hit| (&own.index_id, own.file.id) == (&hit.index_id, hit.file.id);
                        let shown = detail.filter(|d| d.hit.as_ref().is_some_and(same));
                        let Some(only) = shown.map_or(Some(vec![]), |d| d.tree().map_or(Some(vec![]), Tree::chosen))
                        else {
                            self.status = "Check at least one file to download".into();
                            return;
                        };
                        self.download_to(ui, a, hit, only);
                    }
                    StopSeeding => {
                        let Some(hit) = row.file.clone() else { return };
                        let text = format!("Nova stops seeding “{}”. Your files stay in place.", hit.file.name);
                        if ui.confirm(StopSeeding.label(), &text, StopSeeding.label()) {
                            self.job("Stopping seeding", move |n, _| {
                                let freed = n.stop_seeding(&hit)?;
                                Ok(Message(format!("Stopped seeding  ·  {} freed", size(freed))))
                            });
                        }
                    }
                    Remove => {
                        let Some(hit) = row.file.clone() else {
                            return;
                        };
                        if ui.confirm(
                            match row.kind {
                                Kind::File | Kind::Peer => "Remove file",
                                Kind::Folder => "Remove folder",
                                Kind::Index => "Remove index",
                            },
                            &if row.kind == Kind::Index {
                                format!("Remove “{}” from this index? Your library keeps it.", hit.file.name)
                            } else if torrent_kind(&hit.file).is_some() {
                                format!("Remove “{}” from this index? Seeding stops if none of your other indexes list it. Your files stay on disk.", hit.file.name)
                            } else {
                                format!("Remove “{}” from this index? The original will stay on disk.", hit.file.name)
                            },
                            "Remove",
                        ) {
                            self.job("Removing file", move |n, _| {
                                n.remove_selected(&hit)?;
                                Ok(Message("Removed".into()))
                            });
                        }
                    }
                    _ => unreachable!(),
                }
            }
        }
    }
}
