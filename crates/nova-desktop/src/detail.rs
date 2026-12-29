//! What the pane below a file list shows: the selected entry, its files and its details.
use crate::graph::{Bar, Chart};
use crate::metadata::{shown, Shown};
use crate::view::{peer_copy, peer_id, size, Action, DownloadState, Percent, Priority, Row};
use nova_core::{FolderFile, Hit, Peer};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

pub type Shared = Rc<RefCell<Detail>>;

pub struct Detail {
    pub id: u64,
    /// The entry in an index. Unknown for some transfers.
    pub hit: Option<Hit>,
    pub details: Vec<Shown>,
    pub torrent: Vec<Shown>,
    pub peers: Vec<ActivePeer>,
    pub files: Files,
    /// Its last download.
    pub download: Option<Transfer>,
    /// Selected in Transfers. Each list remembers its own tab.
    pub transfers: bool,
    /// A historical transfer shows files at its own destination.
    pub folder_path: Option<PathBuf>,
    /// Your indexes that this entry can be added to.
    pub add: Vec<(Action, String)>,
    pub metadata: Vec<Shown>,
    pub related: Vec<Shown>,
    /// Whether the metadata can be edited.
    pub own: bool,
}

/// The columns of the Peers tab. The first three are as on the Peers page.
pub const PEER_COLUMNS: [&str; 5] = ["Address", "Client", "Peer ID", "Download", "Upload"];

/// A peer that sends or gets parts of the entry now.
#[derive(Clone, Debug, PartialEq)]
pub struct ActivePeer {
    pub cells: [String; PEER_COLUMNS.len()],
    /// What Copy takes, as on the Peers page.
    pub copy: String,
}

impl ActivePeer {
    pub fn new(peer: &Peer) -> Self {
        // A direct connection can have no address.
        let address = if peer.addr.is_empty() { "—".into() } else { peer.addr.clone() };
        let speed = |rate| format!("{}/s", size(rate));
        Self {
            cells: [address, peer.client.clone(), peer_id(peer), speed(peer.download_rate), speed(peer.upload_rate)],
            copy: peer_copy(peer),
        }
    }

    /// Where the peer of this row is in newer rows, so that it stays selected.
    pub fn find(&self, rows: &[Self]) -> Option<usize> {
        rows.iter().position(|r| r.copy == self.copy && r.cells[0] == self.cells[0])
    }
}

#[derive(Clone)]
pub struct Transfer {
    pub chart: Chart,
    pub facts: Vec<[String; 2]>,
}

impl Transfer {
    fn same(&self, other: &Self) -> bool {
        let same = match (&self.chart, &other.chart) {
            (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        same && self.facts == other.facts
    }
}

/// The tabs above the pane, in order.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Tab {
    #[default]
    Files,
    Metadata,
    Related,
    Details,
    Peers,
}

impl Tab {
    pub const ALL: [(Tab, &str); 5] = [
        (Tab::Files, "Files"),
        (Tab::Metadata, "Metadata"),
        (Tab::Related, "Related"),
        (Tab::Details, "Details"),
        (Tab::Peers, "Peers"),
    ];
}

/// The tab that was chosen last, in file lists and in Transfers. An entry without it shows another one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Chosen {
    list: Tab,
    transfers: Tab,
}

impl Default for Chosen {
    fn default() -> Self {
        Self { list: Tab::Files, transfers: Tab::Files }
    }
}

impl Chosen {
    pub fn choose(self, detail: &Detail, tab: Tab) -> Self {
        if detail.transfers {
            Self { transfers: tab, ..self }
        } else {
            Self { list: tab, ..self }
        }
    }
}

pub enum Files {
    /// No file listing, for example an index transfer.
    None,
    /// Request ID stays the same when a pending folder is selected again.
    Loading(u64),
    Failed(String),
    Tree(Box<Tree>),
}

impl Detail {
    pub fn new(id: u64, hit: Option<Hit>, details: Vec<Shown>, files: Files) -> Self {
        let metadata = hit.as_ref().map(|hit| shown(&hit.file)).unwrap_or_default();
        let files = match (&hit, files) {
            (Some(h), Files::None) if !h.file.is_folder() && h.file.index().is_none() => {
                Files::Tree(Box::new(Tree::single(h.file.name.clone(), h.file.size)))
            }
            (_, files) => files,
        };
        Self {
            id,
            hit,
            details,
            torrent: vec![],
            peers: vec![],
            files,
            add: vec![],
            metadata,
            related: vec![Shown::field("Links", "Looking up local links…")],
            own: false,
            download: None,
            transfers: false,
            folder_path: None,
        }
    }

