//! The Index details window.
mod vocabulary;
use super::{keys, metadata, publishing, Action, Controller, Field, Nova, Outcome, Page, Pages, Ui};
use crate::history::{self, count, date, Line, Lines, Mark, Reader, Told, View};
use crate::paging::Held;
use nova_core::{Diff, IndexAccess, Version};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::thread::JoinHandle;
use vocabulary::{Vocabulary, ABOUT, VOCAB};

const OVERVIEW: usize = 0;
const HISTORY: usize = 1;
const SCHEMA: usize = 2;
const EXPORT_GRAPH: &str = "Export JSON-LD…";
const QUERY_GRAPH: &str = "Query graph";
const SIGNER_COPIED: &str = "Founding key copied";
const ID_COPIED: &str = "Index ID copied";
const COPY_INVITE: &str = "Copy invite";
const COPY_STORAGE: &str = "Copy storage invite";
const COPY_KEYS: &str = "Copy keys";
const PERMISSIONS: &str = "Publishing keys";
const CHECKOUT: &str = "Create working copy";
const UPDATE: &str = "Update working copy";
const DELETE: &str = "Delete index…";
const FORK: &str = "Fork index";
const UNFOLLOW: &str = Action::Unfollow.label();
const LIGHT: &str = "Lightweight follow";

/// What to do once the window is closed.
enum Then {
    Fork(String, Option<zeroize::Zeroizing<String>>),
    Delete,
    Unfollow,
    Checkout,
}

/// The version that stands for changes since the last one.
const DRAFT: &str = "";

/// The changes of a version, of which a long list holds a part.
#[derive(Default)]
struct Read {
    part: Option<Part>,
    loading: bool,
    error: Option<String>,
}

type Part = (Arc<Diff>, Held<Reader>);

/// Read the first changes. The list reads the others when it is scrolled to them.
fn part(node: &Arc<Nova>, diff: Diff, news: Arc<AtomicBool>) -> Result<Part, String> {
    let diff = Arc::new(diff);
    Ok((diff.clone(), Held::around(Reader { node: node.clone(), diff, news }, 0)?))
}

enum Got {
    Versions(Result<(Vec<Version>, Option<Part>), String>),
    Part(String, Result<Part, String>),
}

/// The versions of an index. Everything is read in the background, as old records can come from peers.
struct History {
    node: Arc<Nova>,
    id: String,
    own: bool,
    sender: mpsc::Sender<Got>,
    inbox: mpsc::Receiver<Got>,
    news: Arc<AtomicBool>,
    versions: Vec<Version>,
    /// Hashes in the order shown.
    order: Vec<String>,
    read: HashMap<String, Read>,
    view: View,
    readers: RefCell<Vec<JoinHandle<()>>>,
}

impl History {
    fn new(node: Arc<Nova>, id: &str, own: bool) -> Self {
        let (sender, inbox) = mpsc::channel();
        let view = View { summary: "Loading…".into(), ..Default::default() };
        let this = Self {
            node,
            id: id.into(),
            own,
            sender,
            inbox,
            news: Arc::default(),
            versions: vec![],
            order: vec![],
            read: HashMap::new(),
            view,
            readers: RefCell::default(),
        };
        let news = this.news.clone();
        this.start(move |node, id| {
            Got::Versions((|| {
                let draft = if own { Some(node.unpublished_diff(id)?) } else { None };
                let draft = draft.filter(|d| !d.changes.is_empty()).map(|diff| part(node, diff, news));
                Ok((node.versions(id)?, draft.transpose()?))
            })())
        });
        this
    }

    fn start(&self, read: impl FnOnce(&Arc<Nova>, &str) -> Got + Send + 'static) {
        let (node, id, sender, news) = (self.node.clone(), self.id.clone(), self.sender.clone(), self.news.clone());
        let reader = std::thread::spawn(move || {
            // The window can be closed by now.
            if sender.send(read(&node, &id)).is_ok() {
                news.store(true, Ordering::Release);
            }
        });
        let mut readers = self.readers.borrow_mut();
        readers.retain(|r| !r.is_finished());
        readers.push(reader);
    }

