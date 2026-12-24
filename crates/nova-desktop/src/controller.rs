mod index;
mod keys;
mod locations;
mod navigation;
mod schedule;
mod settings;
#[cfg(test)]
mod tests;

use crate::detail::{Detail, FileActivity, Files, Shared, Tree};
use crate::filters;
use crate::history::{self, Told, View};
use crate::limit::Limit;
use crate::metadata::{self, Table};
use crate::preview;
use crate::rows::{Rows, Source};
use crate::shield::{Shield, Shields};
use crate::view::*;
use nova_core::{DownloadCancel, DownloadLocation, FetchOutcome, Hit, KeyKind, Nova, Progress, SearchMode};
pub use settings::Pages;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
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
    pub columns: &'static [(&'static str, i32)],
    pub rows: Vec<Vec<String>>,
    /// Full permanent IDs by row, empty when a row has no unambiguous index.
    pub index_ids: Vec<String>,
}

/// The visible label is independent of the key ID submitted by the form.
pub fn key_choices(keys: &[(String, String)], selected: &str) -> (Vec<String>, usize) {
    let labels = keys
        .iter()
        .map(|(id, name)| match id.split_once(':') {
            Some((_, mark)) => format!("{name}  ·  {}", short(mark)),
            None => name.clone(),
        })
        .collect();
    (labels, keys.iter().position(|(id, _)| id == selected).unwrap_or(0))
}

