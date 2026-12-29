mod selection;
mod sort;
use crate::columns::{FileLists, Header};
use crate::graph::Chart;
use crate::history::{count, date, number};
use crate::preview;
use crate::rows::{transfer_slots, Feed, Rows, Slot};
use nova_core::{
    BlockMap, ChangeKind, DownloadLocation, ExtensionState, FolderProgress, Hit, IndexSummary, KeyInfo, KeyKind,
    KnownIndex, ListedIndex, Nova, Past, PastFolder, SearchMode, StoredKey, Transfer, BITTORRENT,
};
pub use selection::TransferSelection;
pub use sort::{ProgressOrder, Sort};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

/// The folder that a download goes to, once it is known.
pub type Destination = Arc<OnceLock<Result<PathBuf, String>>>;

/// The rows that a file list shows before all matches are counted.
const FIRST: usize = 200;
/// Peers rank this many matches without going through every record.
pub const RANKED: usize = 100;

#[derive(Clone, PartialEq, Default, Debug)]
pub enum Page {
    #[default]
    Library,
    Index(String),
    Transfers,
    Peers,
    Create,
    Follow,
}

impl Page {
    pub fn files(&self) -> bool {
        matches!(self, Self::Library | Self::Index(_))
    }

    pub fn scope(&self) -> Option<&str> {
        if let Self::Index(id) = self {
            Some(id)
        } else {
            None
        }
    }

    pub fn show_empty_state(&self, rows_empty: bool) -> bool {
        rows_empty && *self != Self::Peers
    }

    /// Whether it shows a form instead of a list.
    pub fn has_form(&self) -> bool {
        matches!(self, Self::Create | Self::Follow)
    }
}

/// A row of the sidebar.
#[derive(Clone, PartialEq, Debug)]
pub enum Item {
    Page(Page),
    Caption,
}