    fn load(&mut self, version: &str) {
        let read = self.read.entry(version.into()).or_default();
        if read.loading {
            return;
        }
        (read.loading, read.error) = (true, None);
        let (version, news) = (version.to_owned(), self.news.clone());
        self.start(move |node, id| {
            let diff = if version == DRAFT { node.unpublished_diff(id) } else { node.version_diff(id, &version) };
            let part = diff.and_then(|diff| part(node, diff, news));
            Got::Part(version, part)
        });
    }

    fn update(&mut self) {
        while let Ok(got) = self.inbox.try_recv() {
            self.take(got);
        }
        // Changes that the list was scrolled to can bring other columns.
        let read = self.order.get(self.view.selected).and_then(|version| self.read.get_mut(version));
        if read.and_then(|read| read.part.as_mut()).is_some_and(|(_, held)| held.adopt()) {
            self.show();
        }
    }

    /// Stop reading. Windows cannot delete a file that is still being read.
    fn end(&mut self) -> Vec<JoinHandle<()>> {
        let mut readers = self.readers.take();
        let held = self.read.drain().filter_map(|(_, read)| read.part).map(|(_, held)| held);
        readers.extend(held.filter_map(|held| held.source().cloned()).map(|s| std::thread::spawn(move || s.end())));
        readers
    }

    fn take(&mut self, got: Got) {
        match got {
            Got::Versions(Err(e)) => {
                self.view.summary = "The history could not be read".into();
                self.view.lines = Lines { tail: Some(Line::new(Mark::Note, e, "")), ..Default::default() };
            }
            Got::Versions(Ok((versions, draft))) => {
                self.order = versions.iter().map(|v| v.id.clone()).collect();
                self.view.versions = versions
                    .iter()
                    .map(|v| {
                        let date = v.stored_at.map(date).unwrap_or_default();
                        [format!("Version {}", v.seq), date, count(v.count, "item", "items"), v.id.clone()]
                    })
                    .collect();
                self.versions = versions;
                if let Some(part) = draft {
                    self.order.insert(0, DRAFT.into());
                    self.view
                        .versions
                        .insert(0, ["Not published yet".into(), String::new(), String::new(), String::new()]);
                    self.read.insert(DRAFT.into(), Read { part: Some(part), ..Default::default() });
                }
                self.choose(0);
            }
            Got::Part(version, part) => {
                let read = self.read.entry(version.clone()).or_default();
                read.loading = false;
                match part {
                    Ok(part) => read.part = Some(part),
                    Err(e) => read.error = Some(e),
                }
                self.show();
            }
        }
    }

    fn choose(&mut self, row: usize) {
        self.view.selected = row;
        self.view.columns.clear();
        if let Some(version) = self.order.get(row).cloned() {
            // Long lists take room and are quick to read again.
            self.read.retain(|id, read| {
                let long = read.part.as_ref().is_some_and(|(diff, _)| diff.listed() >= 10_000);
                *id == version || !long
            });
            if self.read.get(&version).is_none_or(|r| r.error.is_some()) {
                self.load(&version);
            }
        }
        self.show();
    }

    fn show(&mut self) {
        let Some(version) = self.order.get(self.view.selected) else {
            self.view.lines = Lines::default();
            self.view.summary = if self.own { "Add files, then publish the first version." } else { "" }.into();
            return;
        };
        let Some(read) = self.read.get(version) else { return };
        let Some((diff, held)) = &read.part else {
            self.view.summary = if read.error.is_some() { "The changes could not be read" } else { "Loading…" }.into();
            let retry = read.error.as_ref().map(|e| Line::new(Mark::Retry, "Try again", e.as_str()));
            self.view.lines = Lines { tail: retry, ..Default::default() };
            return;
        };
        let left = diff.changes.total().saturating_sub(diff.listed() as u64);
        let tail = match &read.error {
            Some(e) => Some(Line::new(Mark::Retry, "Try again", e.as_str())),
            None if left > 0 => Some(Line::new(Mark::Note, format!("{} more", history::number(left)), "Not listed")),
            None => None,
        };
        self.view.summary = history::summary(&diff.changes);
        self.view.lines =
            Lines { head: history::settings(&diff.changes), count: diff.listed(), held: held.clone(), tail };
        self.view.add_columns();
    }