impl Grid {
    pub fn new<const N: usize>(
        columns: &'static [(&'static str, i32); N],
        rows: impl IntoIterator<Item = [String; N]>,
    ) -> Self {
        Self { columns, rows: rows.into_iter().map(Vec::from).collect(), index_ids: vec![] }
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
pub enum Field<'a> {
    Text(&'a str, &'a str),
    Folder {
        label: &'a str,
        value: &'a str,
        reset: &'a str,
        default: &'a str,
    },
    Path(&'a str, &'a str),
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
    /// A check box that enables the fields after it. Only on a page.
    More(&'a str, bool),
    /// Keys by ID and name, and the selected ID. Works while the check box before it is checked. Only on a page.
    Key(&'a str, Vec<(String, String)>, &'a str),
    /// Rows of names, types and values, encoded by [`metadata::encode`].
    Table(Table, &'a str, metadata::Picks),
    /// Versions and their changes. Only a window with a side menu shows it, alone in a section.
    History(&'a View),
}

impl Field<'_> {
    /// The same field with another value.
    pub fn with<'b>(&'b self, value: &'b str) -> Field<'b> {
        match self {
            Field::Text(label, _) => Field::Text(label, value),
            Field::Table(table, _, picks) => Field::Table(*table, value, picks.clone()),
            Field::Folder { label, reset, default, .. } => Field::Folder { label, value, reset, default },
            Field::Limit(label, _, limit) => Field::Limit(label, value, limit),
            Field::Check(label, _) => Field::Check(label, value == "true"),
            Field::More(label, _) => Field::More(label, value == "true"),
            Field::Key(label, keys, _) => Field::Key(label, keys.clone(), value),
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

/// The form that a page shows instead of a list, and its button.
pub fn page_form(page: &Page, catalog: &Catalog) -> Option<(Vec<Field<'static>>, &'static str)> {
    use Field::*;
    Some(match page {
        Page::Create => (
            vec![
                Text("Index name", ""),
                More("Advanced settings · cannot be changed later", false),
                Check("Private · share only with peers that have the peering key", false),
                Key("Peering key", catalog.key_options(KeyKind::Peering), ""),
                Check("Encrypted · hide everything but the index name", false),
                Key("Encryption key", catalog.key_options(KeyKind::Encryption), ""),
            ],
            "Create",
        ),
        Page::Follow => (
            vec![
                Text("Index ID, URL or invite", ""),
                Check("Lightweight follow · fetch metadata only when needed", false),
            ],
            "Follow",
        ),
        _ => return None,
    })
}

/// Whether two forms of a page offer the same keys.
pub fn same_keys(a: &[Field], b: &[Field]) -> bool {
    a.iter().zip(b).all(|pair| !matches!(pair, (Field::Key(_, a, _), Field::Key(_, b, _)) if a != b))
}

/// The height of a box that fits this text without growing past `most`.
pub fn read_height(text: &str, most: i32) -> i32 {
    let lines: usize = text.trim_end().lines().map(|l| l.chars().count().div_ceil(64).max(1)).sum();
    (lines as i32 * 17 + 16).clamp(54, most)
}

pub trait Ui {
    fn quit(&self);
    fn draw(&self, screen: &Screen);
    fn transfer(&self, index: usize, row: &Row);
    /// The Transfers sidebar menu is available even when another page is open.
    fn transfers_paused(&self, _: bool) {}
    /// Move the keyboard to the first field of the page.
    fn focus_form(&self) {}
    /// Other rows of the same list are held now.
    fn rows(&self, _: &Rows) {}
    /// Put a query in the search box.
    fn searched(&self, _: &str) {}
    /// Select a row and scroll to it.
    fn pick(&self, _: usize) {}
    fn status(&self, text: &str, peers: usize);
    fn form(&self, title: &str, hint: &str, fields: &[Field], ok: &str) -> Option<Vec<String>>;
    /// Show a window with a side menu. True means the user saved.
    fn settings(&self, pages: &mut dyn Pages, section: usize) -> bool;
    fn alert(&self, title: &str, message: &str);
    fn copy(&self, value: &str);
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
    /// Follow a Nova URL that another program opened.
    Open(String),
    /// Show a page while the keyboard stays in the sidebar.
    Browse(Page),
    /// The button of a page's form, with its values.
    Submit(Page, Zeroizing<Vec<String>>),
    Search(String),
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
    /// What an entry refers to, and its metadata with names. The text comes later.
    Relationships(u64, Option<String>, Vec<metadata::Shown>),
    /// Preservation of an index has begun.
    Preserving,
    /// The indexes that are preserved, and how far each was in percent. The number says which read this is.
    Preserved(u64, BTreeMap<String, u8>),
    Resolved(u64, bool, Result<Option<Box<nova_core::ResolvedEntry>>, String>),
    Tick,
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

/// How far a preservation job is.
struct Kept {
    records: u64,
    chunks: u64,
    percent: u8,
}

struct DownloadJob {
    key: String,
    /// Identifies a folder by index, entry and file list.
    folder: Option<(String, u64, String)>,
    /// Chosen files and directories in the folder. Empty means all.
    only: HashSet<String>,
    destination: Destination,
    cancel: DownloadCancel,
    /// By path within a folder, or by download key.
    saved: BTreeMap<String, PathBuf>,
    progress: BTreeMap<String, crate::graph::Bar>,
}

impl DownloadJob {
    fn covers(&self, path: &str) -> bool {
        self.only.is_empty() || nova_core::covers(&self.only, path)
    }

    fn within(&self, hit: &Hit) -> bool {
        self.folder.as_ref().is_some_and(|(index, file, root)| {
            *index == hit.index_id && *file == hit.file.id && hit.file.files.as_ref().is_some_and(|f| *root == f.root)
        })
    }
}

/// Mark the files of a folder that running downloads cover.
fn sync_tree(tree: &mut Tree, hit: &Hit, jobs: &BTreeMap<u64, DownloadJob>, queue: &schedule::Queue) {
    if !hit.file.is_folder() {
        return;
    }
    let jobs: Vec<_> = jobs
        .iter()
        .filter(|(_, job)| job.within(hit))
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

fn list_files(node: &Nova, hit: &Hit) -> Result<Box<Tree>, String> {
    let files = node.folder_files(hit)?;
    let mut saved = Vec::with_capacity(files.len());
    for part in files.chunks(1000) {
        let hits: Vec<_> = part.iter().map(|f| Hit { file: hit.file.member(f), ..hit.clone() }).collect();
        saved.extend(node.download_paths(&hits).unwrap_or_else(|_| vec![None; hits.len()]));
    }
    Ok(Box::new(Tree::new(hit.file.name.clone(), files, saved)))
}

/// Apply the same controls to a transfer and its corresponding library entry.
fn controls(row: &mut Row, queue: &schedule::Queue, download: bool) {
    let Some(id) = row.job else { return };
    let path = row.child.then_some(row.cells[0].as_str());
    let status = queue.status(id, path);
    let at = row.actions.iter().position(|a| *a == Action::Cancel).unwrap_or(row.actions.len());
    row.actions.insert(at, if status.settings.paused { Action::Resume } else { Action::Pause });
    if download {
        let priority = status.settings.priority;
        row.actions.insert(at + 1, if row.child { Action::FilePriority(priority) } else { Action::Priority(priority) });
    }
    row.held = status.held;
    if let Some(held) = row.held {
        if row.file.is_none() {
            row.cells[1] = held.into();
            if let Some(speed) = row.metrics.first_mut() {
                speed.clear();
            }
        }
        let location = row.facts.split_once('\n').map_or("", |(_, s)| s);
        row.facts = format!("{held}  ·  {}\n{location}", row.cells[3]);
    }
}

fn sync_downloads(
    rows: &mut Rows,
    jobs: &BTreeMap<u64, DownloadJob>,
    active: &BTreeMap<u64, Active>,
    queue: &schedule::Queue,
) -> bool {
    let mut changed = false;
    for (_, row) in rows.arcs_mut() {
        let Some(hit) = &row.file else { continue };
        if jobs.is_empty() && (active.is_empty() || row.kind != Kind::Index) && row.job.is_none() {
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
        let mut saved = row.saved.clone();
        let job = jobs.iter().find_map(|(&id, job)| {
            if let Some(path) = job.saved.get(&key) {
                saved = Some(path.clone());
                None
            } else {
                (job.key == key).then_some(id)
            }
        });
        if job.is_some() || row.job != job || row.saved != saved {
            let progress = job.and_then(|id| active.get(&id)).map(Active::progress).unwrap_or_default();
            let mut next = (**row).clone();
            next.set_download(job, saved, &progress);
            if let Some((id, active)) = job.and_then(|id| Some((id, active.get(&id)?))) {
                next.follow(active.row(id, true));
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

/// The keys for a new index. A key only counts while its check box is checked.
fn index_keys(node: &Nova, form: &[String]) -> Result<nova_core::IndexKeys, String> {
    use nova_core::{IndexKeys, Secret};
    let key = |on: &str, id: &str, parse: fn(&str) -> Result<Secret, String>| match (on, id) {
        ("true", "") => Ok(Some(Secret::generate())),
        ("true", id) => parse(&node.key_text(id)?).map(Some),
        _ => Ok(None),
    };
    Ok(IndexKeys {
        peering: key(&form[0], &form[1], IndexKeys::parse_peering)?,
        encryption: key(&form[2], &form[3], IndexKeys::parse_encryption)?,
    })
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

/// Keep an explicit version pinned across navigation and the signer approval prompt.
#[derive(Clone)]
pub struct LinkedEntry {
    id: u64,
    version: Option<String>,
}

/// What to follow.
#[derive(Clone)]
pub enum Target {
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
    Trust(Target, String),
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

type Read = (u64, Location, Option<Arc<Catalog>>, Want);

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
            let (generation, loc, cache, want) = rx.try_iter().last().unwrap_or(request);
            let stop = || latest.load(Ordering::Acquire) != generation;
            if want == Want::Rest {
                let Some(catalog) = cache else { continue };
                match Screen::list(&node, &loc, &catalog, 0, &stop) {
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
            if want == Want::First && one_pass {
                want = Want::Whole(0);
            }
            let result = match want {
                Want::Whole(at) => Screen::load_whole(&node, loc, cache, at, &stop).transpose(),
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
    node: Arc<Nova>,
    bus: Bus,
    reads: mpsc::Sender<Read>,
    peer_reads: mpsc::Sender<Read>,
    navigation: navigation::Navigation,
    generation: u64,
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
    relationships: mpsc::Sender<(u64, Hit)>,
    next_job: u64,
    active: BTreeMap<u64, Active>,
    downloads: BTreeMap<u64, DownloadJob>,
    queue: schedule::Queue,
    status: String,
    offline: Option<String>,
    /// Settings are being read, changed or saved.
    configuring: Option<u64>,
    /// The keyboard goes to the page's form once it shows.
    typing: bool,
    /// The last form that was sent, and its job.
    submitted: Option<(u64, Zeroizing<Vec<String>>)>,
    /// Folders whose files show in Transfers.
    open: HashSet<i64>,
    /// A link that came before the first page.
    link: Option<String>,
    /// The page and entry that a link leads to, until its row is there.
    sought: Option<(Page, LinkedEntry)>,
    shields: Shields,
    shield_reads: u64,
    /// The indexes that a preservation pass was working on.
    passes: BTreeMap<String, u8>,
    /// How many passes had ended when the shields were last read.
    ended: u64,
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
            reads: reader(node.clone(), bus.clone(), latest.clone(), true),
            peer_reads: reader(node.clone(), bus.clone(), latest.clone(), false),
            navigation: navigation::Navigation::new(node.clone(), bus.clone()),
            node,
            bus,
            generation: 0,
            latest,
            selected: None,
            waiting: false,
            target: Location::default(),
            current: None,
            detail: None,
            folders: VecDeque::new(),
            next_detail: 0,
            relationships,
            next_job: 0,
            active: BTreeMap::new(),
            downloads: BTreeMap::new(),
            queue: Default::default(),
            status: if unreadable { "Some keys cannot be read · open Settings > Keys" } else { "Ready" }.into(),
            offline,
            configuring: None,
            typing: false,
            submitted: None,
            open: HashSet::new(),
            link: None,
            sought: None,
            shields: Shields::new(),
            shield_reads: 0,
            passes: BTreeMap::new(),
            ended: 0,
        };
        this.refresh(true);
        this.read_shields();
        this
    }

    fn refresh(&mut self, full: bool) {
        self.generation += 1;
        self.latest.store(self.generation, Ordering::Release);
        let cache = if full { None } else { self.navigation.catalog.clone() };
        // A list that is on the screen stays until all of the new one is there, so it keeps its place.
        let shown = self.current.as_ref().filter(|s| s.location == self.target && s.searchable() && !s.more);
        // Peers were only asked for the best matches, unless the list was scrolled to its end.
        let shown = shown.filter(|s| s.location.remote != Some(SearchMode::Distributed) || s.rows.len() > RANKED);
        let want = shown.map_or(Want::First, |s| Want::Whole(s.rows.middle()));
        self.read(cache, want);
    }

    fn read(&self, cache: Option<Arc<Catalog>>, want: Want) {
        let reads = if self.target.remote.is_some() { &self.peer_reads } else { &self.reads };
        let _ = reads.send((self.generation, self.target.clone(), cache, want));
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
            if !self.active.is_empty() || !self.open.is_empty() || screen.rows.is_empty() {
                self.arrange(&mut screen);
            }
        } else if screen.searchable() {
            sync_downloads(&mut screen.rows, &self.downloads, &self.active, &self.queue);
        }
        self.target = screen.location.clone();
        if self.current.as_ref().is_some_and(|s| s.location != screen.location) && self.detail.take().is_some() {
            ui.detail(None);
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
            let child = a
                .child(id, download)
                .filter(|child| {
                    // All remaining files can be paused just after this one finished.
                    !self.downloads.get(&id).is_some_and(|job| job.saved.contains_key(&child.cells[0]))
                })
                .map(|mut child| {
                    controls(&mut child, &self.queue, download);
                    child
                });
            (row, a.folder.as_ref().map(|f| (f.id, child)))
        });
        if let Err(e) = screen.arrange(&self.node, running.collect(), &self.open) {
            eprintln!("Transfers: {e}");
        }
    }

    fn expand(&mut self, ui: &dyn Ui, id: i64) {
        if !self.open.remove(&id) {
            self.open.insert(id);
        }
        let Some(mut screen) = self.current.take() else { return };
        self.arrange(&mut screen);
        ui.draw(&screen);
        self.current = Some(screen);
    }

    fn redraw_downloads(&mut self, ui: &dyn Ui) {
        if let Some(screen) = &mut self.current {
            if sync_downloads(&mut screen.rows, &self.downloads, &self.active, &self.queue) {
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
                sync_tree(tree, hit, &self.downloads, &self.queue);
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
        let text = match (row, &hit) {
            (Some(row), _) if row.file.is_some() => row.details.clone(),
            (_, Some(hit)) => crate::view::entry_details(hit),
            _ => String::new(),
        };
        let transfers = self.current.as_ref().is_some_and(|s| s.location.page == Page::Transfers);
        if let Some(detail) = self.detail.as_ref().filter(|d| d.borrow().matches(hit.as_ref())) {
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
            let mut changed = detail.text != text
                || detail.hit.as_ref().is_some_and(|hit| hit.file.name != name)
                || detail.metadata != metadata
                || detail.transfers != transfers;
            if let Some(row) = row {
                changed |= detail.follow(row);
            }
            if let Some(tree) = detail.tree_mut() {
                tree.rename(&name);
            }
            (detail.hit, detail.text, detail.add, detail.metadata, detail.own) = (hit, text, add, metadata, own);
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
        let files = if let Some(i) = self.folders.iter().position(|d| whole.is_some() && d.borrow().matches(whole)) {
            // Reuse the prepared tree or pending read, but give actions a fresh selection ID.
            let previous = self.folders.remove(i).unwrap();
            let mut files = std::mem::replace(&mut previous.borrow_mut().files, Files::None);
            if let (Files::Tree(tree), Some(hit)) = (&mut files, whole) {
                tree.clear_filter();
                tree.rename(&hit.file.name);
                sync_tree(tree, hit, &self.downloads, &self.queue);
            }
            files
        } else if let Some(hit) = whole {
            let (node, bus, hit) = (self.node.clone(), self.bus.clone(), hit.clone());
            std::thread::spawn(move || bus.send(Event::Listed(id, list_files(&node, &hit))));
            Files::Loading(id)
        } else {
            Files::None
        };
        if let Some(h) = &hit {
            let _ = self.relationships.send((id, h.clone()));
        }
        let mut detail = Detail { add, own, transfers, ..Detail::new(id, hit, text, files) };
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
                if let Some(hit) = &detail.borrow().hit {
                    tree.rename(&hit.file.name);
                    sync_tree(&mut tree, hit, &self.downloads, &self.queue);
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
                    .find(|(_, j)| j.within(&hit) && !j.saved.contains_key(&path) && j.covers(&path))
                    .map(|(&id, _)| id);
                drop(detail);
                if let Some(id) = job {
                    self.queue.edit(id, Some(&path), action);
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
                let jobs = self.downloads.iter().filter(|(_, job)| job.within(&hit) && job.covers(path));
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
            Action::Preview if !tree.is_dir(node) => {
                let path = tree.paths(node).pop();
                drop(detail);
                self.preview(hit, path);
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
        for id in jobs {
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
    fn link_target(&self, text: &str) -> Result<Option<(String, Option<LinkedEntry>)>, String> {
        if let Some((version, id)) = nova_core::parse_version_url(text) {
            let index = self.node.version_index(&version)?.unwrap_or_else(|| version.clone());
            return Ok(Some((index, Some(LinkedEntry { id, version: Some(version) }))));
        }
        Ok(nova_core::parse_url(text).map(|(root, entry)| (root, entry.map(|id| LinkedEntry { id, version: None }))))
    }

    /// Go where a Nova URL leads.
    fn open(&mut self, ui: &dyn Ui, url: String) {
        let Some(screen) = &self.current else {
            self.link = Some(url);
            return;
        };
        let (id, entry) = match self.link_target(&url) {
            Ok(Some(target)) => target,
            Ok(None) => return ui.alert("Open link", "This link is incomplete, or not one to an index or file."),
            Err(e) => return ui.alert("Open link", &e),
        };
        if let Some(page) = screen.catalog.page(&id) {
            return self.reveal(ui, page, entry);
        }
        // Any website can have a link opened, so it takes a yes to follow something.
        let hint =
            format!("This link leads to an index that is not in your library. Follow it to see its files.\n\n{id}");
        if ui.confirm("Follow this index?", &hint, Action::FollowRow.label()) {
            self.fetch(Target::Text(id, false, entry), None);
        }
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
            if let Some(row) = screen.and_then(|s| s.rows.position(&RowKey::Entry(id.clone(), entry.id as i64))) {
                ui.pick(row);
                self.sought = None;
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
        self.start_scheduled(name, via, HashMap::new(), run)
    }

    fn start_scheduled(
        &mut self,
        name: &str,
        via: &str,
        priorities: HashMap<String, schedule::Settings>,
        run: impl FnOnce(u64, &Nova, &mut (dyn FnMut(Progress, Option<Kept>) + Send)) -> Result<Outcome, String>
            + Send
            + 'static,
    ) -> u64 {
        self.next_job += 1;
        let id = self.next_job;
        let checkpoint = matches!(via, "Index" | "Preservation");
        let queue = self.queue.clone();
        let transfer = !via.is_empty();
        if transfer {
            queue.register(id, !checkpoint, priorities);
        }
        self.active.insert(
            id,
            Active {
                name: name.into(),
                status: "Working…".into(),
                via: via.into(),
                percent: (!matches!(via, "" | "Preservation")).then_some(0),
                kind: if matches!(via, "Index" | "Preservation") { Kind::Index } else { Kind::File },
                ..Default::default()
            },
        );
        if !via.is_empty() && self.target.page == Page::Transfers {
            self.refresh(false);
        }
        let node = self.node.clone();
        let bus = self.bus.clone();
        std::thread::spawn(move || {
            if transfer {
                queue.wait(id);
            }
            let mut last = None;
            let mut start = Instant::now();
            let mut position = 0;
            let mut baseline = 0;
            let mut source = "";
            let mut path = String::new();
            // Coalesce progress updates to keep the UI responsive.
            let latest = Arc::new(Mutex::new(None));
            let mut report = |p: Progress, preservation: Option<Kept>| {
                if checkpoint {
                    queue.wait(id);
                }
                if p.blocks.is_none()
                    && last.is_some_and(|t: Instant| t.elapsed() < Duration::from_millis(200))
                    && p.done != p.total
                {
                    return;
                }
                last = Some(Instant::now());
                let current = p.folder.as_ref().map_or("", |f| f.file.as_str());
                if p.position != position || p.via != source || current != path || p.done < baseline {
                    path = current.to_string();
                    position = p.position;
                    baseline = p.done;
                    source = p.via;
                    start = Instant::now();
                }
                let moved = p.done.saturating_sub(baseline) as f64;
                let mut speed = String::new();
                let share = if p.total == 0 { 100 } else { (u128::from(p.done) * 100 / u128::from(p.total)).min(100) };
                let file = if p.count > 1 { format!("File {} of {}  ", p.position, p.count) } else { String::new() };
                let (status, size, note, percent) = match p.via {
                    // The total is the storage allocation, which can be far larger than the index.
                    "Preservation" => {
                        let amount = if p.total == 0 {
                            format!("{} used", size(p.done))
                        } else {
                            format!("{} / {}", size(p.done), size(p.total))
                        };
                        ("Transferring".into(), amount.clone(), amount, preservation.as_ref().map(|k| k.percent))
                    }
                    "Index" => {
                        let amount = format!("{} / {} files", p.done, p.total);
                        ("Transferring".into(), amount.clone(), amount, Some(share as u8))
                    }
                    _ => {
                        speed = format!("{}/s", size((moved / start.elapsed().as_secs_f64().max(0.1)) as u64));
                        let status = "Downloading".to_owned();
                        (status, size(p.total), format!("{file}{share}%"), Some(share as u8))
                    }
                };
                let kind = match p.via {
                    "Preservation" | "Index" => Kind::Index,
                    _ if p.folder.is_some() => Kind::Folder,
                    _ => Kind::File,
                };
                let chart = p.blocks.map(Arc::new);
                let folder = p.folder;
                let active = Active {
                    name: p.name,
                    index_id: None,
                    speed,
                    preservation: preservation.map(|k| (k.records, k.chunks)),
                    status,
                    via: p.via.into(),
                    note,
                    size,
                    percent,
                    kind,
                    folder,
                    chart,
                    entry: None,
                };
                if latest.lock().unwrap().replace(active).is_none() {
                    bus.send(Event::Progress(id, latest.clone()));
                }
            };
            bus.send(Event::Finished(id, run(id, &node, &mut report)));
        });
        id
    }

    fn submit(&mut self, ui: &dyn Ui, page: Page, v: Zeroizing<Vec<String>>) {
        // A second press while the first is at work.
        if self.submitted.as_ref().is_some_and(|(id, values)| self.active.contains_key(id) && *values == v) {
            return;
        }
        let job = match page {
            Page::Create => {
                let keys = self.node.check_index_name(&v[0]).and_then(|()| {
                    if v[1] == "true" {
                        index_keys(&self.node, &v[2..])
                    } else {
                        Ok(Default::default())
                    }
                });
                let keys = match keys {
                    Ok(keys) => keys,
                    Err(e) => return ui.alert("Create index", &e),
                };
                let name = v[0].clone();
                self.start_job("Creating index", "", move |_, n, _| {
                    Ok(Outcome::Go(Page::Index(n.create_private_index(&name, &keys)?.id), None, "Index created".into()))
                })
            }
            Page::Follow => {
                let (text, light) = (v[0].trim(), v[1] == "true");
                let (id, entry) = match self.link_target(text) {
                    Ok(target) => target.unwrap_or_else(|| (text.into(), None)),
                    Err(e) => return ui.alert("Follow index", &e),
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
                            return ui.alert("Follow index", &e);
                        }
                    }
                    _ => (),
                }
                self.fetch(Target::Text(id, light, entry), None)
            }
            _ => return,
        };
        self.submitted = Some((job, v));
    }

    fn fetch(&mut self, target: Target, approved: Option<String>) -> u64 {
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
            let approved = approved.as_deref();
            let result = match &target {
                Target::Text(id, true, _) => node.fetch_light(id, approved)?,
                Target::Text(id, false, _) => node.fetch(id, approved, progress)?,
                Target::Listed(hit) => node.follow_listed(hit, approved, progress)?,
            };
            match result {
                FetchOutcome::NeedsTrust { signer, .. } => Ok(Outcome::Trust(target, signer)),
                FetchOutcome::Done { index } => {
                    let message = format!("Following {}", index.name);
                    // Stay in the list, where the row now shows that it is followed.
                    Ok(match target {
                        Target::Listed(_) => Outcome::Message(message),
                        Target::Text(.., entry) => Outcome::Go(Page::Index(index.index_id), entry, message),
                    })
                }
            }
        });
        self.active.get_mut(&job).unwrap().index_id = root;
        job
    }

    fn status(&self, ui: &dyn Ui) {
        let text = if let Some((&id, active)) = self.active.iter().next_back() {
            if let Some(held) = self.queue.status(id, None).held {
                ui.status(&format!("{}  ·  {held}", active.name), self.node.peers().len());
                return;
            }
            let extra = active.preservation.map_or_else(
                || active.speed.clone(),
                |(records, chunks)| format!("{records} records  ·  {chunks} chunks"),
            );
            format!("{}  ·  {}  {extra}  {}", active.name, active.status, active.note)
        } else if let Some(e) = &self.offline {
            format!("Offline  ·  {e}")
        } else {
            self.status.clone()
        };
        ui.status(&text, self.node.peers().len());
    }

    pub fn handle(&mut self, event: Event, ui: &dyn Ui) {
        match event {
            Event::Quit => {
                if self.active.is_empty()
                    || ui.confirm(
                        "Quit Nova?",
                        "Work is still in progress. Quitting will interrupt it and stop sharing files.",
                        "Quit",
                    )
                {
                    ui.quit();
                }
                return;
            }
            Event::Go(page) => self.go(ui, page),
            Event::Open(url) => self.open(ui, url),
            Event::Browse(page) => self.show(ui, page),
            Event::Submit(page, values) => self.submit(ui, page, values),
            Event::Prepared(screen) => {
                self.navigation.remember(screen, &self.target);
                return;
            }
            Event::Tick => {
                self.watch_passes(ui);
                if self.target.page == Page::Peers {
                    self.refresh(false);
                }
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
            Event::Relationships(id, text, fields) => {
                if let Some(d) = self.detail.as_ref().filter(|d| d.borrow().id == id) {
                    let mut d = d.borrow_mut();
                    if let Some(text) = text {
                        d.related = text;
                    }
                    d.metadata = fields;
                    drop(d);
                    ui.detail_changed();
                }
                return;
            }
            Event::Listed(id, result) => {
                self.listed(ui, id, result);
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
                    (_, Some(i)) => (&i.name, format!("Version {}\nSigned by {}", i.seq, i.signer)),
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
                match result {
                    Ok(screen) => {
                        self.present(ui, screen);
                        self.find(ui);
                        if let Some(url) = self.link.take() {
                            self.open(ui, url);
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
                    for detail in
                        self.folders.iter().filter(|d| d.borrow().hit.as_ref().is_some_and(|hit| job.within(hit)))
                    {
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
                if self.downloads.get(&id).is_some_and(|job| job.cancel.is_cancelled()) {
                    return;
                }
                let Some(entry) = self.active.get_mut(&id) else { return };
                let map = |a: &Active| a.chart.as_ref().map(|c| c.id());
                let file = |a: &Active| a.folder.as_ref().map(|f| (f.id, f.file.clone()));
                let changed_file = (map(entry).is_some() && map(entry) != map(&active)) || file(entry) != file(&active);
                active.entry = entry.entry.take();
                active.index_id = entry.index_id.take();
                *entry = active;
                let download = self.downloads.contains_key(&id);
                if let (Some(job), Some(folder)) = (self.downloads.get_mut(&id), &entry.folder) {
                    let bar = crate::graph::Bar {
                        chart: entry.chart.clone(),
                        percent: entry.percent.unwrap_or(0),
                        state: Some(DownloadState::InProgress),
                        held: None,
                    };
                    if !job.saved.contains_key(&folder.file) {
                        job.progress.insert(folder.file.clone(), bar.clone());
                        if let Some(detail) =
                            self.detail.as_ref().filter(|d| d.borrow().hit.as_ref().is_some_and(|h| job.within(h)))
                        {
                            if let Some(tree) = detail.borrow_mut().tree_mut() {
                                tree.report(&folder.file, bar);
                            }
                            ui.download_changed();
                        }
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
                    let new = if row.child { entry.child(id, download) } else { Some(entry.row(id, download)) };
                    let Some(mut new) = new else { continue };
                    controls(&mut new, &self.queue, download);
                    new.group = row.group;
                    if new.group.is_some() {
                        new.actions.insert(0, Action::Expand);
                    }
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
            Event::Finished(id, result) => {
                self.queue.remove(id);
                self.active.remove(&id);
                self.submitted.take_if(|(job, _)| *job == id);
                if self.configuring == Some(id) && !matches!(result, Ok(Outcome::Settings(..))) {
                    self.configuring = None;
                }
                if self.downloads.remove(&id).is_some() {
                    self.mark_downloads(ui);
                } else {
                    // It may have changed what is preserved.
                    self.read_shields();
                    if self.current.as_ref().is_some_and(|s| s.searchable()) {
                        self.redraw_downloads(ui);
                    }
                }
                match result {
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
                    Ok(Outcome::Message(msg))=>self.status=msg,
                    Ok(Outcome::Go(page, entry, msg)) => {
                        self.status = msg;
                        self.sought = entry.map(|entry| (page.clone(), entry));
                        self.target = Location { page, ..Default::default() };
                    }
                    Ok(Outcome::Trust(target,signer))=>{
                        if ui.confirm("Trust this signer?", &format!("Check this public key with the publisher. Nova will remember it for future indexes.\n\n{signer}"),"Trust and follow"){
                            self.fetch(target,Some(signer));
                            self.redraw_downloads(ui);
                        }
                    }
                    Ok(Outcome::FirstPublish { index_id, private }) => {
                        self.status = "Published successfully".into();
                        let hint = if private {
                            "This is the permanent index ID. To grant access, share an invite from Index details."
                        } else {
                            "Share this permanent index ID. Followers will receive future updates automatically."
                        };
                        if ui.form("Index published", hint, &[Field::Read(&index_id)], Action::CopyIndexId.label()).is_some() {
                            ui.copy(&index_id);
                            self.status = "Index ID copied".into();
                        }
                    }
                    Err(e) if e == nova_core::DOWNLOAD_CANCELLED => self.status = e,
                    Err(e)=>{self.status="Operation failed".into();ui.alert("Nova",&e);}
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
        let destination = Destination::default();
        if let Some(path) = folder {
            let _ = destination.set(Ok(path));
        }
        let job = DownloadJob {
            key: hit.file.download_key(&hit.index_id),
            folder: hit.file.files.as_ref().map(|f| (hit.index_id.clone(), hit.file.id, f.root.clone())),
            only: only.iter().cloned().collect(),
            destination: destination.clone(),
            cancel: DownloadCancel::new(),
            saved: BTreeMap::new(),
            progress: BTreeMap::new(),
        };
        let token = job.cancel.clone();
        let bus = self.bus.clone();
        let queue = self.queue.clone();
        let priorities = self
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
        let via = if hit.file.root.is_some() || hit.file.is_folder() { "Nova" } else { "Nova pieces" };
        let name = hit.file.name.clone();
        let entry = (hit.clone(), destination.clone());
        let id = self.start_scheduled(&name, via, priorities, move |id, n, report| {
            let folder = destination.get_or_init(|| n.downloads_dir()).clone()?;
            let mut worker = queue.worker(id, token.clone(), bus.clone());
            let paths = n.download_scheduled(
                &hit,
                &only,
                Some(&folder),
                &token,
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
            active.entry = Some(entry);
            if job.folder.is_some() {
                active.kind = Kind::Folder;
            }
        }
        self.downloads.insert(id, job);
        self.mark_downloads(ui);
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
        let (words, rows) = filters::read(&self.target.query, &picks);
        let query = ask(
            ui,
            title,
            "",
            &[Field::Text("Words", &words), Field::Table(Table::Filters, &metadata::encode(&rows), picks.clone())],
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

    /// Preserve an index that you follow, or change or stop that.
    fn preserve(&mut self, ui: &dyn Ui, id: String) {
        use Field::*;
        use Outcome::Message;
        // It can be opened from the sidebar, over the page of another index.
        let name = self.current.as_ref().and_then(|s| Some(s.catalog.followed(&id)?.name.clone()));
        let Some(name) = name else { return };
        let r = match self.node.replication_snapshot() {
            Ok(report) => report,
            Err(error) => return ui.alert(Action::Preserve.label(), &error),
        };
        let previous = r.datasets.iter().find(|x| x.index_id == id);
        let known = previous.is_some();
        let old = previous.map(|x| x.policy.clone()).unwrap_or_default();
        let mut choices = vec!["Apply".into(), "Advanced settings".into()];
        let hint = if let Some(x) = previous {
            choices.push("View health".into());
            if x.policy.group.as_ref().is_some_and(|g| !g.members.is_empty()) {
                let leaving = x.group.as_ref().is_some_and(|g| g.leaving);
                choices.push(if leaving { "Stay in the group" } else { "Prepare to leave the group" }.into());
            }
            choices.push("Stop and reclaim storage".into());
            let health = if x.failed > 0 || x.group.as_ref().is_some_and(|g| g.failed_handoffs > 0) {
                "Needs attention"
            } else if let Some(g) = x.group.as_ref().filter(|g| g.leaving) {
                if x.checked_at > 0 && g.retained_chunks == 0 && g.unchecked == 0 {
                    "Safe to leave"
                } else {
                    "Preparing to leave"
                }
            } else if x.checked_at == 0 {
                "Checking"
            } else if x.limited {
                "At capacity"
            } else if x.group.as_ref().is_some_and(|g| g.below_domains > 0 || g.domains < x.policy.target as usize) {
                "Group below target"
            } else {
                "Active"
            };
            let group =
                x.policy.group.as_ref().map(|g| format!("   ·   {} / {}", g.name, g.domain)).unwrap_or_default();
            format!("{health}{group}   ·   {}%   ·   {} used\n{} / {} records    ·    {} / {} chunks\n{} below target among {} observed",x.percent,size(x.used),x.metadata_held,x.metadata_total,x.chunks_held,x.chunks_total,x.below_target,x.observed)
        } else {
            "Keep verified data available while Nova runs. Enabled bridges may contact external networks for missing content.".into()
        };
        let drives = self.node.preservation_usage().unwrap_or_default();
        let sizes = drives.iter().filter_map(|d| nova_core::drive_size(&d.location.path));
        let scale = crate::limit::Limit::storage(sizes.reduce(u64::saturating_add));
        let budget = scale.show(old.budget);
        let Some(v) = ask(
            ui,
            &format!("{} {name}", if known { "Preserving" } else { "Help preserve" }),
            &hint,
            &[
                Field::Limit("Storage allocation", &budget, &scale),
                Check("Host searchable metadata", old.metadata),
                Check("Host file contents", old.content),
                Check("Prioritize under-replicated data", old.prioritize),
                Check("Automatically follow updates", old.follow),
                Choice("Action", choices),
            ],
            "Continue",
            |v| {
                if matches!(v[5].as_str(), "Apply" | "Advanced settings") {
                    scale.parse(&v[0])?;
                }
                Ok(v.to_vec())
            },
        ) else {
            return;
        };
        if v[5] == "Stop and reclaim storage" {
            if ui.confirm(
                "Stop preserving?",
                "Release volunteer storage. Published files and saved downloads stay on disk.",
                "Stop preserving",
            ) {
                self.job("Reclaiming space", move |n, _| {
                    n.remove_replication(&id)?;
                    Ok(Message("Contribution removed".into()))
                })
            }
            return;
        }
        if v[5] == "Prepare to leave the group" || v[5] == "Stay in the group" {
            let leaving = v[5] != "Stay in the group";
            self.job("Telling the group", move |n, _| {
                n.leave_group(&id, leaving)?;
                Ok(Message(
                    if leaving {
                        "The other members are copying this data. Keep Nova running until the status is Safe to leave."
                    } else {
                        "Staying in the group"
                    }
                    .into(),
                ))
            });
            return;
        }
        if v[5] == "View health" {
            if let Some(x) = previous {
                let group = x.group.as_ref().map(|g| format!(
                    "\nGroup · {} members across {} domains · {} peers agree\n{} below domain target · {} unavailable · {} unchecked\n{} chunks assigned here · {} extras kept\n{} verified handoffs · {} failed checks",
                    g.members, g.domains, g.matching_peers, g.below_domains, g.unavailable, g.unchecked, g.assigned_chunks, g.retained_chunks, g.verified_handoffs, g.failed_handoffs
                )).unwrap_or_default();
                let text=format!("Dataset {}\nVersion {}\n\n{} of {} records    ·    {} of {} chunks\n{} bridge-backed files    ·    {} external-only files\n\nObserved {} records and chunks\n{} below target    ·    {} without peer claims{group}\n{} fetch failures\n{}\n\nThis session across Nova\n{} uploaded    ·    {} downloaded",short(&x.index_id),short(&x.version),x.metadata_held,x.metadata_total,x.chunks_held,x.chunks_total,x.bridged,x.external_only,x.observed,x.below_target,x.no_peer_claims,x.failed,x.last_error.as_deref().unwrap_or(""),size(r.session_sent),size(r.session_received));
                ui.form(
                    "Replication health",
                    "Peer claims may be stale. Observed replicas do not guarantee durability.",
                    &[Read(&text)],
                    "Close",
                );
            }
            return;
        }
        let mut policy = nova_core::replication::Policy {
            metadata: v[1] == "true",
            content: v[2] == "true",
            prioritize: v[3] == "true",
            follow: v[4] == "true",
            ..old
        };
        if v[5] == "Advanced settings" {
            let group = policy.group.as_ref().cloned().unwrap_or_default();
            let target = if known { policy.target.to_string() } else { String::new() };
            let Some(chosen) = ask(ui, "Advanced settings",
                "Leave group fields blank for ordinary replication. Groups mirror metadata and distribute content. Enable both and leave partitions blank. Members must use the same name, target and optional list of peer IDs.",
                &[Text("Partitions · comma-separated hex prefixes",&policy.prefixes.join(", ")),
                  Text("Target replicas · blank for 3, or 4 in a group",&target),
                  Text("Preservation group",&group.name),
                  Text("This server’s failure domain · e.g. building-a",&group.domain),
                  Text("Allowed peer IDs · include yours, separated by commas",&group.members.join(", "))],
                "Apply", |a| {
                    let grouped = a[2..].iter().any(|s| !s.trim().is_empty());
                    let list = |text: &str| -> Vec<String> {
                        text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
                    };
                    let target = match a[1].trim() {
                        "" => nova_core::replication::Policy::default_target(grouped),
                        text => text.parse().map_err(|_| "Enter target replicas as a whole number.")?,
                    };
                    let policy = nova_core::replication::Policy {
                        prefixes: list(&a[0].to_lowercase()),
                        target,
                        group: grouped.then(|| nova_core::replication::PreservationGroup {
                            name: a[2].trim().into(),
                            domain: a[3].trim().into(),
                            members: list(&a[4]),
                        }),
                        ..policy.clone()
                    };
                    policy.validate()?;
                    Ok(policy)
                }) else { return };
            policy = chosen;
        }
        let root = Some(id.clone());
        let (bus, mut begun) = (self.bus.clone(), known);
        let job = self.start_job("Preserving dataset", "Preservation", move |_, n, report| {
            policy.budget = scale.parse(&v[0])?;
            let status = n.replicate_with_progress(&id, policy, |s| {
                // The first copy can take hours. The sidebar shows it from the start.
                if !std::mem::replace(&mut begun, true) {
                    bus.send(Event::Preserving);
                }
                report(
                    Progress {
                        name: name.clone(),
                        via: "Preservation",
                        blocks: None,
                        folder: None,
                        done: s.used,
                        total: s.policy.budget.unwrap_or_default(),
                        position: 1,
                        count: 1,
                    },
                    Some(Kept { records: s.metadata_held, chunks: s.chunks_held, percent: s.percent }),
                )
            })?;
            Ok(Message(format!(
                "{} used · {} records · {} chunks · {} failures",
                size(status.used),
                status.metadata_held,
                status.chunks_held,
                status.failed
            )))
        });
        self.active.get_mut(&job).unwrap().index_id = root;
    }

    fn action(&mut self, ui: &dyn Ui, a: Action, selected: Option<usize>) {
        use Action::*;
        use Field::*;
        use Outcome::Message;
        let Some(s) = self.current.as_ref() else {
            if a == Refresh {
                self.refresh(true);
            }
            return;
        };
        let row = selected.and_then(|i| s.rows.get(i));
        let id = match &s.location.page {
            Page::Index(id) => id.clone(),
            _ => String::new(),
        };
        match a {
            PauseAll | ResumeAll => {
                if selected.is_some() {
                    return;
                }
                self.queue.pause_all(a == PauseAll);
                ui.transfers_paused(a == PauseAll);
                self.mark_downloads(ui);
            }
            Pause | Resume | Priority(_) | FilePriority(_) => {
                let Some(row) = row else { return };
                let Some(job) = row.job else { return };
                let path = row.child.then_some(row.cells[0].as_str());
                self.queue.edit(job, path, a);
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
            Refresh => self.refresh(true),
            About => ui.alert(
                "About Nova",
                &format!(
                    "Nova {}\nPeer-to-peer file sharing\n\nData directory\n{}",
                    env!("CARGO_PKG_VERSION"),
                    self.node.directory().display()
                ),
            ),
            Create => self.go(ui, Page::Create),
            Follow => self.go(ui, Page::Follow),
            Add => {}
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
                let usable = |k: &&nova_core::KeyInfo| i.published.as_ref().is_none_or(|p| p.signer == k.public_key);
                let usable: Vec<_> = s.catalog.keys.iter().filter(usable).collect();
                let choices: Vec<_> = usable.iter().map(|k| k.name.clone()).collect();
                if choices.is_empty() {
                    if i.published.is_some() {
                        ui.alert(
                            "Signing key unavailable",
                            "Import the original key in Settings > Keys to publish the next version.",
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
                let items = if i.file_count == 1 { "1 item".into() } else { format!("all {} items", i.file_count) };
                let node = &self.node;
                if let Some(v) = ask(
                    ui,
                    "Publish index",
                    &format!("Sign and share {items} in “{}”.", i.name),
                    &fields,
                    "Publish",
                    |v| {
                        let key = usable.iter().find(|k| k.name == v[0]);
                        if key.is_some_and(|k| k.protection == nova_core::Protection::Passphrase) {
                            let passphrase = v.get(1).map(|s| s.as_str());
                            keys::wait(ui, || node.check_passphrase(&v[0], passphrase))?;
                        }
                        Ok(Zeroizing::new(v.to_vec()))
                    },
                ) {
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
            Info | Copy | Reveal | Download | DownloadTo(_) | Cancel | Remove | Expand | FollowRow | Open => {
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
                        self.fetch(Target::Listed(hit.into()), None);
                        self.redraw_downloads(ui);
                    }
                    Open => {
                        if let Some(page) = row.page.clone() {
                            self.go(ui, page);
                        }
                    }
                    Expand => {
                        if let Some(id) = row.group.as_ref().map(|g| g.id) {
                            self.expand(ui, id);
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