impl Item {
    pub fn page(&self) -> Option<&Page> {
        if let Self::Page(page) = self {
            Some(page)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum Priority {
    Low,
    #[default]
    Normal,
    High,
}

impl Priority {
    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Normal => "Normal",
            Self::High => "High",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Action {
    Create,
    Follow,
    /// Follow the index in the selected row.
    FollowRow,
    /// Show the page of the index in the selected row.
    Open,
    Preserve,
    PeerSearch,
    /// Fill in a search field by field.
    AdvancedSearch,
    SearchDetails,
    EditColumns,
    Fields,
    Settings,
    /// Opens a menu of the actions below.
    Add,
    AddFiles,
    AddFolder,
    AddIndex,
    Import,
    CreateTorrent,
    SeedExisting,
    Publish,
    Manage,
    CopyIndexId,
    /// Copy the address of a file, folder or index.
    CopyUrl,
    CopyVersionUrl,
    /// Show the contents beside the page.
    Preview,
    Info,
    Download,
    DownloadTo(usize),
    /// Add the row to one of your indexes, by its local ID.
    AddTo(u64),
    PauseAll,
    ResumeAll,
    Pause,
    Resume,
    Priority(Priority),
    FilePriority(Priority),
    Cancel,
    CancelMove,
    SetLocation,
    DeleteTransfer,
    StopSeeding,
    Remove,
    Unfollow,
    Keygen,
    Copy,
    Reveal,
    Clear,
    About,
}

impl Action {
    pub fn priorities(self) -> Option<Vec<(Self, String)>> {
        let (current, action): (_, fn(Priority) -> Action) = match self {
            Action::Priority(p) => (p, Action::Priority),
            Action::FilePriority(p) => (p, Action::FilePriority),
            _ => return None,
        };
        Some(
            [Priority::High, Priority::Normal, Priority::Low]
                .into_iter()
                .map(|p| {
                    let label = if p == current { format!("✓  {}", p.label()) } else { format!("    {}", p.label()) };
                    (action(p), label)
                })
                .collect(),
        )
    }

    pub const fn label(self) -> &'static str {
        use Action::*;
        match self {
            Create => "Create index",
            Follow => "Follow index",
            FollowRow => "Follow",
            Open => "Open index",
            Preserve => "Preservation",
            PeerSearch => "Peer search",
            AdvancedSearch => "Advanced search",
            SearchDetails => "Search details",
            EditColumns => "Edit columns",
            Fields => "Edit metadata",
            Settings => "Settings",
            Add => "Add",
            AddFiles => "Add files",
            AddFolder => "Add folder",
            AddIndex => "Add index",
            Import => "Import torrents",
            CreateTorrent => "Create torrent…",
            SeedExisting => "Seed existing data…",
            Publish => "Publish",
            Manage => "Index details",
            Unfollow => "Unfollow…",
            CopyIndexId => "Copy index ID",
            CopyUrl => "Copy URL",
            CopyVersionUrl => "Copy version URL",
            Preview => "Preview",
            Info => "Details",
            Download => "Download",
            DownloadTo(_) => "Download to",
            AddTo(_) => "Add to index",
            PauseAll => "Pause all transfers",
            ResumeAll => "Resume all transfers",
            Pause => "Pause transfer",
            Resume => "Resume transfer",
            Priority(_) => "Download priority",
            FilePriority(_) => "File priority",
            Cancel => "Cancel download",
            CancelMove => "Cancel move",
            SetLocation => "Set location…",
            DeleteTransfer => "Delete…",
            StopSeeding => "Stop seeding",
            Remove => "Remove",
            Keygen => "Generate key",
            Copy => "Copy",
            Reveal => "Open folder",
            Clear => "Clear history",
            About => "About Nova",
        }
    }
}

fn is_published_as(index: &IndexSummary, index_id: &str) -> bool {
    index.published.as_ref().is_some_and(|p| p.index_id == index_id)
}

#[derive(PartialEq)]
pub struct Catalog {
    pub own: Vec<IndexSummary>,
    pub followed: Vec<KnownIndex>,
    pub columns: FileLists,
    pub keys: Vec<KeyInfo>,
    pub extensions: Vec<ExtensionState>,
    pub other_locations: Vec<DownloadLocation>,
    /// Indexes that need a key.
    pub locked: HashSet<String>,
    /// Storage-only copies have no readable entries or vocabulary.
    pub unreadable: HashSet<String>,
    /// Peering and encryption keys that can be read, without their secrets.
    pub secrets: Vec<StoredKey>,
    /// Whether a preview was added that shows whole folders.
    pub folder_previews: bool,
}

impl Catalog {
    pub fn read(node: &Nova) -> Result<Self, String> {
        let (own, followed) = (node.indexes()?, node.followed()?);
        let ids = own.iter().map(|i| &i.id).chain(followed.iter().map(|i| &i.index_id));
        let mut locked = HashSet::new();
        let mut unreadable = HashSet::new();
        for id in ids.clone() {
            if let Ok(access) = node.index_access(id) {
                if access.peered || access.encrypted {
                    locked.insert(id.clone());
                }
                if !access.readable {
                    unreadable.insert(id.clone());
                }
            }
        }
        let columns = FileLists::read(node, ids.map(String::as_str), &unreadable);
        let mut secrets = node.all_keys()?;
        secrets.retain(|k| k.kind != KeyKind::Signing && k.readable);
        Ok(Self {
            own,
            followed,
            columns,
            locked,
            unreadable,
            secrets,
            folder_previews: preview::Library::load(node.directory()).shows_folders(),
            keys: node.keys()?,
            extensions: node.extensions()?,
            other_locations: node.download_locations()?.into_iter().skip(1).collect(),
        })
    }

    pub fn download_options(&self) -> Vec<(Action, String)> {
        self.other_locations.iter().enumerate().map(|(i, folder)| (Action::DownloadTo(i), folder.label())).collect()
    }

    fn destinations(&self, fits: impl Fn(&IndexSummary) -> bool) -> Vec<(Action, String)> {
        let twin = |i: &IndexSummary| self.own.iter().any(|o| o.name == i.name && o.id != i.id);
        let name =
            |i: &IndexSummary| if twin(i) { format!("{}  ·  {}", i.name, short(&i.id)) } else { i.name.clone() };
        let action = |i: &IndexSummary| u64::from_str_radix(&i.id, 16).ok().map(Action::AddTo);
        self.own.iter().filter(|i| fits(i)).filter_map(|i| Some((action(i)?, name(i)))).collect()
    }

    /// Your indexes that an entry can be added to. Entries of private and encrypted indexes stay where they are.
    pub fn add_options(&self, hit: &Hit) -> Vec<(Action, String)> {
        if self.locked.contains(&hit.index_id) {
            return vec![];
        }
        let listed = hit.file.index();
        self.destinations(|i| match &listed {
            Some(listed) => i.id != hit.index_id && !is_published_as(i, &listed.index_id),
            // Private and encrypted indexes hold their own copies of files.
            None => i.id != hit.index_id && !self.locked.contains(&i.id),
        })
    }

    /// Search warnings include names only. Never guess between namesakes.
    pub fn unique_index_id(&self, name: &str) -> Option<&str> {
        let mut ids = self
            .own
            .iter()
            .filter(|i| i.name == name)
            .map(|i| i.published.as_ref().map(|p| p.index_id.as_str()))
            .chain(self.followed.iter().filter(|i| i.name == name).map(|i| Some(i.index_id.as_str())));
        let root = ids.next()??;
        ids.all(|id| id == Some(root)).then_some(root)
    }

    /// The keys a new index can use, by ID. The first one stands for a new key.
    pub fn key_options(&self, kind: KeyKind) -> Vec<(String, String)> {
        let keys = self.secrets.iter().filter(|k| k.kind == kind);
        let new = (String::new(), "Generate new key".into());
        std::iter::once(new).chain(keys.map(|k| (k.id.clone(), k.title()))).collect()
    }

    /// Core search warnings are also used as plain text in the CLI. Match the
    /// longest known index name so punctuation in a name cannot split a cell.
    pub fn warning_cells(&self, message: &str) -> [String; 2] {
        let names = self.own.iter().map(|i| &i.name).chain(self.followed.iter().map(|i| &i.name));
        names
            .filter_map(|name| {
                let rest = message.strip_prefix(name)?;
                let warning = rest.strip_prefix(" · ").or_else(|| rest.strip_prefix(": "))?;
                Some((name, warning))
            })
            .max_by_key(|(name, _)| name.len())
            .map_or_else(|| [String::new(), message.into()], |(name, text)| [name.clone(), text.into()])
    }

    /// What the menu of a page in the sidebar offers besides [`Self::add_page_options`].
    pub fn page_actions(&self, page: &Page, transfers_paused: bool) -> &'static [Action] {
        match page {
            Page::Transfers if transfers_paused => &[Action::ResumeAll],
            Page::Transfers => &[Action::PauseAll],
            Page::Index(id) if self.index_id(id).is_none() => &[Action::Manage],
            Page::Index(id) if self.own(id).is_some() => &[Action::Manage, Action::CopyUrl],
            Page::Index(_) => &[Action::Manage, Action::Preserve, Action::CopyUrl, Action::Unfollow],
            _ => &[],
        }
    }

    /// Your indexes that a whole index can be added to.
    pub fn add_page_options(&self, page: &Page) -> Vec<(Action, String)> {
        match page {
            Page::Index(id) if !self.locked.contains(id) && self.version(id).is_some() => {
                self.destinations(|i| i.id != *id && !is_published_as(i, id))
            }
            _ => vec![],
        }
    }

    pub fn own(&self, id: &str) -> Option<&IndexSummary> {
        self.own.iter().find(|i| i.id == id)
    }
    pub fn followed(&self, id: &str) -> Option<&KnownIndex> {
        self.followed.iter().find(|i| i.index_id == id)
    }
    /// The page of a listed index that is yours or that you follow, by its permanent ID.
    pub fn page(&self, index_id: &str) -> Option<Page> {
        let own = self.own.iter().find(|i| is_published_as(i, index_id));
        own.map(|i| &i.id).or_else(|| self.followed(index_id).map(|k| &k.index_id)).cloned().map(Page::Index)
    }
    /// An owned page uses a local editing ID, a followed page already uses the root.
    pub fn index_id(&self, page: &str) -> Option<&str> {
        self.own(page)
            .and_then(|i| i.published.as_ref())
            .map(|p| p.index_id.as_str())
            .or_else(|| self.followed(page).map(|k| k.index_id.as_str()))
    }

    pub fn version(&self, id: &str) -> Option<&str> {
        self.own(id)
            .and_then(|i| i.published.as_ref())
            .map(|p| p.id.as_str())
            .or_else(|| self.followed(id).map(|k| k.version.as_str()))
    }
    pub fn bridge(&self) -> bool {
        self.extensions.iter().any(|e| e.id == BITTORRENT && e.enabled)
    }

    pub fn is_locked(&self, page: &Page) -> bool {
        matches!(page, Page::Index(id) if self.locked.contains(id))
    }

    pub fn navigation(&self) -> Vec<(Item, String)> {
        let mut items = vec![
            (Item::Page(Page::Library), "All files".into()),
            (Item::Page(Page::Transfers), "Transfers".into()),
            (Item::Page(Page::Peers), "Peers".into()),
            (Item::Page(Page::Create), Action::Create.label().into()),
            (Item::Page(Page::Follow), Action::Follow.label().into()),
        ];
        for (caption, indexes) in [
            ("My indexes", self.own.iter().map(|i| (&i.id, &i.name)).collect::<Vec<_>>()),
            ("Following", self.followed.iter().map(|i| (&i.index_id, &i.name)).collect()),
        ] {
            if !indexes.is_empty() {
                items.push((Item::Caption, caption.to_uppercase()));
                for (id, name) in indexes {
                    items.push((Item::Page(Page::Index(id.clone())), name.clone()));
                }
            }
        }
        items
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DownloadState {
    InProgress,
    /// On its way to another folder.
    Moving,
    Complete,
}

/// The icon in front of a name.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Kind {
    #[default]
    File,
    Folder,
    Index,
    Peer,
}

pub const PROGRESS: usize = 4;

/// The status of files on their way to another folder.
pub const MOVING: &str = "Moving";

/// Transfer progress in tenths of a percent. Round once, before sorting or drawing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Percent(u16);

impl Percent {
    pub const FULL: Self = Self(1000);

    pub fn of(done: u64, total: u64) -> Self {
        if done >= total {
            return Self::FULL;
        }
        let total = u128::from(total);
        Self(((u128::from(done) * 1000 + total / 2) / total) as u16)
    }

    pub fn whole(value: u8) -> Self {
        Self::from_parts(value, 0)
    }

    pub fn from_parts(whole: u8, decimal: u8) -> Self {
        Self((u16::from(whole) * 10 + u16::from(decimal.min(9))).min(1000))
    }

    pub fn tenths(self) -> u16 {
        self.0
    }
}

impl std::fmt::Display for Percent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}%", self.0 / 10, self.0 % 10)
    }
}

pub fn percent(cell: &str) -> Option<Percent> {
    let value = cell.strip_suffix('%')?;
    let (whole, decimal) = value.split_once('.').unwrap_or((value, "0"));
    let [digit @ b'0'..=b'9'] = decimal.as_bytes() else { return None };
    let n = u16::from(whole.parse::<u8>().ok()?) * 10 + u16::from(digit - b'0');
    (n <= 1000).then_some(Percent(n))
}