    fn told(&mut self, ui: &dyn Ui, told: Told) {
        // The list can show changes that did not come up here yet.
        self.update();
        match told {
            Told::Version(row) if row != self.view.selected => self.choose(row),
            Told::Version(_) => (),
            Told::CopyVersion(row) => {
                if let Some(hash) = self.order.get(row).filter(|v| !v.is_empty()) {
                    ui.copy(hash);
                }
            }
            Told::Line(row) => {
                let Some(line) = self.view.lines.get(row).cloned() else { return };
                let Some(version) = self.order.get(self.view.selected).cloned() else { return };
                match line.mark {
                    Mark::Retry => {
                        self.load(&version);
                        self.show();
                    }
                    Mark::Note => (),
                    _ => {
                        let change = self.view.lines.change(row);
                        let mut text = change.map_or_else(|| format!("{}\n", line.details()), history::details);
                        if let Some(url) = self.view.version_url(&line) {
                            text.push_str(&format!("\nVersion URL\n{url}\n"));
                        }
                        if ui.form("Change", &line.name, &[Field::Read(&text)], "Copy details").is_some() {
                            ui.copy(&format!("{}\n{text}", line.name));
                        }
                    }
                }
            }
        }
    }
}

const GRAPH: usize = 5;
const KEYS: usize = 6;
const RUN: &str = "Run query";
const COPY_RESULTS: &str = "Copy results";

struct Graph {
    query: String,
    all: bool,
    result: Option<String>,
    preview: String,
    note: String,
}

impl Default for Graph {
    fn default() -> Self {
        Self {
            query: "SELECT ?name WHERE { ?item rdfs:label ?name } ORDER BY ?name LIMIT 50".into(),
            all: false,
            result: None,
            preview: String::new(),
            note: String::new(),
        }
    }
}

fn graph_results(value: &serde_json::Value, raw: &str) -> (String, String) {
    if let (Some(fields), Some(rows)) = (value["head"]["vars"].as_array(), value["results"]["bindings"].as_array()) {
        let names: Vec<_> = fields.iter().filter_map(|f| f.as_str()).collect();
        let mut text = names.iter().map(|v| format!("?{v}")).collect::<Vec<_>>().join("    ");
        if rows.is_empty() {
            text.push_str("\nNo matching results.");
        }
        for row in rows {
            if text.len() > 64000 {
                break;
            }
            text.push('\n');
            let cells = names.iter().map(|&name| row[name]["value"].as_str().unwrap_or("—"));
            text.push_str(&cells.collect::<Vec<_>>().join("    "));
        }
        let note = format!(
            "{} from signed snapshots. Copy results includes the full SPARQL JSON.",
            count(rows.len() as u64, "result", "results")
        );
        return (text, note);
    }
    (raw.to_owned(), "Results from signed snapshots.".into())
}

impl Graph {
    fn fields(&self) -> Vec<Field<'_>> {
        let mut fields = vec![
            Field::Text("SPARQL query", &self.query),
            Field::Check("Include all readable indexes", self.all),
            if self.result.is_some() {
                Field::Buttons(&[RUN, COPY_RESULTS, EXPORT_GRAPH])
            } else {
                Field::Buttons(&[RUN, EXPORT_GRAPH])
            },
        ];
        if !self.preview.is_empty() {
            fields.extend([Field::Heading("Results"), Field::Read(&self.preview)]);
        }
        fields
    }

    fn keep(&mut self, values: &[String]) {
        if values[0] != self.query || self.all != (values[1] == "true") {
            self.query = values[0].clone();
            self.all = values[1] == "true";
            self.result = None;
            self.preview.clear();
            self.note.clear();
        }
    }

    fn action(&mut self, ui: &dyn Ui, node: &Nova, id: &str, encrypted: bool, button: &str) {
        match button {
            RUN => match keys::wait(ui, || node.sparql((!self.all).then_some(id), &self.query)) {
                Ok(results) => {
                    let text = serde_json::to_string_pretty(&results).unwrap_or_default();
                    let (display, note) = graph_results(&results, &text);
                    self.preview = display.chars().take(16000).collect();
                    self.note = if self.preview.len() < display.len() {
                        "Showing the beginning. Copy results for the complete output.".into()
                    } else {
                        note
                    };
                    self.result = Some(text);
                }
                Err(e) => {
                    self.result = None;
                    self.preview.clear();
                    self.note = "Query failed. Edit the query and try again.".into();
                    ui.alert("SPARQL", &e);
                }
            },
            COPY_RESULTS => {
                if self.result.as_ref().is_some_and(|v| ui.try_copy(v)) {
                    self.note = "Results copied".into();
                }
            }
            EXPORT_GRAPH => {
                if encrypted
                    && !ui.confirm(
                        "Export metadata?",
                        "This creates an unencrypted copy of the published metadata.",
                        "Export",
                    )
                {
                    return;
                }
                let Some(path) = ui.key_file("Export published graph", Some("nova.jsonld")) else { return };
                match keys::wait(ui, || node.export_jsonld(id, &path)) {
                    Ok(()) => self.note = "Exported this index’s published graph.".into(),
                    Err(e) => ui.alert("Export JSON-LD", &e),
                }
            }
            _ => (),
        }
    }
}