    pub fn is_folder(&self) -> bool {
        self.hit.as_ref().is_some_and(|h| h.file.is_folder())
    }

    pub fn has(&self, tab: Tab) -> bool {
        match tab {
            Tab::Files => !matches!(self.files, Files::None),
            Tab::Metadata | Tab::Related => self.hit.is_some(),
            Tab::Peers => self.transfers || self.hit.as_ref().is_some_and(|hit| hit.file.index().is_none()),
            Tab::Details => true,
        }
    }

    pub fn tabs(&self) -> impl Iterator<Item = (Tab, &'static str)> + '_ {
        Tab::ALL.into_iter().filter(|(tab, _)| self.has(*tab))
    }

    /// File and folder transfers start on Files. Index transfers show their details.
    pub fn tab(&self, chosen: Chosen) -> Tab {
        let wanted = if self.transfers { chosen.transfers } else { chosen.list };
        if self.has(wanted) {
            wanted
        } else if self.has(Tab::Files) {
            Tab::Files
        } else if self.metadata.is_empty() {
            Tab::Details
        } else {
            Tab::Metadata
        }
    }

    pub fn fields(&self, tab: Tab) -> Vec<Shown> {
        match tab {
            // These have tables of their own.
            Tab::Files | Tab::Peers => vec![],
            Tab::Metadata => self.metadata.clone(),
            Tab::Related => self.related.clone(),
            Tab::Details => {
                let mut rows = Vec::new();
                if let Some(download) = &self.download {
                    rows.extend(
                        download
                            .facts
                            .iter()
                            .filter(|[name, _]| name != "Seeding" || self.torrent.is_empty())
                            .map(|[name, value]| Shown::field(name, value)),
                    );
                }
                let has_eta = rows.iter().any(|r| r.name == "Time left");
                rows.extend(self.torrent.iter().filter(|r| !has_eta || r.name != "Time left").cloned());
                rows.extend_from_slice(&self.details);
                rows
            }
        }
    }

    pub fn editable(&self, chosen: Chosen) -> bool {
        self.own && self.tab(chosen) == Tab::Metadata
    }

    /// Build entry properties once per selection, separately from live transfer values.
    pub fn entry_fields(hit: &Hit, publication: Option<&str>, index_id: Option<&str>) -> Vec<Shown> {
        let mut rows = Vec::new();
        let file = &hit.file;
        rows.push(Shown::field("Name", &file.name));
        if let Some(note) = publication {
            rows.push(Shown::field("Publication", note));
        }
        if !hit.is_standalone_torrent() {
            rows.push(Shown::field("Index", &hit.index_name));
            if let Some(id) = index_id {
                rows.push(Shown::field("Index ID", id));
            }
            if index_id != Some(hit.index_id.as_str()) {
                rows.push(Shown::field("Local index ID", &hit.index_id));
            }
            if let Some(index) = file.index() {
                rows.push(Shown::field("Entry ID", file.id.to_string()));
                rows.push(Shown::field("Linked index ID", index.index_id));
                rows.push(Shown::field("Version", index.version));
                return rows;
            }
            rows.push(Shown::field("File ID", file.id.to_string()));
        }
        rows.push(Shown::field("Size", format!("{} bytes", file.size)));
        if let Some(list) = &file.files {
            rows.push(Shown::field("Files", list.count.to_string()));
            rows.push(Shown::field("File list", &list.root));
        }
        if let Some(root) = &file.root {
            rows.push(Shown::field("BLAKE3", root));
        }
        if let Some(source) = &file.source {
            rows.push(Shown::field("Source", source.to_string()));
        }
        rows
    }

    pub fn follow(&mut self, row: &Row) -> bool {
        if let Some(tree) = self.tree_mut() {
            tree.set_root(row);
        }
        self.set_download(row.download())
    }

    /// Returns whether the download shows differently now.
    pub fn set_download(&mut self, download: Option<Transfer>) -> bool {
        let same = match (&self.download, &download) {
            (Some(a), Some(b)) => a.same(b),
            (a, b) => a.is_none() && b.is_none(),
        };
        self.download = download;
        !same
    }

    /// Whether this shows the entry. Transfers of unknown entries differ in their download only.
    pub fn matches(&self, hit: Option<&Hit>) -> bool {
        let (Some(own), Some(hit)) = (&self.hit, hit) else { return self.hit.is_none() && hit.is_none() };
        let file = &own.file;
        own.index_id == hit.index_id
            && file.id == hit.file.id
            && file.source == hit.file.source
            && file.root == hit.file.root
            && file.files.as_ref().map(|f| (&f.root, &f.plain)) == hit.file.files.as_ref().map(|f| (&f.root, &f.plain))
    }

    pub fn loading(&self) -> bool {
        matches!(self.files, Files::Loading(_))
    }

    pub fn tree(&self) -> Option<&Tree> {
        if let Files::Tree(tree) = &self.files {
            Some(tree)
        } else {
            None
        }
    }
    pub fn tree_mut(&mut self) -> Option<&mut Tree> {
        if let Files::Tree(tree) = &mut self.files {
            Some(tree)
        } else {
            None
        }
    }
    /// A part of a torrent's folder has no source of its own.
    pub fn add_options(&self, node: usize) -> Vec<(Action, String)> {
        let part = node > 0 && self.tree().is_some_and(|tree| tree.is_dir(node));
        if part && self.hit.as_ref().is_some_and(|hit| hit.file.source.is_some()) {
            vec![]
        } else {
            self.add.clone()
        }
    }
    /// Shown in place of the file tree or the metadata.
    pub fn note(&self, chosen: Chosen) -> &str {
        match &self.files {
            _ if self.tab(chosen) == Tab::Metadata => "No metadata",
            _ if self.tab(chosen) != Tab::Files => "",
            Files::Loading(_) => "Loading files…",
            Files::Failed(error) => error,
            _ => "",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Check {
    Off,
    Mixed,
    On,
}

#[derive(Default)]
pub struct FileActivity {
    pub paused: bool,
    pub held: Option<&'static str>,
    pub priority: Priority,
    pub bar: Option<(Bar, u64)>,
}

struct Node {
    /// The name is a slice of the path of this file, or of the first file below.
    file: u32,
    start: u32,
    cut: u32,
    dir: bool,
    open: bool,
    matched: bool,
    depth: u32,
    parent: u32,
    /// One past the last node below this one.
    end: u32,
    // Files below this node, itself included.
    total: u32,
    checked: u32,
    saved: u32,
    received: u64,
    active: u32,
    paused: bool,
    held: Option<&'static str>,
    priority: Priority,
    size: u64,
}

/// Nodes are in display order, parents first. A directory that only holds another
/// directory shares its row, so a hostile list cannot create more rows than files.
pub struct Tree {
    name: String,
    pub(crate) files: std::sync::Arc<Vec<FolderFile>>,
    saved: Vec<Option<PathBuf>>,
    nodes: Vec<Node>,
    node_of: Vec<u32>,
    /// Directories that were open before filtering.
    before: Option<Vec<u32>>,
    root_actions: Vec<Action>,
    root_bar: Option<Bar>,
    progress: HashMap<usize, Bar>,
}

fn natural(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) =
        (a.chars().flat_map(char::to_lowercase).peekable(), b.chars().flat_map(char::to_lowercase).peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (Some(p), Some(q)) if p.is_ascii_digit() && q.is_ascii_digit() => {
                let number = |it: &mut dyn Iterator<Item = char>| it.collect::<String>();
                let p = number(&mut std::iter::from_fn(|| x.next_if(char::is_ascii_digit)).skip_while(|c| *c == '0'));
                let q = number(&mut std::iter::from_fn(|| y.next_if(char::is_ascii_digit)).skip_while(|c| *c == '0'));
                match p.len().cmp(&q.len()).then(p.cmp(&q)) {
                    Ordering::Equal => (),
                    order => return order,
                }
            }
            (Some(p), Some(q)) if p == q => {
                x.next();
                y.next();
            }
            (p, q) => return p.cmp(&q).then(a.cmp(b)),
        }
    }
}

impl Tree {
    fn single(name: String, size: u64) -> Self {
        let mut tree = Self::new(name, vec![], vec![]);
        let root = &mut tree.nodes[0];
        root.dir = false;
        root.total = 1;
        root.checked = 1;
        root.size = size;
        tree
    }

    pub fn set_root(&mut self, row: &Row) {
        self.root_bar = row.progress_bar();
        if let Some(p) = &row.external {
            if let Some(f) = &p.folder {
                for (path, done, total) in
                    f.beside.iter().map(|(s, d, t)| (s, *d, *t)).chain([(&f.file, p.done, p.total)])
                {
                    self.report(
                        path,
                        Bar {
                            percent: Percent::of(done, total),
                            state: Some(DownloadState::InProgress),
                            ..Default::default()
                        },
                        done,
                    );
                }
            }
        }
        self.root_actions = row
            .actions
            .iter()
            .copied()
            .filter(|a| {
                matches!(
                    a,
                    Action::Download
                        | Action::Cancel
                        | Action::Pause
                        | Action::Resume
                        | Action::Priority(_)
                        | Action::Reveal
                )
            })
            .collect();
        if !self.is_dir(0) {
            // The Files pane can preview the entry even when its transfer row
            // only exposes download controls.
            self.root_actions.push(Action::Preview);
            self.nodes[0].active = row.job.is_some().into();
            self.nodes[0].saved = row.saved.is_some().into();
        }
    }

    pub fn priorities(&self) -> impl Iterator<Item = (&str, Priority)> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| !n.dir && n.priority != Priority::Normal)
            .map(|(i, n)| (self.path(i), n.priority))
    }

