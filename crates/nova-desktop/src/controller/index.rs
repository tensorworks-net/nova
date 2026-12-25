//! The Index details window.
mod vocabulary;
use super::{keys, metadata, Action, Controller, Field, Nova, Outcome, Page, Pages, Target, Ui};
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
const QUERY_GRAPH: &str = "Query graph…";
const ID_COPIED: &str = "Index ID copied";
const COPY_INVITE: &str = "Copy invite";
const COPY_STORAGE: &str = "Copy storage invite";
const COPY_KEYS: &str = "Copy keys";
const PERMISSIONS: &str = "Publishing keys…";
const CHECKOUT: &str = "Create working copy";
const UPDATE: &str = "Update working copy";
const DELETE: &str = "Delete index…";
const UNFOLLOW: &str = Action::Unfollow.label();
const COMPLETE: &str = "Fetch complete metadata";
const LIGHT: &str = "Lightweight follow";

/// What to do once the window is closed.
#[derive(Clone, Copy, PartialEq)]
enum Then {
    Delete,
    Unfollow,
    Fetch(bool),
    Permissions,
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

pub struct IndexWindow {
    node: Arc<Nova>,
    id: String,
    title: String,
    own: bool,
    light: bool,
    shared: bool,
    access: IndexAccess,
    /// Permanent ID (or a draft placeholder) and signer.
    facts: [String; 2],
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

    fn removal(&self) -> &'static [&'static str] {
        match (self.own, self.light, self.access.readable) {
            (true, ..) if self.shared => &[PERMISSIONS, UPDATE, DELETE],
            (true, ..) => &[PERMISSIONS, DELETE],
            (_, _, false) => &[UNFOLLOW],
            (_, true, _) => &[COMPLETE, PERMISSIONS, UNFOLLOW],
            _ if self.shared => &[LIGHT, PERMISSIONS, CHECKOUT, UNFOLLOW],
            _ => &[LIGHT, PERMISSIONS, UNFOLLOW],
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
        (860, 540)
    }

    fn saves(&self) -> bool {
        self.own
    }

    fn done(&self) -> bool {
        self.then.is_some()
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
            &["Overview", "History", "Metadata", "Vocabulary", "Index properties"]
        } else if self.access.readable {
            &["Overview", "History", "Vocabulary"]
        } else {
            &["Overview", "History"]
        }
    }

    fn hint(&self, section: usize) -> &str {
        match section {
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
        match section {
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
                    Field::Path("Founding key", signer),
                ];
                if self.published && self.access.readable {
                    fields.push(Field::Buttons(&[EXPORT_GRAPH, QUERY_GRAPH]));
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
        match section {
            OVERVIEW if self.own => self.now[0] = values.swap_remove(0),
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
        if section == VOCAB && self.own {
            if let Err(e) = self.vocabulary_action(ui, button) {
                ui.alert("Vocabulary", &e);
            }
            return;
        }
        let (node, id) = (&self.node, &self.id);
        if button == QUERY_GRAPH {
            let initial = "SELECT ?item ?title WHERE { ?item dct:title ?title } LIMIT 50";
            let Some(v) = ui.form(
                "SPARQL",
                "Query published graphs on this device. The result may include private metadata.",
                &[Field::Text("Query", initial), Field::Check("Include all readable indexes", false)],
                "Run",
            ) else {
                return;
            };
            match keys::wait(ui, || node.sparql((v[1] != "true").then_some(id.as_str()), &v[0])) {
                Ok(results) => {
                    let text = serde_json::to_string_pretty(&results).unwrap_or_default();
                    let preview = text.chars().take(16000).collect::<String>();
                    let note = if preview.len() < text.len() {
                        "Showing the beginning. Copy to get every result."
                    } else {
                        "Results from signed snapshots"
                    };
                    if ui.form("SPARQL", note, &[Field::Read(&preview)], "Copy results").is_some() {
                        ui.copy(&text);
                    }
                }
                Err(e) => ui.alert("SPARQL", &e),
            }
            return;
        }
        if button == EXPORT_GRAPH {
            if self.access.encrypted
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
                Ok(()) => self.note = "Exported the published graph".into(),
                Err(e) => ui.alert("Export JSON-LD", &e),
            }
            return;
        }
        let invite = |readable| keys::wait(ui, || node.invite(id, readable));
        let copied = match button {
            Field::COPY if self.published => Ok((self.facts[0].clone().into(), ID_COPIED)),
            COPY_INVITE => invite(true).map(|text| (text, "Invite copied · treat it like a password")),
            COPY_STORAGE => invite(false).map(|text| (text, "Storage invite copied")),
            COPY_KEYS => keys::wait(ui, || node.index_keys(id)).map(|keys| {
                let lines = [keys.peering_text(), keys.encryption_text()];
                let lines: Vec<&str> = lines.iter().flatten().map(|k| k.as_str()).collect();
                (lines.join("\n").into(), "Keys copied · store them somewhere safe")
            }),
            PERMISSIONS => {
                self.then = Some(Then::Permissions);
                return;
            }
            CHECKOUT | UPDATE => {
                self.then = Some(Then::Checkout);
                return;
            }
            COMPLETE | LIGHT => {
                self.then = Some(Then::Fetch(button == LIGHT));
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
                (_, true) => "Lightweight, records are fetched when needed",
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
            access,
            facts,
            published: s.catalog.index_id(id).is_some(),
            about,
            note: String::new(),
            vocab: Vocabulary::new(config.semantics),
            config_saved: false,
            saved: now.clone(),
            now,
            history: History::new(self.node.clone(), id, own.is_some()),
            then: None,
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
        match window.then {
            Some(Then::Permissions) => self.publishing_keys(ui, id, None),
            Some(Then::Checkout) => self.job("Updating working copy", move |n, _| {
                let updated = n.update_working_copy(&id)?;
                Ok(Outcome::Go(
                    Page::Index(updated.id),
                    None,
                    format!("Working copy at version {}", updated.published.unwrap().seq),
                ))
            }),
            Some(Then::Fetch(light)) => {
                if window.published {
                    self.fetch(Target::Text(window.facts[0].clone(), light, None), None);
                }
            }
            Some(then) => self.remove_index(id, then == Then::Delete, readers),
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