pub struct IndexWindow {
    node: Arc<Nova>,
    id: String,
    title: String,
    own: bool,
    light: bool,
    follow_changed: bool,
    graph: Graph,
    permissions: Result<publishing::Permissions, String>,
    shared: bool,
    access: IndexAccess,
    /// Permanent ID (or a draft placeholder) and signer.
    facts: [String; 2],
    copy_signer: bool,
    published: bool,
    about: String,
    note: String,
    saved: [String; 3],
    /// Name, schema and prefix length.
    now: [String; 3],
    config_saved: bool,
    vocab: Vocabulary,
    history: History,
    then: Option<Then>,
    publication: Option<publishing::Publication>,
}

impl IndexWindow {
    fn sharing(&self) -> &'static [&'static str] {
        match (self.published, self.access.peered || self.access.encrypted) {
            (_, false) => &[],
            (false, true) => &[COPY_KEYS],
            _ if !self.access.readable => &[COPY_STORAGE, COPY_KEYS],
            _ if self.access.encrypted => &[COPY_INVITE, COPY_STORAGE, COPY_KEYS],
            _ => &[COPY_INVITE, COPY_KEYS],
        }
    }

    fn section(&self, index: usize) -> usize {
        match self.names()[index] {
            QUERY_GRAPH => GRAPH,
            PERMISSIONS => KEYS,
            _ => index,
        }
    }

    fn removal(&self) -> &'static [&'static str] {
        match (self.own, self.light, self.access.readable) {
            (true, ..) if self.shared => &[UPDATE, DELETE],
            (true, ..) => &[DELETE],
            (_, false, true) if self.shared => &[CHECKOUT, FORK, UNFOLLOW],
            (_, _, true) => &[FORK, UNFOLLOW],
            _ => &[UNFOLLOW],
        }
    }

    fn change_mode(&mut self, ui: &dyn Ui) -> Result<(), String> {
        let light = !self.light;
        let node = &self.node;
        let id = &self.facts[0];
        let index = keys::wait(ui, || node.follow_index(id, light, |_, _| {}))?;
        self.follow_changed = true;
        self.light = light;
        self.title = index.name.clone();
        self.now[0] = index.name;
        self.about = format!("Version {}  ·  {}", index.seq, count(index.file_count, "item", "items"));
        self.note = if light {
            "Lightweight follow is on. Nova fetches metadata as needed."
        } else {
            "Complete metadata fetched. Nova will keep it up to date."
        }
        .into();
        self.shared = node.shared_publishing(id).unwrap_or(self.shared);
        self.permissions = publishing::Permissions::load(node.clone(), id, false, false, None);
        if let Ok(config) = node.index_config(id) {
            self.vocab = Vocabulary::new(config.semantics);
        }
        Ok(())
    }

    fn permission_action(&mut self, ui: &dyn Ui, button: &str) -> Result<(), String> {
        let Ok(editor) = &mut self.permissions else { return Ok(()) };
        match button {
            publishing::SAVE if editor.editable && editor.draft => editor.save(&self.id),
            publishing::REVIEW if editor.editable && !editor.draft => {
                let next = editor.policy()?;
                if editor.prior.as_ref() == Some(&next) {
                    return Err("Permissions are unchanged.".into());
                }
                if self.now != self.saved || self.vocab.changed() {
                    return Err(
                        "Choose Save to keep your index edits locally and review publishing permissions.".into()
                    );
                }
                self.publication = editor.review(ui, &self.id)?;
                Ok(())
            }
            _ => editor.action(ui, button),
        }
    }

    fn draft_config(&self) -> Result<nova_core::protocol::Config, String> {
        let depth = self.now[2].trim().parse().map_err(|_| "Enter the prefix length as a number from 0 to 6.")?;
        let schema = metadata::types(&metadata::decode(&self.now[1]))?;
        let config = nova_core::protocol::Config { schema, depth, semantics: self.vocab.read()?, ..Default::default() };
        Ok(config)
    }
}