pub fn share(done: u64, total: u64) -> String {
    Percent::of(done, total).to_string()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetworkStatus {
    pub peers: usize,
    pub down: u64,
    pub up: u64,
}

impl NetworkStatus {
    pub fn from_peers(peers: &[nova_core::Peer]) -> Self {
        let mut status = Self { peers: peers.len(), ..Self::default() };
        for peer in peers {
            status.down = status.down.saturating_add(peer.download_rate);
            status.up = status.up.saturating_add(peer.upload_rate);
        }
        status
    }

    pub fn online(self) -> String {
        format!("{} {} online", self.peers, if self.peers == 1 { "peer" } else { "peers" })
    }

    pub fn tooltip(self) -> String {
        format!("Nova · {}\nDownload: {}/s   Upload: {}/s", self.online(), size(self.down), size(self.up))
    }
}

#[derive(Clone, Default)]
pub struct Row {
    pub cells: [String; 5],
    /// Additional cells for transfers, peers, or selected metadata fields.
    pub metrics: Vec<String>,
    /// Transfer values before rounding and formatting.
    pub amount: u64,
    pub total: Option<u64>,
    pub rate: u64,
    pub eta: Option<u64>,
    pub preservation: Option<(u64, u64)>,
    pub history_id: Option<i64>,
    pub external: Option<nova_core::live::Snapshot>,
    pub kind: Kind,
    pub folder_id: Option<i64>,
    pub details: String,
    pub copy: String,
    pub actions: Vec<Action>,
    pub file: Option<Hit>,
    /// What a transfer is of. A file of a folder has the whole folder.
    pub entry: Option<Hit>,
    pub chart: Chart,
    /// How the last download went. Empty if there was none.
    pub facts: Vec<[String; 2]>,
    pub job: Option<u64>,
    pub held: Option<&'static str>,
    pub saved: Option<PathBuf>,
    /// The page of the listed index in this row, once it is in the library.
    pub page: Option<Page>,
    /// New or changed since the last published version of your index.
    pub unpublished: Option<String>,
}

/// The background of what is selected, in the sidebar too.
pub const SELECTED: u32 = 0x84adfb;

/// The background of a row, as red, green and blue.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Tone {
    #[default]
    Plain,
    Green,
    Amber,
    Red,
}

impl Tone {
    /// Normal, below the pointer and selected.
    pub const fn colors(self) -> [u32; 3] {
        match self {
            Tone::Plain => [0xffffff, 0xebf4ff, SELECTED],
            Tone::Green => [0xddf6e8, 0xcaf1db, 0x62c795],
            Tone::Amber => [0xfff3d6, 0xffebbd, 0xe9a823],
            Tone::Red => [0xfde8e8, 0xfbdada, 0xe48484],
        }
    }
}

/// What a row stands for. A menu opened on it can outlive the list it was in.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RowKey {
    Job(u64),
    Folder(i64),
    History(i64),
    Entry(String, i64),
    Other(String),
}

/// Find a selected row again after the list changed. The next one takes the place of a removed row.
pub fn find_again(old: &Rows, selected: Option<usize>, new: &Rows) -> Option<usize> {
    let i = selected?;
    old.get(i).and_then(|row| new.position(&row.key())).or(Some(i).filter(|i| *i < new.len()))
}

impl Row {
    pub fn activation(&self, files: bool) -> Option<Action> {
        default_action(files, &self.actions).filter(|_| self.folder_id.is_none())
    }

    pub fn cell(&self, i: usize) -> &str {
        if i < self.cells.len() {
            &self.cells[i]
        } else {
            self.metrics.get(i - self.cells.len()).map_or("", String::as_str)
        }
    }

    /// Whether both rows look and act alike.
    pub fn same(&self, other: &Self) -> bool {
        self.external == other.external
            && self.cells == other.cells
            && self.metrics == other.metrics
            && self.kind == other.kind
            && self.folder_id == other.folder_id
            && self.actions == other.actions
            && self.job == other.job
            && self.held == other.held
            && self.saved == other.saved
            && self.page == other.page
            && self.unpublished == other.unpublished
            && (self.job.is_some() || self.facts == other.facts)
            && match (&self.chart, &other.chart) {
                (Some(x), Some(y)) => Arc::ptr_eq(x, y) || (self.job.is_none() && x.id() == y.id()),
                (None, None) => true,
                _ => false,
            }
    }

    /// Take over how a running download stands.
    pub fn follow(&mut self, running: Row) {
        (self.chart, self.facts, self.held) = (running.chart, running.facts, running.held);
    }

    pub fn observes(&self, hit: &Hit) -> bool {
        self.entry.as_ref().is_some_and(|e| {
            e.index_id == hit.index_id
                && e.file.id == hit.file.id
                && e.file.download_key(&e.index_id) == hit.file.download_key(&hit.index_id)
        })
    }

    pub fn observe(&mut self, live: &Row) {
        self.external.clone_from(&live.external);
        self.cells[PROGRESS].clone_from(&live.cells[PROGRESS]);
        self.chart.clone_from(&live.chart);
        self.facts.clone_from(&live.facts);
        self.actions.retain(|a| *a != Action::Download);
    }

    pub fn progress_bar(&self) -> Option<crate::graph::Bar> {
        let chart = self.chart.clone().filter(|map| {
            self.kind == Kind::File
                && (self.job.is_some()
                    || self.file.is_none()
                    || self.saved.is_some() == (map.counts().remaining() == 0))
        });
        let percent = percent(&self.cells[PROGRESS]).or_else(|| {
            if self.kind != Kind::File || self.file.is_none() {
                return None;
            }
            // Only what a download left behind has a bar.
            let counts = chart.as_ref()?.counts();
            (counts.downloaded > 0).then(|| Percent::of(counts.downloaded, counts.total.max(1)))
        })?;
        Some(crate::graph::Bar { percent, chart, held: self.held, state: self.download_state() })
    }

    pub fn is_moving(&self) -> bool {
        self.actions.contains(&Action::CancelMove)
    }

    /// Show how far a move is, in place of how this was downloaded.
    fn set_move(&mut self, job: u64, active: &Active) {
        let eta = active.eta.map(duration).unwrap_or_default();
        self.cells[1].clone_from(&active.status);
        self.cells[PROGRESS] = active.progress();
        if self.cells[2].is_empty() {
            self.cells[2] = downloaded("", active.amount, active.total.unwrap_or_default());
        }
        self.facts.retain(|[name, _]| !matches!(name.as_str(), "Status" | "Speed" | "Time left"));
        let now = facts(&[("Status", &active.status), ("Speed", &active.speed), ("Time left", &eta)]);
        self.facts.splice(0..0, now);
        self.details = transfer_details(&self.cells[0], &self.facts);
        self.metrics = vec![active.speed.clone(), eta];
        (self.rate, self.eta) = (active.rate, active.eta);
        (self.chart, self.held, self.job) = (None, None, Some(job));
        self.actions.retain(|a| *a == Action::Reveal);
        self.actions.push(Action::CancelMove);
    }

    /// The block map and transfer details for this entry.
    pub fn download(&self) -> Option<crate::detail::Transfer> {
        (!self.facts.is_empty())
            .then(|| crate::detail::Transfer { chart: self.chart.clone(), facts: self.facts.clone() })
    }