    pub fn set_priority(&mut self, node: usize, priority: Priority) {
        self.nodes[node].priority = priority;
    }

    pub fn priority(&self, node: usize) -> &'static str {
        if node == 0 {
            return self
                .root_actions
                .iter()
                .find_map(|a| match a {
                    Action::Priority(p) => Some(p.label()),
                    _ => None,
                })
                .unwrap_or("");
        }
        let n = &self.nodes[node];
        if n.dir || (n.saved > 0 && n.active == 0) {
            ""
        } else {
            n.priority.label()
        }
    }

    pub fn report(&mut self, path: &str, bar: Bar, done: u64) {
        if let Ok(i) = self.files.binary_search_by(|f| f.path.as_str().cmp(path)) {
            let node = self.node_of[i] as usize;
            let old = self.nodes[node].received;
            let done = done.min(self.nodes[node].size);
            self.nodes[node].received = done;
            self.above(node, |n| n.received = n.received.saturating_sub(old).saturating_add(done));
            self.progress.insert(node, bar);
        }
    }

    /// What was never downloaded has no bar.
    pub fn bar(&self, node: usize) -> Option<Bar> {
        let n = &self.nodes[node];
        if node == 0
            && (!n.dir
                || n.active > 0
                || self
                    .root_bar
                    .as_ref()
                    .is_some_and(|b| matches!(b.state, Some(DownloadState::InProgress | DownloadState::Moving))))
        {
            if let Some(bar) = &self.root_bar {
                return Some(bar.clone());
            }
        }
        if let Some(bar) = self.progress.get(&node) {
            return Some(Bar { held: n.held, ..bar.clone() });
        }
        let percent = if n.size == 0 {
            Percent::whole(if n.saved == n.total { 100 } else { 0 })
        } else {
            Percent::of(n.received, n.size)
        };
        (n.saved > 0 || n.active > 0).then(|| Bar { percent, state: self.state(node), held: n.held, chart: None })
    }

    pub fn clear_filter(&mut self) {
        if self.before.is_some() {
            self.filter("");
        }
    }

    pub fn rename(&mut self, name: &str) {
        if self.name != name {
            self.name = name.to_owned();
        }
    }

    /// Files are sorted by path. Everything starts checked.
    pub fn new(name: String, files: Vec<FolderFile>, saved: Vec<Option<PathBuf>>) -> Self {
        struct Item {
            files: std::ops::Range<usize>,
            start: usize,
            cut: usize,
            dir: bool,
            parent: usize,
            depth: u32,
        }
        let mut nodes: Vec<Node> = Vec::with_capacity(files.len() + 1);
        let mut node_of = vec![0; files.len()];
        let mut todo = vec![Item { files: 0..files.len(), start: 0, cut: 0, dir: true, parent: 0, depth: 0 }];
        while let Some(item) = todo.pop() {
            let id = nodes.len();
            let first = item.files.start;
            let leaf = u32::from(!item.dir);
            nodes.push(Node {
                file: first as u32,
                start: item.start as u32,
                cut: item.cut as u32,
                dir: item.dir,
                open: id == 0,
                matched: true,
                depth: item.depth,
                parent: item.parent as u32,
                end: id as u32 + 1,
                total: leaf,
                checked: leaf,
                saved: leaf * u32::from(saved.get(first).is_some_and(Option::is_some)),
                active: 0,
                received: if !item.dir && saved.get(first).is_some_and(Option::is_some) {
                    files[first].size
                } else {
                    0
                },
                paused: false,
                held: None,
                priority: Priority::Normal,
                size: if item.dir { 0 } else { files[first].size },
            });
            if !item.dir {
                node_of[first] = id as u32;
                continue;
            }
            let start = if id == 0 { 0 } else { item.cut + 1 };
            let part = |i: usize, start: usize| files[i].path[start..].split_once('/').map(|p| p.0);
            let mut children = vec![];
            let mut i = item.files.start;
            while i < item.files.end {
                let Some(dir) = part(i, start) else {
                    children.push(Item {
                        files: i..i + 1,
                        start,
                        cut: files[i].path.len(),
                        dir: false,
                        parent: id,
                        depth: item.depth + 1,
                    });
                    i += 1;
                    continue;
                };
                let from = i;
                while i < item.files.end && part(i, start) == Some(dir) {
                    i += 1;
                }
                let mut cut = start + dir.len();
                while let Some(next) = part(from, cut + 1).filter(|next| part(i - 1, cut + 1) == Some(next)) {
                    cut += 1 + next.len();
                }
                children.push(Item { files: from..i, start, cut, dir: true, parent: id, depth: item.depth + 1 });
            }
            let label = |c: &Item| &files[c.files.start].path[c.start..c.cut];
            children.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| natural(label(a), label(b))));
            todo.extend(children.into_iter().rev());
        }
        let mut tree = Self {
            name,
            files: files.into(),
            saved,
            nodes,
            node_of,
            before: None,
            root_actions: vec![],
            root_bar: None,
            progress: HashMap::new(),
        };
        for i in (1..tree.nodes.len()).rev() {
            let (end, parent) = (tree.nodes[i].end, tree.nodes[i].parent as usize);
            tree.nodes[parent].end = tree.nodes[parent].end.max(end);
        }
        tree.total(0);
        tree
    }

    /// Sum the counts of the files below a node.
    fn total(&mut self, top: usize) {
        let end = self.nodes[top].end as usize;
        for node in self.nodes[top..end].iter_mut().filter(|n| n.dir) {
            node.received = 0;
            (node.total, node.checked, node.saved, node.active, node.size) = (0, 0, 0, 0, 0);
        }
        for i in (top + 1..end).rev() {
            let n = &self.nodes[i];
            let (parent, total, checked, saved, active, size) =
                (n.parent as usize, n.total, n.checked, n.saved, n.active, n.size);
            let received = n.received;
            let up = &mut self.nodes[parent];
            up.received = up.received.saturating_add(received);
            up.total += total;
            up.checked += checked;
            up.saved += saved;
            up.active += active;
            up.size = up.size.saturating_add(size);
        }
    }

    pub fn is_dir(&self, node: usize) -> bool {
        self.nodes[node].dir
    }
    pub fn is_open(&self, node: usize) -> bool {
        self.nodes[node].open
    }
    pub fn depth(&self, node: usize) -> u32 {
        self.nodes[node].depth
    }
    pub fn name(&self, node: usize) -> &str {
        let n = &self.nodes[node];
        if node == 0 {
            return &self.name;
        }
        &self.files[n.file as usize].path[n.start as usize..n.cut as usize]
    }
    fn path(&self, node: usize) -> &str {
        let n = &self.nodes[node];
        self.files.get(n.file as usize).map_or("", |f| &f.path[..n.cut as usize])
    }
    pub fn size(&self, node: usize) -> String {
        size(self.nodes[node].size)
    }
    pub fn check(&self, node: usize) -> Check {
        let n = &self.nodes[node];
        match n.checked {
            0 => Check::Off,
            c if c == n.total => Check::On,
            _ => Check::Mixed,
        }
    }
    pub fn state(&self, node: usize) -> Option<DownloadState> {
        let n = &self.nodes[node];
        if n.active > 0 {
            Some(DownloadState::InProgress)
        } else {
            (n.total > 0 && n.saved == n.total).then_some(DownloadState::Complete)
        }
    }
    pub fn actions(&self, node: usize) -> Vec<Action> {
        let n = &self.nodes[node];
        if node == 0
            && (!n.dir || self.root_actions.contains(&Action::Pause) || self.root_actions.contains(&Action::Resume))
        {
            return self.root_actions.clone();
        }
        let mut actions = vec![];
        if n.saved > 0 {
            actions.push(Action::Reveal);
        }
        if n.active > 0 && !n.dir {
            actions.push(if n.paused { Action::Resume } else { Action::Pause });
        }
        if !n.dir && (n.active > 0 || n.saved == 0) {
            actions.push(Action::FilePriority(n.priority));
        }
        actions.push(if n.active > 0 { Action::Cancel } else { Action::Download });
        if !n.dir {
            actions.push(Action::Preview);
        }
        actions
    }

    /// Direct children that pass the filter.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn children(&self, node: usize) -> impl Iterator<Item = usize> + '_ {
        let end = self.nodes[node].end as usize;
        let mut next = node + 1;
        std::iter::from_fn(move || {
            while next < end {
                let i = next;
                next = self.nodes[i].end as usize;
                if self.nodes[i].matched {
                    return Some(i);
                }
            }
            None
        })
    }

    /// Rows of the open directories, in order.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn visible(&self) -> Vec<u32> {
        let mut rows = vec![];
        let mut i = 0;
        while let Some(n) = self.nodes.get(i) {
            if n.matched {
                rows.push(i as u32);
            }
            i = if n.matched && n.open { i + 1 } else { n.end as usize };
        }
        rows
    }

    pub fn open(&mut self, node: usize, open: bool) {
        self.nodes[node].open = open && self.nodes[node].dir;
    }

    /// Check everything shown below a node, or clear it if it is all checked.
    pub fn toggle(&mut self, node: usize) {
        if !self.is_dir(0) {
            return;
        }
        let range = node..self.nodes[node].end as usize;
        let before = self.nodes[node].checked;
        let files = |n: &&mut Node| !n.dir && n.matched;
        let on = self.nodes[range.clone()].iter_mut().filter(files).any(|n| n.checked == 0);
        self.nodes[range].iter_mut().filter(files).for_each(|n| n.checked = on.into());
        self.total(node);
        let after = self.nodes[node].checked;
        self.above(node, |n| n.checked = n.checked + after - before);
    }

    fn above(&mut self, mut node: usize, change: impl Fn(&mut Node)) {
        while node != 0 {
            node = self.nodes[node].parent as usize;
            change(&mut self.nodes[node]);
        }
    }

    /// Show files whose path contains every word, and the directories that lead to them.
    pub fn filter(&mut self, query: &str) {
        if !self.is_dir(0) {
            return;
        }
        let query = query.to_lowercase();
        let words: Vec<_> = query.split_whitespace().collect();
        let first = self.before.is_none();
        let open = self.before.get_or_insert_with(|| {
            (0..self.nodes.len() as u32).filter(|&i| first && self.nodes[i as usize].open).collect()
        });
        if words.is_empty() {
            let open = std::mem::take(open);
            self.before = None;
            self.nodes.iter_mut().for_each(|n| (n.matched, n.open) = (true, false));
            open.into_iter().for_each(|i| self.nodes[i as usize].open = true);
            return;
        }
        for n in &mut self.nodes {
            n.matched = !n.dir && {
                let path = self.files[n.file as usize].path.to_lowercase();
                words.iter().all(|word| path.contains(word))
            };
        }
        for i in (1..self.nodes.len()).rev() {
            if self.nodes[i].matched {
                let parent = self.nodes[i].parent as usize;
                self.nodes[parent].matched = true;
            }
        }
        self.nodes[0].matched = true;
        self.nodes.iter_mut().for_each(|n| n.open = n.dir && n.matched);
    }

    /// Paths to download. Empty means everything and None means nothing is checked.
    pub fn chosen(&self) -> Option<Vec<String>> {
        match self.check(0) {
            Check::On => return Some(vec![]),
            Check::Off => return None,
            Check::Mixed => (),
        }
        let mut paths = vec![];
        let mut i = 1;
        while i < self.nodes.len() {
            let check = self.check(i);
            if check == Check::On {
                paths.push(self.path(i).to_owned());
            }
            i = if check == Check::Mixed { i + 1 } else { self.nodes[i].end as usize };
        }
        Some(paths)
    }

    pub fn paths(&self, node: usize) -> Vec<String> {
        if node == 0 {
            vec![]
        } else {
            vec![self.path(node).to_owned()]
        }
    }

    /// A downloaded file, or the local copy of a directory with downloaded files.
    pub fn local(&self, node: usize) -> Option<PathBuf> {
        let n = &self.nodes[node];
        let below = &self.nodes[node..n.end as usize];
        let file = below.iter().find(|n| !n.dir && n.saved > 0)?.file as usize;
        let up = self.files.get(file)?.path[n.cut as usize..].matches('/').count() + usize::from(node == 0);
        self.saved.get(file)?.as_ref()?.ancestors().nth(up).map(Into::into)
    }

    /// A file being downloaded at or below a node.
    pub fn active(&self, node: usize) -> Option<&str> {
        let below = &self.nodes[node..self.nodes[node].end as usize];
        let file = below.iter().find(|n| !n.dir && n.active > 0)?.file;
        Some(&self.files.get(file as usize)?.path)
    }

    /// Refresh transfer state without disturbing checks or expanded directories.
    pub fn sync(&mut self, mut lookup: impl FnMut(&str) -> (Option<PathBuf>, Option<FileActivity>)) {
        self.progress.clear();
        for (i, file) in self.files.iter().enumerate() {
            let (saved, active) = lookup(&file.path);
            if saved.is_some() {
                self.saved[i] = saved;
            }
            let index = self.node_of[i] as usize;
            let node = &mut self.nodes[index];
            node.active = active.is_some().into();
            node.saved = self.saved[i].is_some().into();
            node.received = if node.saved != 0 { node.size } else { 0 };
            node.paused = false;
            node.held = None;
            if let Some(activity) = active {
                node.paused = activity.paused;
                node.held = activity.held;
                node.priority = activity.priority;
                if let Some((bar, done)) = activity.bar {
                    node.received = done.min(node.size);
                    self.progress.insert(index, bar);
                }
            }
        }
        self.total(0);
    }

    pub fn locations(&mut self, saved: Vec<Option<PathBuf>>) {
        if saved.len() == self.files.len() {
            self.saved = saved;
            self.sync(|_| (None, None));
        }
    }

    pub fn save(&mut self, path: &str, local: PathBuf) {
        let Ok(i) = self.files.binary_search_by(|f| f.path.as_str().cmp(path)) else { return };
        let node = self.node_of[i] as usize;
        let (active, saved) = (self.nodes[node].active, 1 - self.nodes[node].saved);
        self.progress.remove(&node);
        self.nodes[node].held = None;
        self.saved[i] = Some(local);
        let added = self.nodes[node].size.saturating_sub(self.nodes[node].received);
        let change = |n: &mut Node| {
            n.received = n.received.saturating_add(added);
            n.active -= active;
            n.saved += saved;
        };
        change(&mut self.nodes[node]);
        self.above(node, change);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(paths: &[&str]) -> Tree {
        let mut paths = paths.to_vec();
        paths.sort();
        let files = paths.iter().map(|p| FolderFile::new(p, p.len() as u64)).collect::<Vec<_>>();
        let saved = vec![None; files.len()];
        Tree::new("Album".into(), files, saved)
    }
    fn shown(tree: &Tree) -> Vec<String> {
        let line = |&i: &u32| format!("{}{}", " ".repeat(tree.depth(i as usize) as usize), tree.name(i as usize));
        tree.visible().iter().map(line).collect()
    }
    fn at(tree: &Tree, name: &str) -> usize {
        (0..tree.nodes.len()).find(|&i| tree.name(i) == name).unwrap()
    }

    #[test]
    fn active_peers_have_columns_and_stay_the_same_row_at_another_speed() {
        let mut peer = Peer {
            bridge: None,
            id: "5f1c".repeat(16),
            addr: "192.168.1.20:4100".into(),
            client: "Nova".into(),
            block_port: 0,
            last_seen_secs: 0,
            rtt_ms: None,
            download_rate: 3 << 20,
            upload_rate: 0,
        };
        let first = ActivePeer::new(&peer);
        assert_eq!(first.cells, ["192.168.1.20:4100", "Nova", "5f1c5f1c5f1c5f1c…", "3.0 MiB/s", "0 B/s"]);
        assert_eq!(first.copy, peer.id);
        peer.download_rate = 1024;
        let slower = ActivePeer::new(&peer);
        peer.addr.clear();
        peer.id = "aa".repeat(32);
        let direct = ActivePeer::new(&peer);
        assert_eq!(direct.cells[0], "—");
        assert_eq!(first.find(&[direct.clone(), slower]), Some(1));
        assert_eq!(first.find(&[direct]), None);
        // A bridge has its name in place of a peer ID, so its address is what can be used elsewhere.
        (peer.bridge, peer.id, peer.addr) = (Some("bittorrent"), "BitTorrent".into(), "203.0.113.7:6881".into());
        let bridge = ActivePeer::new(&peer);
        assert_eq!((&bridge.cells[2][..], &bridge.copy[..]), ("BitTorrent", "203.0.113.7:6881"));
    }

    #[test]
    fn rows_are_nested_in_natural_order_and_share_single_directories() {
        let mut t = tree(&[
            "Disc 10/a",
            "Disc 2/10",
            "Disc 2/9",
            "Disc 2-x",
            "deep/er/still/one",
            "deep/er/still/two",
            "z",
            "B",
        ]);
        assert_eq!(shown(&t), ["Album", " deep/er/still", " Disc 2", " Disc 10", " B", " Disc 2-x", " z"]);
        let disc = at(&t, "Disc 2");
        t.open(disc, true);
        assert_eq!(shown(&t)[2..5], [" Disc 2", "  9", "  10"]);
        assert_eq!(t.nodes[0].total, 8);
        assert_eq!(t.children(disc).count(), 2);

        // A chain with a file at every level nests as deep as its paths allow.
        let long: Vec<String> = (0..1500).map(|n| "a/".repeat(n) + "f").collect();
        let mut t = tree(&long.iter().map(String::as_str).collect::<Vec<_>>());
        t.filter("f");
        assert_eq!((t.nodes.len(), t.visible().len()), (3000, 3000));
        assert_eq!(shown(&tree(&[])), ["Album"]);
    }

    #[test]
    fn checks_cover_directories_and_respect_the_filter() {
        let mut t =
            tree(&["Art/cover.png", "Disc 1/1.flac", "Disc 1/1.txt", "Disc 1/2.flac", "Disc 2/1.flac", "notes"]);
        assert_eq!(t.chosen(), Some(vec![]));
        let disc = at(&t, "Disc 1");
        t.toggle(disc);
        assert_eq!((t.check(0), t.check(disc)), (Check::Mixed, Check::Off));
        assert_eq!(t.chosen().unwrap(), ["Art", "Disc 2", "notes"]);
        t.toggle(at(&t, "2.flac"));
        assert_eq!(t.check(disc), Check::Mixed);
        assert_eq!(t.chosen().unwrap(), ["Art", "Disc 1/2.flac", "Disc 2", "notes"]);
        t.toggle(0);
        t.toggle(0);
        assert_eq!((t.check(0), t.chosen()), (Check::Off, None));

        t.filter("FLAC disc");
        assert_eq!(shown(&t), ["Album", " Disc 1", "  1.flac", "  2.flac", " Disc 2", "  1.flac"]);
        t.toggle(0);
        t.open(disc, false);
        assert_eq!(shown(&t).len(), 4);
        t.filter("");
        assert_eq!(shown(&t), ["Album", " Art", " Disc 1", " Disc 2", " notes"]);
        assert_eq!(t.chosen().unwrap(), ["Disc 1/1.flac", "Disc 1/2.flac", "Disc 2"]);
    }

    #[test]
    fn partial_files_contribute_bytes_once_to_every_ancestor() {
        let mut t = Tree::new(
            "Weights".into(),
            vec![FolderFile::new("a/b", 1), FolderFile::new("a/c", 9999)],
            vec![Some("b".into()), None],
        );
        assert_eq!(t.bar(0).unwrap().label(), "0.0%");
        t.sync(|p| (None, (p == "a/c").then(FileActivity::default)));
        for done in [2000, 1000, 2499] {
            t.report("a/c", Bar::default(), done);
        }
        for n in [0, at(&t, "a")] {
            assert_eq!(t.bar(n).unwrap().label(), "25.0%");
        }
        t.save("a/c", "c".into());
        assert_eq!(t.bar(0).unwrap().label(), "100.0%");
    }

    #[test]
    fn download_states_add_up() {
        let mut t = tree(&["Disc 1/a", "Disc 1/b/c", "Disc 1/b/d", "e"]);
        t.sync(|path| (None, path.starts_with("Disc 1/").then(FileActivity::default)));
        let (disc, b) = (at(&t, "Disc 1"), at(&t, "b"));
        let percent = |t: &Tree, node| t.bar(node).map(|b| b.label());
        assert_eq!((percent(&t, 0), percent(&t, disc)), (Some("0.0%".into()), Some("0.0%".into())));
        assert_eq!(percent(&t, at(&t, "e")), None, "nobody asked for this one");
        assert_eq!((t.actions(disc), t.active(b)), (vec![Action::Cancel], Some("Disc 1/b/c")));
        for (path, local) in [("Disc 1/b/c", "/out/Album/Disc 1/b/c"), ("Disc 1/b/d", "/out/Album/Disc 1/b/d")] {
            t.save(path, local.into());
            t.save(path, local.into());
        }
        assert_eq!((t.state(b), percent(&t, disc)), (Some(DownloadState::Complete), Some("71.4%".into())));
        for (node, local) in [(0, "/out/Album"), (disc, "/out/Album/Disc 1"), (b, "/out/Album/Disc 1/b")] {
            assert_eq!(t.local(node), Some(local.into()));
        }
        t.sync(|_| (None, None));
        assert_eq!((t.state(disc), percent(&t, 0)), (None, Some("69.0%".into())));
        assert_eq!(t.actions(at(&t, "a")), [Action::FilePriority(Priority::Normal), Action::Download, Action::Preview]);
        assert_eq!(t.local(at(&t, "a")), None);
    }
}