impl Pages for IndexWindow {
    fn title(&self) -> &str {
        &self.title
    }

    fn size(&self) -> (i32, i32) {
        (920, 610)
    }

    fn saves(&self) -> bool {
        self.own
    }

    fn done(&self) -> bool {
        self.then.is_some() || self.publication.is_some()
    }

    fn news(&self) -> Option<Arc<AtomicBool>> {
        Some(self.history.news.clone())
    }

    fn update(&mut self) {
        self.history.update();
    }

    fn told(&mut self, ui: &dyn Ui, told: Told) {
        self.history.told(ui, told);
    }

    fn names(&self) -> &'static [&'static str] {
        if self.own {
            &["Overview", "History", "Metadata", "Vocabulary", "Index properties", QUERY_GRAPH, PERMISSIONS]
        } else if self.access.readable {
            &["Overview", "History", "Vocabulary", QUERY_GRAPH, PERMISSIONS]
        } else {
            &["Overview", "History"]
        }
    }

    fn hint(&self, section: usize) -> &str {
        match self.section(section) {
            GRAPH if !self.graph.note.is_empty()=>&self.graph.note,
            GRAPH if !self.published=>"This index has no signed snapshot yet.",
            GRAPH=>"Queries use signed snapshots on this device and can include private metadata. Export saves this index only.",
            KEYS=>self.permissions.as_ref().map_or("",|p|p.hint_text()),
            OVERVIEW if !self.note.is_empty() => &self.note,
            OVERVIEW => &self.about,
            SCHEMA if !self.own => "Shared properties and index description",
            SCHEMA => "Set field types here. Add properties or change their display names in Vocabulary.",
            VOCAB => "Choose shared properties for all entries. Display names are optional.",
            ABOUT => "Choose a property or enter its full IRI to describe this index.",
            _ => "",
        }
    }

    fn fields(&self, section: usize) -> Vec<Field<'_>> {
        match self.section(section) {
            GRAPH if !self.published => vec![Field::Read("Publish this index to query its graph or export JSON-LD.")],
            GRAPH => self.graph.fields(),
            KEYS => match &self.permissions {
                Ok(p) => p.controls(true),
                Err(e) => vec![Field::Read(e)],
            },
            OVERVIEW => {
                let name = &self.now[0];
                let [id, signer] = &self.facts;
                let mut fields = vec![
                    if self.own { Field::Text("Name", name) } else { Field::Path("Name", name) },
                    if self.published {
                        Field::Copyable("Index ID", id, self.note == ID_COPIED)
                    } else {
                        Field::Path("Index ID", id)
                    },
                    if self.published {
                        Field::Copyable("Founding key", signer, self.note == SIGNER_COPIED)
                    } else {
                        Field::Path("Founding key", signer)
                    },
                ];
                if !self.own && self.access.readable {
                    fields.push(Field::Toggle(LIGHT, self.light));
                    fields.push(Field::Path(
                        "Metadata",
                        if self.light {
                            "Fetched on demand. Turn off Lightweight follow to fetch complete metadata."
                        } else {
                            "Complete metadata. Turn on Lightweight follow to fetch updates on demand."
                        },
                    ));
                }
                fields
                    .extend([self.sharing(), self.removal()].into_iter().filter(|b| !b.is_empty()).map(Field::Buttons));
                fields
            }
            HISTORY => vec![Field::History(&self.history.view)],
            SCHEMA if !self.own => self.vocab.fields(false),
            VOCAB => self.vocab.fields(true),
            ABOUT => vec![Field::Table(
                metadata::Table::Values,
                &self.vocab.about,
                metadata::Picks::new(metadata::Table::Values, &metadata::decode(&self.vocab.about), None),
            )],
            _ => vec![
                Field::Table(
                    metadata::Table::Types,
                    &self.now[1],
                    metadata::Picks::new(
                        metadata::Table::Types,
                        &metadata::decode(&self.now[1]),
                        Some(&self.vocab.profile),
                    ),
                ),
                Field::Text("Minimum hash prefix length (0–6)", &self.now[2]),
            ],
        }
    }

    fn keep(&mut self, section: usize, mut values: Vec<String>) {
        match self.section(section) {
            GRAPH if self.published => self.graph.keep(&values),
            KEYS => {
                if let Ok(p) = &mut self.permissions {
                    p.capture(&values)
                }
            }
            OVERVIEW => {
                self.copy_signer = values.get(2).is_some_and(|v| v == Field::COPY);
                if self.own {
                    self.now[0] = values.swap_remove(0);
                }
            }
            VOCAB => self.vocab.keep(&values),
            ABOUT => self.vocab.about = values.swap_remove(0),
            SCHEMA if self.own => {
                self.now[2] = values.swap_remove(1);
                self.now[1] = values.swap_remove(0);
            }
            _ => (),
        }
    }

    fn press(&mut self, ui: &dyn Ui, section: usize, button: &str) {
        let section = self.section(section);
        if section == GRAPH && self.published {
            self.graph.action(ui, &self.node, &self.id, self.access.encrypted, button);
            return;
        }
        if section == KEYS {
            if let Err(e) = self.permission_action(ui, button) {
                ui.alert(PERMISSIONS, &e);
            }
            return;
        }
        if section == OVERVIEW && button == LIGHT && !self.own && self.access.readable {
            if let Err(e) = self.change_mode(ui) {
                self.note = "Follow mode unchanged.".into();
                ui.alert("Follow mode", &e);
            }
            return;
        }
        if section == VOCAB && self.own {
            if let Err(e) = self.vocabulary_action(ui, button) {
                ui.alert("Vocabulary", &e);
            }
            return;
        }
        let (node, id) = (&self.node, &self.id);
        let invite = |readable| keys::wait(ui, || node.invite(id, readable));
        let copied = match button {
            Field::COPY if self.published && self.copy_signer => Ok((self.facts[1].clone().into(), SIGNER_COPIED)),
            Field::COPY if self.published => Ok((self.facts[0].clone().into(), ID_COPIED)),
            COPY_INVITE => invite(true).map(|text| (text, "Invite copied · treat it like a password")),
            COPY_STORAGE => invite(false).map(|text| (text, "Storage invite copied")),
            COPY_KEYS => keys::wait(ui, || node.index_keys(id)).map(|keys| {
                let lines = [keys.peering_text(), keys.encryption_text()];
                let lines: Vec<&str> = lines.iter().flatten().map(|k| k.as_str()).collect();
                (lines.join("\n").into(), "Keys copied · store them somewhere safe")
            }),
            FORK if !self.own && self.access.readable => {
                let mut hint = String::from("Create an unpublished copy in My indexes with a new signing key. You’ll keep following the original.");
                if self.access.encrypted {
                    hint.push_str(
                        " Download all files first. Nova will store a separate copy encrypted with a new key.",
                    );
                } else if self.access.peered {
                    hint.push_str(" Download all files first. The copy will have its own peering key.");
                }
                let Some(name) = super::ask(
                    ui,
                    FORK,
                    &hint,
                    &[Field::Text("Index name", &format!("Fork of {}", self.title))],
                    FORK,
                    |v| {
                        node.check_index_name(&v[0])?;
                        Ok(v[0].trim().to_owned())
                    },
                ) else {
                    return;
                };
                let passphrase = if node.keystore().is_ok() {
                    None
                } else {
                    let Some(pass) = keys::ask_passphrase(ui, &name) else { return };
                    Some(pass)
                };
                self.then = Some(Then::Fork(name, passphrase));
                return;
            }
            CHECKOUT | UPDATE => {
                self.then = Some(Then::Checkout);
                return;
            }
            DELETE | UNFOLLOW => {
                let own = button == DELETE;
                if confirm_removal(ui, &self.title, own) {
                    self.then = Some(if own { Then::Delete } else { Then::Unfollow });
                }
                return;
            }
            _ => return,
        };
        match copied {
            Ok((text, note)) => {
                self.note = if ui.try_copy(&text) { note.into() } else { String::new() };
            }
            Err(e) => ui.alert(button, &e),
        }
    }

    /// Save here, so that an error leads back to the section it is about.
    fn check(&mut self, ui: &dyn Ui) -> Result<(), usize> {
        if !self.own {
            return Ok(());
        }
        let failed = |section, title: &str, e: String| {
            ui.alert(title, &e);
            section
        };
        let name = self.now[0] != self.saved[0];
        let schema = self.now[1..] != self.saved[1..] || self.vocab.changed();
        if name {
            self.node.check_index_name(&self.now[0]).map_err(|e| failed(OVERVIEW, "Name", e))?;
        }
        let changed = self.permissions.as_ref().is_ok_and(|p| p.dirty());
        if changed {
            self.permissions.as_ref().unwrap().policy().map_err(|e| failed(KEYS, PERMISSIONS, e))?;
        }
        if schema {
            let config = self.draft_config().map_err(|e| failed(SCHEMA, "Metadata schema", e))?;
            keys::wait(ui, || self.node.configure(&self.id, &config))
                .map_err(|e| failed(SCHEMA, "Metadata schema", e))?;
            self.config_saved = true;
            self.saved[1..].clone_from_slice(&self.now[1..]);
            self.vocab = Vocabulary::new(config.semantics);
        }
        if name {
            self.node.rename_index(&self.id, &self.now[0]).map_err(|e| failed(OVERVIEW, "Name", e))?;
            self.saved[0].clone_from(&self.now[0]);
        }
        if changed {
            let p = self.permissions.as_mut().unwrap();
            if p.draft {
                p.save(&self.id).map_err(|e| failed(KEYS, PERMISSIONS, e))?;
            } else {
                self.publication = Some(p.review(ui, &self.id).map_err(|e| failed(KEYS, PERMISSIONS, e))?.ok_or(KEYS)?);
            }
        }
        Ok(())
    }
}