    /// The actions with a button beside the pane's tabs. Download has its own above the list,
    /// and Open folder and Preview are only in the menu of the row.
    pub fn bar(&self) -> impl Iterator<Item = Action> + '_ {
        // Only entries in My Indexes offer Fields. Keep their file and folder
        // actions in the row menu, including while a download is running.
        let menu_only = matches!(self.kind, Kind::File | Kind::Folder) && self.actions.contains(&Action::Fields);
        self.actions.iter().copied().filter(move |a| {
            if menu_only {
                return false;
            }
            if self.job.is_some() {
                return matches!(a, Action::Pause | Action::Resume | Action::Cancel | Action::CancelMove);
            }
            !matches!(
                a,
                Action::Reveal
                    | Action::Preview
                    | Action::Download
                    | Action::CopyUrl
                    | Action::CopyVersionUrl
                    | Action::SetLocation
                    | Action::DeleteTransfer
            )
        })
    }

    pub fn key(&self) -> RowKey {
        match (&self.file, self.job, self.folder_id) {
            (Some(hit), ..) => RowKey::Entry(hit.index_id.clone(), hit.file.id as i64),
            // A finished transfer stays the same one while it moves.
            (_, Some(job), _) if self.saved.is_none() => RowKey::Job(job),
            (.., Some(group)) => RowKey::Folder(group),
            _ if self.kind == Kind::Peer => RowKey::Other(format!("{} {}", self.cells[0], self.copy)),
            _ => self.history_id.map(RowKey::History).unwrap_or_else(|| RowKey::Other(self.details.clone())),
        }
    }

    /// A finished transfer is the normal state in Transfers, so only file lists have tones.
    pub fn tone(&self) -> Tone {
        if self.unpublished.is_some() {
            Tone::Amber
        } else if self.file.is_some() && self.download_state().is_some() {
            Tone::Green
        } else {
            Tone::Plain
        }
    }

    pub fn download_state(&self) -> Option<DownloadState> {
        if self.is_moving() {
            Some(DownloadState::Moving)
        } else if self.job.is_some() || self.external.is_some() {
            Some(DownloadState::InProgress)
        } else {
            // A partial transfer can round to 100.0%.
            let done = self.page.is_some()
                || (percent(&self.cells[PROGRESS]) == Some(Percent::FULL)
                    && self.total.is_none_or(|total| self.amount >= total));
            done.then_some(DownloadState::Complete)
        }
    }

    /// Offer to end seeding, after what is done with the file itself.
    fn seed(&mut self) {
        // A partially seeded folder can still have more files to add.
        if self.kind == Kind::File {
            self.actions.retain(|a| *a != Action::SeedExisting);
        }
        let own = |a: &Action| matches!(a, Action::Reveal | Action::Download | Action::Preview);
        let at = self.actions.iter().take_while(|a| own(a)).count();
        self.actions.insert(at, Action::StopSeeding);
    }

    pub fn set_download(&mut self, job: Option<u64>, saved: Option<PathBuf>, progress: &str) {
        let Some(hit) = &self.file else { return };
        let seeded = job.is_none() && self.actions.contains(&Action::StopSeeding);
        self.actions = file_actions(
            hit,
            self.actions.contains(&Action::Remove),
            job.is_some(),
            saved.is_some(),
            self.actions.contains(&Action::CopyUrl),
            self.actions.contains(&Action::Preview),
        );
        if seeded {
            self.seed();
        }
        self.cells[PROGRESS] = match (job, &saved) {
            (Some(_), _) if progress.is_empty() => Percent::default().to_string(),
            (Some(_), _) => progress.into(),
            (None, Some(_)) => Percent::FULL.to_string(),
            (None, None) => String::new(),
        };
        self.held = None;
        self.job = job;
        self.saved = saved;
    }
}

fn file_actions(hit: &Hit, own: bool, downloading: bool, saved: bool, published: bool, preview: bool) -> Vec<Action> {
    use Action::*;
    let mut actions = vec![];
    if downloading || saved {
        actions.push(Reveal);
    }
    if downloading {
        actions.push(Cancel);
    } else if !saved && (hit.file.is_folder() || hit.file.root.is_some() || torrent_kind(&hit.file).is_some()) {
        actions.push(Download);
    }
    if !downloading && torrent_kind(&hit.file).is_some() && hit.file.path.is_none() {
        actions.push(SeedExisting);
    }
    if preview {
        actions.push(Preview);
    }
    if published {
        actions.extend([CopyUrl, CopyVersionUrl]);
    }
    if own {
        actions.extend([Fields, Remove]);
    }
    actions
}

/// What a double click does. Files open where they were saved and never start a download.
/// Indexes open once they are in the library.
pub fn default_action(files: bool, actions: &[Action]) -> Option<Action> {
    actions.iter().copied().find(|&a| {
        !matches!(a, Action::CopyUrl | Action::CopyVersionUrl | Action::SetLocation | Action::DeleteTransfer)
            && (!files || matches!(a, Action::Reveal | Action::Open))
    })
}

#[derive(Clone, Default, PartialEq)]
pub struct Location {
    pub page: Page,
    pub query: String,
    pub remote: Option<SearchMode>,
    pub sort: Option<Sort>,
}

impl Location {
    /// Everything on the page, without a search.
    pub fn is_whole(&self) -> bool {
        self.query.is_empty() && self.remote.is_none()
    }
}

/// The matches of a file list.
pub struct All {
    pub rows: Rows,
    pub more: bool,
    pub capped: bool,
    warnings: Vec<String>,
    coverage: Vec<nova_core::Coverage>,
}

pub struct Screen {
    pub warnings: Vec<String>,
    pub catalog: Arc<Catalog>,
    pub location: Location,
    pub title: String,
    pub subtitle: String,
    pub buttons: Vec<Action>,
    pub columns: Vec<Header>,
    pub rows: Rows,
    /// Finished transfers, in order.
    pub past: Vec<Past>,
    history_keys: std::collections::HashMap<Past, sort::Value>,
    pub empty: (&'static str, &'static str),
    /// More matches are still to be found.
    pub more: bool,
    /// There are more matches than can be listed.
    pub capped: bool,
    pub config: Option<nova_core::protocol::Config>,
    pub adding: Vec<Action>,
    /// The button that stands out, if it is not the first.
    pub main: Option<Action>,
    /// Your index is as it was last published.
    pub unchanged: bool,
}

pub fn size(n: u64) -> String {
    let mut value = n as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB"] {
        if value < 1024.0 {
            return if unit == "B" { format!("{n} B") } else { format!("{value:.1} {unit}") };
        }
        value /= 1024.0;
    }
    format!("{value:.1} PiB")
}

pub fn downloaded(via: &str, done: u64, total: u64) -> String {
    match via {
        "Index" => format!("{done} / {}", files(total)),
        "Preservation" if total == 0 => format!("{} used", size(done)),
        _ => format!("{} / {}", size(done), size(total)),
    }
}

fn files(n: u64) -> String {
    format!("{n} {}", if n == 1 { "file" } else { "files" })
}

pub fn duration(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds} s"),
        60..3600 => format!("{} min {} s", seconds / 60, seconds % 60),
        _ => format!("{} h {} min", seconds / 3600, seconds / 60 % 60),
    }
}

pub fn short(s: &str) -> &str {
    s.get(..12).unwrap_or(s)
}

pub(crate) fn torrent_kind(file: &nova_core::FileEntry) -> Option<&str> {
    let source = file.source.as_ref()?;
    if source["kind"] == "usenet" || source["kind"] == "mirrors" {
        let infohash = source["mirrors"]["torrent"]["infohash"].as_array()?;
        return Some(if infohash.len() == 32 { "torrent_v2" } else { "torrent" });
    }
    source.get("kind")?.as_str().filter(|k| matches!(*k, "torrent" | "torrent_v2"))
}

fn index_row(hit: Hit, index: ListedIndex, own: bool, page: Option<Page>, published: bool) -> Row {
    let f = &hit.file;
    let details = format!(
        "{}\nIndex  ·  Entry {} of {}\n\nIndex ID\n{}\n\nVersion\n{}\n",
        f.name, f.id, hit.index_name, index.index_id, index.version
    );
    let mut actions = vec![if page.is_some() { Action::Open } else { Action::FollowRow }, Action::CopyUrl];
    if published {
        actions.push(Action::CopyVersionUrl);
    }
    if own {
        actions.extend([Action::Fields, Action::Remove]);
    }
    Row {
        cells: [f.name.clone(), hit.index_name.clone(), String::new(), "Index".into(), String::new()],
        kind: Kind::Index,
        details,
        copy: index.index_id,
        actions,
        file: Some(hit),
        page,
        ..Default::default()
    }
}

/// What the details of a file or folder say.
pub fn entry_details(hit: &Hit) -> String {
    let f = &hit.file;
    let mut details =
        format!("{}\n{}  ·  {} bytes  ·  File {}\nIndex  {}\n", f.name, hit.index_name, f.size, f.id, hit.index_id);
    if let Some(list) = &f.files {
        details.push_str(&format!("\nFolder  ·  {}\nFile list  {}\n", files(list.count), list.root));
    }
    if let Some(root) = &f.root {
        details.push_str(&format!("\nBLAKE3\n{root}\n"));
    }
    if let Some(source) = &f.source {
        details.push_str(&format!("\nSource\n{source:#}\n"));
    }
    details
}

fn file_row(hit: Hit, own: bool, cat: &Catalog, saved: Option<PathBuf>) -> Row {
    if let Some(index) = hit.file.index() {
        let page = cat.page(&index.index_id);
        let published = cat.version(&hit.index_id).is_some();
        return index_row(hit, index, own, page, published);
    }
    let source = file_source(&hit.file, cat);
    let f = &hit.file;
    let copy = f
        .root
        .clone()
        .or_else(|| f.source.as_ref()?.get("infohash")?.as_str().map(String::from))
        .unwrap_or_else(|| f.name.clone());
    Row {
        cells: [
            f.name.clone(),
            hit.index_name.clone(),
            size(f.size),
            source,
            if saved.is_some() { Percent::FULL.to_string() } else { String::new() },
        ],
        kind: if f.is_folder() { Kind::Folder } else { Kind::File },
        details: entry_details(&hit),
        copy,
        actions: file_actions(
            &hit,
            own,
            false,
            saved.is_some(),
            cat.index_id(&hit.index_id).is_some(),
            !f.is_folder() || cat.folder_previews,
        ),
        file: Some(hit),
        saved,
        ..Default::default()
    }
}

fn file_source(f: &nova_core::FileEntry, cat: &Catalog) -> String {
    let bridge = cat.bridge();
    let kind = torrent_kind(f);
    let torrent = kind.is_some();
    let mut sources = Vec::new();
    if f.root.is_some() || f.is_folder() {
        sources.push("Nova");
    } else if torrent {
        sources.push("Nova pieces");
    }
    if torrent {
        sources.push(match (kind, bridge) {
            (Some("torrent_v2"), true) => "BitTorrent v2",
            (Some("torrent_v2"), false) => "BitTorrent v2 (off)",
            (_, true) => "BitTorrent",
            (_, false) => "BitTorrent (off)",
        });
    }
    let mirror_names: Vec<_> = f
        .mirror_bridges()
        .into_iter()
        .filter_map(|id| {
            let ext = cat.extensions.iter().find(|e| e.id == id)?;
            let label = if id == nova_core::USENET { "Usenet" } else { ext.name };
            Some(if ext.enabled { label.to_owned() } else { format!("{label} (off)") })
        })
        .collect();
    sources.extend(mirror_names.iter().map(String::as_str));
    if sources.is_empty() {
        sources.push("Unknown");
    }
    sources.join(" + ")
}

/// The rows of these entries. One that is gone is blank.
pub fn file_rows(node: &Nova, cat: &Catalog, scope: Option<&str>, hits: Vec<Option<Hit>>) -> Vec<Arc<Row>> {
    let metadata = cat.columns.get(scope).cells(node, &hits);
    build_file_rows(node, cat, scope, hits, metadata)
}

fn build_file_rows(
    node: &Nova,
    cat: &Catalog,
    scope: Option<&str>,
    hits: Vec<Option<Hit>>,
    metadata: Vec<Vec<String>>,
) -> Vec<Arc<Row>> {
    let own = scope.and_then(|id| cat.own(id));
    let mut metadata = metadata.into_iter();
    let known: Vec<_> = hits.iter().flatten().cloned().collect();
    let saved = node.download_paths(&known).unwrap_or_else(|error| {
        eprintln!("Download locations: {error}");
        vec![None; known.len()]
    });
    let open = own.map(|own| {
        let ids: Vec<_> = known.iter().map(|hit| hit.file.id).collect();
        node.unpublished_among(&own.id, &ids).unwrap_or_else(|error| {
            eprintln!("Unpublished changes: {error}");
            Default::default()
        })
    });
    let mut seeded = node
        .are_seeded(&known)
        .unwrap_or_else(|error| {
            eprintln!("Seeding: {error}");
            vec![]
        })
        .into_iter();
    let mut past = node
        .last_transfers(&known)
        .unwrap_or_else(|error| {
            eprintln!("Transfer history: {error}");
            vec![]
        })
        .into_iter();
    let external = external_rows(node.directory());
    let mut saved = saved.into_iter();
    let row = |hit: Option<Hit>| {
        let metrics = metadata.next().unwrap_or_default();
        let Some(hit) = hit else { return Row::default() };
        let (id, added) = (hit.file.id, hit.file.added_at);
        let live = external.iter().find(|r| r.observes(&hit));
        let mut row = file_row(hit, own.is_some(), cat, saved.next().flatten());
        row.metrics = metrics;
        if let Some(past) = past.next().flatten() {
            let past = past_row(past, Slot::Folder(0));
            if row.kind == Kind::Folder
                && row.saved.is_none()
                && past.amount > 0
                && past.total.is_some_and(|size| past.amount < size)
            {
                row.cells[PROGRESS].clone_from(&past.cells[PROGRESS]);
                row.amount = past.amount;
                row.total = past.total;
            }
            (row.chart, row.facts) = (past.chart, past.facts);
        } else if let Some((path, hit)) = row.saved.as_ref().zip(row.file.as_ref()) {
            // The history was cleared, or this device had the files already.
            let (id, size) = (hit.file.id as i64, hit.file.size);
            row.facts = facts(&[("Status", "Complete"), ("Destination", &path.display().to_string())]);
            row.chart = whole_chart(id, size, size);
        }
        if let Some(live) = live {
            row.observe(live);
        }
        if seeded.next() == Some(true) {
            row.seed();
            row.facts.push(["Seeding".into(), "Yes".into()]);
        }
        if scope.is_some() {
            row.cells[1] = date(added);
        }
        if let Some((own, kind)) = own.zip(open.as_ref().and_then(|open| open.get(&id))) {
            if *kind == ChangeKind::Added {
                row.actions.retain(|a| {
                    !matches!(a, Action::CopyVersionUrl) && (*a != Action::CopyUrl || row.kind == Kind::Index)
                });
            }
            let note = match (&own.published, kind) {
                (Some(p), ChangeKind::Changed) => format!("\nChanged since version {}\n", p.seq),
                _ => "\nNot published yet\n".into(),
            };
            row.unpublished = Some(note.trim().to_owned());
            row.details = row.details.replacen('\n', &note, 1);
        }
        row
    };
    hits.into_iter().map(row).map(Arc::new).collect()
}