pub(super) fn confirm_removal(ui: &dyn Ui, name: &str, own: bool) -> bool {
    let (title, ok) = if own { ("Delete index", "Delete") } else { ("Unfollow index", "Unfollow") };
    ui.confirm(title, &format!("Remove “{name}” from your library? Stored files will remain on disk."), ok)
}

impl Controller {
    fn index_window(&self, id: &str) -> Option<Result<IndexWindow, String>> {
        let s = self.current.as_ref()?;
        let own = s.catalog.own(id);
        let followed = s.catalog.followed(id);
        let name = own.map(|i| &i.name).or(followed.map(|i| &i.name))?;
        let access = match self.node.index_access(id) {
            Ok(access) => access,
            Err(e) => return Some(Err(e)),
        };
        let (facts, about) = if let Some(i) = own {
            let items = count(i.file_count, "item", "items");
            match &i.published {
                Some(p) => (
                    [p.index_id.clone(), p.signer.clone()],
                    format!("{items}  ·  Version {} published {}\nLocal ID {}", p.seq, date(p.published_at), i.id),
                ),
                None => (
                    ["Set when you publish", "Chosen when you publish"].map(String::from),
                    format!("{items}  ·  Created {}\nLocal ID {}", date(i.created_at), i.id),
                ),
            }
        } else {
            let i = followed?;
            let kind = match (access.readable, i.light) {
                (false, _) => "Storage only",
                (_, true) => "Lightweight follow",
                _ => "Complete metadata",
            };
            (
                [i.index_id.clone(), i.signer.clone()],
                format!("{kind}  ·  Version {} received {}", i.seq, date(i.updated_at)),
            )
        };
        let config = if access.readable {
            match self.node.index_config(id) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            }
        } else {
            Default::default()
        };
        let now = [name.clone(), metadata::encode(&metadata::type_rows(&config.schema)), config.depth.to_string()];
        Some(Ok(IndexWindow {
            node: self.node.clone(),
            id: id.to_owned(),
            title: name.clone(),
            own: own.is_some(),
            shared: self.node.shared_publishing(id).unwrap_or(false),
            light: followed.is_some_and(|i| i.light),
            follow_changed: false,
            graph: Default::default(),
            permissions: publishing::Permissions::load(
                self.node.clone(),
                id,
                own.is_some(),
                own.is_some_and(|i| i.published.is_none()),
                None,
            ),
            access,
            facts,
            copy_signer: false,
            published: s.catalog.index_id(id).is_some(),
            about,
            note: String::new(),
            vocab: Vocabulary::new(config.semantics),
            config_saved: false,
            saved: now.clone(),
            now,
            history: History::new(self.node.clone(), id, own.is_some()),
            then: None,
            publication: None,
        }))
    }

    pub(super) fn index_details(&mut self, ui: &dyn Ui, id: String) {
        let mut window = match self.index_window(&id) {
            None => return,
            Some(Err(e)) => return ui.alert("Index details", &e),
            Some(Ok(window)) => window,
        };
        let before = window.saved.clone();
        let saved = ui.settings(&mut window, OVERVIEW);
        let readers = window.history.end();
        if let Some(p) = window.publication {
            return p.submit(self);
        }
        match window.then {
            Some(Then::Checkout) => self.job("Updating working copy", move |n, _| {
                let updated = n.update_working_copy(&id)?;
                Ok(Outcome::Go(
                    Page::Index(updated.id),
                    None,
                    format!("Working copy at version {}", updated.published.unwrap().seq),
                ))
            }),
            Some(Then::Fork(name, passphrase)) => self.job("Forking index", move |n, _| {
                let lock =
                    passphrase.as_ref().map_or(nova_core::KeyLock::Keystore, |p| nova_core::KeyLock::Passphrase(p));
                let fork = n.fork_index(&id, &name, lock)?;
                Ok(Outcome::Go(Page::Index(fork.id), None, format!("Created “{}” · Unpublished", fork.name)))
            }),
            Some(Then::Delete) => self.remove_index(id, true, readers),
            Some(Then::Unfollow) => self.remove_index(id, false, readers),
            // A schema can be saved before the name is refused.
            None if window.config_saved || (saved && window.now != before) || window.saved != before => {
                // Renaming a property changes the visible metadata without touching the file.
                if let Some(detail) = &self.detail {
                    let d = detail.borrow();
                    if let Some(hit) = d.hit.as_ref().filter(|h| h.index_id == id) {
                        let _ = self.relationships.send((d.id, hit.clone()));
                    }
                }
                self.status = "Saved · Publish to share the changes".into();
                self.navigation.invalidate();
                self.refresh(true);
            }
            None if window.follow_changed || window.permissions.is_ok_and(|p| p.saved) => {
                self.status = if window.follow_changed {
                    if window.light {
                        "Lightweight follow enabled"
                    } else {
                        "Complete metadata fetched"
                    }
                } else {
                    "Publishing keys saved for first publication"
                }
                .into();
                self.navigation.invalidate();
                self.refresh(true);
            }
            None => (),
        }
    }

    /// Delete an index of your own or unfollow one. Other pages stay on the screen.
    pub(super) fn remove_index(&mut self, id: String, own: bool, readers: Vec<JoinHandle<()>>) {
        let shown = self.target.page == Page::Index(id.clone());
        self.job("Updating library", move |n, _| {
            if own {
                // Windows cannot delete a file that is still being read.
                readers.into_iter().for_each(|r| _ = r.join());
                n.delete_index(&id)?;
            } else {
                n.unfollow(&id)?;
            }
            let done = "Index removed".to_owned();
            Ok(if shown { Outcome::Go(Page::Library, None, done) } else { Outcome::Message(done) })
        });
    }
}

/// Only for tests that wait for the history.
#[cfg(test)]
pub(super) fn settle(pages: &mut dyn Pages) {
    let news = pages.news().unwrap();
    let start = std::time::Instant::now();
    while !news.swap(false, Ordering::AcqRel) {
        assert!(start.elapsed() < std::time::Duration::from_secs(20), "no news");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    pages.update();
}