/// CLI transfers are observable but their controls belong to the initiating process.
pub fn external_rows(dir: &std::path::Path) -> Vec<Row> {
    nova_core::live::downloads(dir)
        .into_iter()
        .map(|(hit, p)| {
            let active = Active {
                name: hit.file.name.clone(),
                status: "Downloading".into(),
                via: p.via.clone(),
                amount: p.done,
                total: Some(p.total),
                percent: Some(Percent::of(p.done, p.total)),
                kind: if p.folder.is_some() { Kind::Folder } else { Kind::File },
                folder: p.folder.clone(),
                ..Default::default()
            };
            let mut row = active.row(0, false);
            row.job = None;
            row.entry = Some(hit);
            row.external = Some(p);
            row
        })
        .collect()
}

#[derive(Clone, Default)]
pub struct Active {
    pub name: String,
    pub index_id: Option<String>,
    pub status: String,
    pub speed: String,
    pub rate: u64,
    pub amount: u64,
    pub eta: Option<u64>,
    /// Metadata entries and file chunks that are preserved.
    pub preservation: Option<(u64, u64)>,
    pub via: String,
    /// Shown in the status bar.
    pub note: String,
    pub total: Option<u64>,
    pub percent: Option<Percent>,
    pub kind: Kind,
    pub folder: Option<FolderProgress>,
    pub chart: Chart,
    /// What a download is of, and the folder it goes to once that is known.
    pub entry: Option<(Hit, Destination)>,
    /// The row of what is moved to another folder, as it was before.
    pub moving: Option<Arc<Row>>,
}

impl Active {
    pub fn progress_value(&self) -> Option<Percent> {
        self.folder.as_ref().map(|f| Percent::of(f.done, f.total)).or(self.percent)
    }

    pub fn progress(&self) -> String {
        self.progress_value().map(|p| p.to_string()).unwrap_or_default()
    }

    pub fn received(&self) -> u64 {
        self.folder.as_ref().map_or(self.amount, |f| f.done)
    }

    pub fn row(&self, job: u64, download: bool) -> Row {
        if let Some(row) = &self.moving {
            let mut row = Row::clone(row);
            row.set_move(job, self);
            return row;
        }
        let (name, total, chart) = match &self.folder {
            None => (self.name.clone(), self.total, self.chart.clone()),
            Some(f) => (f.name.clone(), Some(f.total), whole_chart(f.id, f.total, f.done)),
        };
        let size = total.map(|n| downloaded(&self.via, self.received(), n)).unwrap_or_default();
        let actions = if download {
            vec![Action::Reveal, Action::SetLocation, Action::Cancel, Action::DeleteTransfer]
        } else if self.index_id.is_some() {
            vec![Action::CopyUrl]
        } else {
            vec![]
        };
        let place = self.entry.as_ref().and_then(|(_, place)| place.get()?.as_ref().ok());
        let eta = self.eta.map(duration).unwrap_or_default();
        let facts = facts(&[
            ("Status", &self.status),
            ("Speed", &self.speed),
            ("Time left", &eta),
            ("Via", &self.via),
            ("Destination", &place.map(|p| p.display().to_string()).unwrap_or_default()),
        ]);
        let mut metrics = vec![self.speed.clone(), eta];
        if let Some((entries, chunks)) = self.preservation {
            metrics.extend([number(entries), number(chunks)]);
        }
        Row {
            cells: [name.clone(), self.status.clone(), size, self.via.clone(), self.progress()],
            metrics,
            amount: self.received(),
            total,
            rate: self.rate,
            eta: self.eta,
            preservation: self.preservation,
            kind: self.kind,
            details: self.status.clone(),
            copy: self.index_id.clone().unwrap_or(name),
            actions,
            chart,
            facts,
            entry: self.entry.as_ref().map(|(hit, _)| hit.clone()),
            folder_id: self.folder.as_ref().map(|f| f.id),
            job: Some(job),
            ..Default::default()
        }
    }
}

/// Transfer status, destination and error text for Details.
fn facts(parts: &[(&str, &str)]) -> Vec<[String; 2]> {
    parts.iter().filter(|(_, v)| !v.is_empty()).map(|&(k, v)| [k.into(), v.into()]).collect()
}

fn transfer_details(name: &str, facts: &[[String; 2]]) -> String {
    let lines = facts.iter().map(|[k, v]| format!("{k}  {v}")).collect::<Vec<_>>();
    format!("{name}\n{}", lines.join("\n"))
}

fn whole_chart(id: i64, size: u64, done: u64) -> Chart {
    Some(Arc::new(BlockMap::folder(id, size, done)))
}

pub fn past_row(past: Result<Transfer, PastFolder>, slot: Slot) -> Row {
    match past {
        Ok(transfer) => {
            let mut row = transfer_row(transfer);
            if let Slot::File(id) = slot {
                row.history_id = Some(id);
            }
            row
        }
        Err(folder) => folder_row(folder),
    }
}

fn folder_row(past: PastFolder) -> Row {
    let PastFolder { folder, done, failed, cancelled, via, finished, entry } = past;
    let status = if cancelled {
        "Cancelled".into()
    } else if failed > 0 {
        format!("{failed} failed")
    } else if done < folder.size {
        "Interrupted".into()
    } else {
        "Complete".into()
    };
    let path = folder.path.display().to_string();
    let (amount, via) = (downloaded("", done, folder.size), via.join(" + "));
    let facts = facts(&[("Status", &status), ("Via", &via), ("Finished", &date(finished)), ("Destination", &path)]);
    Row {
        cells: [folder.name.clone(), status, amount, via, share(done, folder.size)],
        amount: done,
        total: Some(folder.size),
        kind: Kind::Folder,
        details: transfer_details(&folder.name, &facts),
        copy: path,
        facts,
        entry,
        actions: vec![Action::Reveal, Action::SetLocation, Action::DeleteTransfer],
        chart: whole_chart(folder.id, folder.size, done),
        saved: Some(folder.path),
        folder_id: Some(folder.id),
        ..Default::default()
    }
}

fn transfer_row(t: Transfer) -> Row {
    let index = t.via == "Index";
    let total = if index { files(t.size) } else { size(t.size) };
    let mut actions = vec![];
    let status = match t.error.as_deref() {
        Some(nova_core::DOWNLOAD_CANCELLED) => "Cancelled",
        Some(_) => "Failed",
        None => "Complete",
    };
    let copy = if let Some(root) = t.index_id {
        actions.push(Action::CopyUrl);
        root
    } else if let Some(p) = &t.path {
        actions.push(Action::Reveal);
        p.display().to_string()
    } else {
        t.error.clone().unwrap_or_else(|| t.name.clone())
    };
    if t.folder.is_none() {
        if t.path.is_some() {
            actions.push(Action::SetLocation);
        }
        actions.push(Action::DeleteTransfer);
    }
    let done = if t.error.is_none() {
        t.size
    } else {
        t.blocks.as_ref().map_or(0, |map| map.counts().downloaded.saturating_mul(map.block_bytes()).min(t.size))
    };
    let progress = if t.error.is_none() { Percent::FULL.to_string() } else { share(done, t.size.max(1)) };
    let name = t.folder.as_ref().map_or(&t.name, |f| &f.file).clone();
    let size = if t.blocks.is_none() && t.size > 0 { total.as_str() } else { "" };
    let path = t.path.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
    let error = t.error.as_deref().filter(|e| *e != nova_core::DOWNLOAD_CANCELLED).unwrap_or_default();
    let facts = facts(&[
        ("Status", status),
        ("Via", &t.via),
        ("Size", size),
        ("Finished", &date(t.finished)),
        ("Destination", &path),
        ("Error", error),
    ]);
    Row {
        cells: [name, status.into(), downloaded(&t.via, done, t.size), t.via.clone(), progress],
        amount: done,
        total: Some(t.size),
        kind: if index { Kind::Index } else { Kind::File },
        details: transfer_details(&t.name, &facts),
        copy,
        facts,
        entry: t.entry,
        actions,
        chart: t.blocks.map(Arc::new),
        saved: t.path,
        ..Default::default()
    }
}

impl Screen {
    pub fn primary(&self) -> Option<Action> {
        // Your own indexes are for adding files first.
        let own = self.buttons.iter().find(|a| **a == Action::Add);
        self.main.or_else(|| own.or(self.buttons.first()).copied()).filter(|a| *a != Action::Clear)
    }

    pub fn same_view(&self, other: &Self) -> bool {
        self.location == other.location
            && self.title == other.title
            && self.subtitle == other.subtitle
            && self.buttons == other.buttons
            && self.main == other.main
            && self.unchanged == other.unchanged
            && self.columns == other.columns
            && self.empty == other.empty
            && self.more == other.more
            && self.capped == other.capped
            && self.rows.same(&other.rows)
    }

    pub fn show_empty_state(&self) -> bool {
        self.location.page.show_empty_state(self.rows.is_empty())
    }

    /// Whether the selected entry shows below the list.
    pub fn pane(&self) -> bool {
        self.has_progress() && !self.rows.is_empty()
    }

    /// Whether rows have a download state and a progress bar.
    pub fn has_progress(&self) -> bool {
        self.searchable() || self.location.page == Page::Transfers
    }

    /// Whether rows have an icon.
    pub fn has_icons(&self) -> bool {
        self.has_progress() || self.location.page == Page::Peers
    }

    /// Whether a button above the list does anything now. Download depends on the selected row.
    pub fn is_enabled(&self, action: Action) -> bool {
        action != Action::Publish || !self.unchanged
    }

    pub fn searchable(&self) -> bool {
        self.location.page.files()
    }

    pub fn range(&self) -> String {
        let n = self.rows.len() as u64;
        match (n, self.more, self.capped) {
            (0, ..) => String::new(),
            (_, true, _) => format!("{}+ items", number(n)),
            (.., true) => format!("First {} items", number(n)),
            _ => count(n, "item", "items"),
        }
    }

    /// Read all matches of a file list, holding the rows around one place. None if it was stopped.
    pub fn list(
        node: &Arc<Nova>,
        location: &Location,
        catalog: &Arc<Catalog>,
        at: usize,
        stop: &dyn Fn() -> bool,
        live: &ProgressOrder,
    ) -> Result<Option<All>, String> {
        let scope = if let Page::Index(id) = &location.page { Some(id.clone()) } else { None };
        let mode = location.remote.unwrap_or(SearchMode::Local);
        let Some(mut list) = node.listing(scope.as_deref(), &location.ranked_query(), mode, stop)? else {
            return Ok(None);
        };
        if let Some(sort) = location.sort {
            sort.files(&mut list, node, catalog, scope.as_deref(), live, stop)?;
            if stop() {
                return Ok(None);
            }
        }
        let capped = list.capped();
        let (warnings, coverage) = (std::mem::take(&mut list.warnings), std::mem::take(&mut list.coverage));
        let feed = Feed::Files { node: node.clone(), catalog: catalog.clone(), scope, list };
        Ok(Some(All { rows: Rows::of(feed, at)?, more: false, capped, warnings, coverage }))
    }

    /// Put running work above the finished transfers.
    pub fn arrange(&mut self, node: &Arc<Nova>, mut active: Vec<Row>) -> Result<(), String> {
        let titles =
            ["Name", "Status", "Downloaded", "Source", "Progress", "Speed", "ETA", "Metadata entries", "File chunks"];
        let count = if active.iter().any(|row| row.cells[3] == "Preservation" && !row.is_moving()) { 9 } else { 7 };
        self.columns = Header::fixed(&titles[..count]);
        active.extend(external_rows(node.directory()));
        let (mut slots, running) = transfer_slots(&self.past, active);
        if let Some(sort) = self.location.sort {
            sort.transfers(&mut slots, &running, &self.history_keys);
        }
        self.rows = Rows::of(Feed::Transfers { node: node.clone(), slots, running }, self.rows.middle())?;
        Ok(())
    }

    /// Read a page, with only the first rows of a file list.
    pub fn load(node: &Arc<Nova>, location: Location, cached: Option<Arc<Catalog>>) -> Result<Self, String> {
        Ok(Self::read(node, location, cached, None, &ProgressOrder::default())?.expect("nothing stops it"))
    }

    /// Read a page with its whole list, as [`Self::list`] does.
    pub fn load_whole(
        node: &Arc<Nova>,
        location: Location,
        cached: Option<Arc<Catalog>>,
        at: usize,
        stop: &dyn Fn() -> bool,
        live: &ProgressOrder,
    ) -> Result<Option<Self>, String> {
        Self::read(node, location, cached, Some((at, stop)), live)
    }

    fn read(
        node: &Arc<Nova>,
        mut location: Location,
        cached: Option<Arc<Catalog>>,
        whole: Option<(usize, &dyn Fn() -> bool)>,
        live: &ProgressOrder,
    ) -> Result<Option<Self>, String> {
        use Action::*;
        let cat = match cached {
            Some(c) => c,
            None => Arc::new(Catalog::read(node)?),
        };
        if let Page::Index(id) = &location.page {
            if cat.own(id).is_none() && cat.followed(id).is_none() {
                location = Location::default();
            }
        }
        let mut s = Self {
            warnings: Vec::new(),
            catalog: cat.clone(),
            location: location.clone(),
            title: String::new(),
            subtitle: String::new(),
            buttons: vec![],
            columns: vec![],
            rows: Rows::default(),
            past: vec![],
            history_keys: Default::default(),
            empty: ("", ""),
            more: false,
            capped: false,
            config: None,
            adding: vec![],
            main: None,
            unchanged: false,
        };
        match location.page {
            Page::Library | Page::Index(_) => {
                let scope = location.page.scope();
                s.columns = cat.columns.get(scope).headers.clone();
                s.buttons.push(Download);
                if let Some(id) = scope {
                    s.config = Some(node.index_config(id)?);
                    let access = node.index_access(id)?;
                    let kind = match (access.peered, access.encrypted) {
                        (true, true) => "Private  ·  Encrypted  ·  ",
                        (true, false) => "Private  ·  ",
                        (false, true) => "Encrypted  ·  ",
                        _ => "",
                    };
                    if let Some(i) = cat.own(id) {
                        s.title = i.name.clone();
                        let state = match &i.published {
                            Some(p) => format!("Version {}", p.seq),
                            None => "Unpublished".into(),
                        };
                        s.subtitle = format!("My index  ·  {kind}{}  ·  {state}", count(i.file_count, "item", "items"));
                        s.buttons.extend([Add, Publish]);
                        s.adding = vec![AddFiles, AddFolder, AddIndex];
                        if cat.bridge() && kind.is_empty() {
                            s.adding.push(Import);
                        }
                        if kind.is_empty() {
                            s.adding.push(CreateTorrent);
                        }
                    } else if let Some(i) = cat.followed(id) {
                        s.title = i.name.clone();
                        s.buttons.push(Preserve);
                        if i.light && access.readable {
                            s.buttons.push(PeerSearch)
                        }
                        s.subtitle = format!(
                            "{}  ·  {kind}Version {}  ·  Founding key {}",
                            if !access.readable {
                                "Storage only"
                            } else if i.light {
                                "Lightweight"
                            } else {
                                "Following"
                            },
                            i.seq,
                            short(&i.signer)
                        );
                    }
                    if cat.index_id(id).is_some() {
                        s.buttons.push(CopyIndexId);
                    }
                    s.buttons.push(Manage);
                    if !access.readable {
                        s.buttons.retain(|a| *a != Download);
                        s.empty = ("Stored without its key", "Follow a reader invite to see and open these files.");
                        return Ok(Some(s));
                    }
                    if cat.own(id).is_some() {
                        s.unchanged = !node.is_publishable(id).unwrap_or_else(|error| {
                            eprintln!("Unpublished changes: {error}");
                            true
                        });
                    }
                    if cat.own(id).is_some_and(|i| i.published.is_some()) {
                        let changes = node.unpublished_changes(id, 0, 0).unwrap_or_else(|error| {
                            eprintln!("Unpublished changes: {error}");
                            Default::default()
                        });
                        if !changes.is_empty() {
                            s.main = Some(Publish);
                            s.subtitle.push_str(&match changes.total() {
                                0 => "  ·  Unpublished changes".into(),
                                n => format!("  ·  {}", count(n, "unpublished change", "unpublished changes")),
                            });
                        }
                    } else if cat.own(id).is_some_and(|i| i.file_count > 0) {
                        s.main = Some(Publish);
                    }
                    s.empty = if cat.own(id).is_some() {
                        ("This index is empty", "Add files, then publish a signed version to share it.")
                    } else {
                        ("No files yet", "This index will update when a peer shares a new version.")
                    };
                } else {
                    s.title = "All files".into();
                    s.subtitle = format!("My indexes  {}    ·    Following  {}", cat.own.len(), cat.followed.len());
                    if cat.followed.iter().any(|i| i.light) {
                        s.buttons.push(PeerSearch)
                    }
                    s.empty = if cat.own.is_empty() && cat.followed.is_empty() {
                        ("Start your library", "Follow an index with an index ID, URL or invite.")
                    } else {
                        ("Your library is empty", "Choose an index in the sidebar to add files.")
                    };
                }
                if !location.query.is_empty() {
                    s.empty = ("No matches", "Try a shorter prefix or remove a field filter.");
                }
                if let Err(e) = nova_core::query::Query::parse(
                    &location.query,
                    &s.config.as_ref().map(|c| c.schema.clone()).unwrap_or_default(),
                ) {
                    s.subtitle = e;
                    s.empty = ("Check your search", "Use a field and a value, for example rating>=8 or tags:live.");
                    return Ok(Some(s));
                }
                let remote = location.remote == Some(SearchMode::Distributed);
                let list = if whole.is_some() || location.sort.is_some() {
                    let (at, stop) = whole.unwrap_or((0, &|| false));
                    let Some(list) = Self::list(node, &location, &cat, at, stop, live)? else { return Ok(None) };
                    list
                } else {
                    let mode = location.remote.unwrap_or(SearchMode::Local);
                    let first = if remote { RANKED } else { FIRST };
                    let page = node.search_mode(scope, &location.query, first, 0, mode)?;
                    let mut rows = Rows::from(file_rows(node, &cat, scope, page.hits.into_iter().map(Some).collect()));
                    // Peers are only asked for the rest once it is wanted.
                    rows.open = page.more && remote;
                    All { rows, more: page.more, capped: false, warnings: page.warnings, coverage: page.coverage }
                };
                if !list.warnings.is_empty() {
                    let missing: u64 = list.coverage.iter().map(|c| c.missing).sum();
                    s.warnings = list.warnings;
                    s.buttons.push(SearchDetails);
                    if missing > 0 {
                        s.subtitle = format!("Partial · {missing} unavailable");
                        s.empty = ("Incomplete results", "Use Peer search to check available replicas.");
                    } else if list.coverage.iter().any(|c| c.peer_evaluated > 0) {
                        s.subtitle = "Peers · omissions possible".into();
                        s.empty = ("No matches reported", "Choose Verify in Peer search to check every record.");
                    } else {
                        s.subtitle = format!("Partial · {} skipped", s.warnings.len());
                        s.empty = (
                            "Couldn’t read an index",
                            "Open Search details to see which indexes were skipped and why.",
                        );
                    }
                } else if location.remote.is_some() {
                    s.subtitle = "Verified · all records checked".into();
                }
                (s.rows, s.more, s.capped) = (list.rows, list.more, list.capped);
                if scope.is_none() && s.rows.is_empty() && location.is_whole() {
                    // The page of an empty library offers how to start one.
                    s.buttons[0] = Follow;
                }
            }
            Page::Peers => {
                s.title = "Peers".into();
                s.subtitle =
                    node.peer_id().map_or_else(|| "Offline".into(), |id| format!("This device  ·  {}…", &id[..16]));
                if let Some(count) = node.peer_estimate() {
                    s.subtitle = if count.summaries_received == 0 {
                        "Waiting for network estimates".into()
                    } else {
                        format!("~{} recently active, including this device", count.active)
                    };
                }
                s.columns = Header::fixed(&["Address", "Client", "Peer ID", "Ping", "Last seen", "Speed"]);
                let other = node.other_libp2p_peers();
                if other > 0 {
                    let noun = if other == 1 { "peer" } else { "peers" };
                    s.subtitle = format!("{other} other libp2p {noun} connected  ·  {}", s.subtitle);
                }
                let mut rows = vec![];
                let mut peers = node.peers();
                if let Some(sort) = location.sort {
                    sort.peers(&mut peers);
                }
                for p in peers {
                    let transport = if p.bridge.is_some() {
                        p.id.clone()
                    } else if p.block_port != 0 {
                        format!("TCP port {}", p.block_port)
                    } else if p.addr.contains("/p2p-circuit") {
                        "libp2p via relay".to_owned()
                    } else {
                        "libp2p direct".to_owned()
                    };
                    let ping = p.rtt_ms.map_or_else(|| "—".into(), |t| format!("{t:.1} ms"));
                    rows.push(Row {
                        cells: [
                            p.addr.clone(),
                            p.client.clone(),
                            if p.bridge.is_some() { p.id.clone() } else { format!("{}…", &p.id[..16]) },
                            ping.clone(),
                            if p.bridge.is_some() { "Connected".into() } else { format!("{} s ago", p.last_seen_secs) },
                        ],
                        metrics: vec![format!("↓ {}/s   ↑ {}/s", size(p.download_rate), size(p.upload_rate))],
                        kind: Kind::Peer,
                        details: if p.bridge.is_some() {
                            format!("Bridge\n{transport}\n\nAddress\n{}", p.addr)
                        } else {
                            format!("Peer ID\n{}\n\n{}\n{transport}\n{ping}", p.id, p.addr)
                        },
                        copy: if p.bridge.is_some() { p.addr } else { p.id },
                        actions: vec![Info, Copy],
                        ..Default::default()
                    });
                }
                s.rows = rows.into();
            }
            Page::Create => {
                s.title = Create.label().into();
                s.subtitle = "Only a name is required. Peering and encryption keys cannot be changed later.".into();
            }
            Page::Follow => {
                s.title = Follow.label().into();
                s.subtitle = "Paste the index ID, URL or invite from the publisher.".into();
            }
            Page::Transfers => {
                s.title = "Transfers".into();
                s.subtitle = "File downloads and index updates on this device".into();
                s.buttons = vec![PauseAll, Clear];
                s.empty = ("No transfers", "Files and indexes you download will appear here.");
                s.past = node.history_order()?;
                if let Some(sort) = location.sort {
                    let (_, stop) = whole.unwrap_or((0, &|| false));
                    s.history_keys = sort.history(node, &s.past, stop)?;
                    if stop() {
                        return Ok(None);
                    }
                }
                s.arrange(node, vec![])?;
            }
        }
        Ok(Some(s))
    }
}
