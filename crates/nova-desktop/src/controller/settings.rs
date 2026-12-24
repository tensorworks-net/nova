use super::locations::{edit, edit_storage};
use super::{
    keys, reveal, size, Bus, Controller, DownloadLocation, Event, Field, Grid, Limit, Nova, Outcome, Told, Ui,
};
use crate::limit::amount;
use crate::preview;
use crate::system;
use crate::view::Action;
use nova_core::replication::{PreservationLocation, PreservationUsage};
use nova_core::{Bandwidth, StoredKey, MIN_BANDWIDTH};
use std::path::PathBuf;
use std::sync::{atomic::AtomicBool, Arc};

const ADD: &str = "Add…";
const EDIT: &str = "Edit…";
const DEFAULT: &str = "Make default";
const REMOVE: &str = "Remove";
const OPEN: &str = "Open config folder";
const NEW_ID: &str = "Generate new ID";
const NEW_KEY: &str = "Generate key…";
const DETAILS: &str = "Details…";
const EXPORT: &str = "Export…";
const IMPORT: &str = "Import…";

const SECTIONS: &[&str] =
    &["General", "Downloads", "Preservation", "Bandwidth", "Network", "Peer identity", "Keys", "Previews"];
const GENERAL: usize = 0;
const DOWNLOADS: usize = 1;
const PRESERVATION: usize = 2;
const BANDWIDTH: usize = 3;
const NETWORK: usize = 4;
const IDENTITY: usize = 5;
const KEYS: usize = 6;
const PREVIEWS: usize = 7;

/// The sections of a settings window. Changes wait here until the user saves.
pub trait Pages {
    fn title(&self) -> &str {
        Action::Settings.label()
    }
    fn size(&self) -> (i32, i32) {
        (760, 452)
    }
    /// Without it the window only closes.
    fn saves(&self) -> bool {
        true
    }
    /// Whether a button ended the window.
    fn done(&self) -> bool {
        false
    }
    /// Turns true when `update` has something to show.
    fn news(&self) -> Option<Arc<AtomicBool>> {
        None
    }
    fn update(&mut self) {}
    /// An action in [`Field::History`], which is always alone in its section.
    fn told(&mut self, _: &dyn Ui, _: Told) {}
    fn names(&self) -> &'static [&'static str];
    fn hint(&self, section: usize) -> &str;
    fn fields(&self, section: usize) -> Vec<Field<'_>>;
    /// Take the values of a section before leaving it.
    fn keep(&mut self, section: usize, values: Vec<String>);
    fn press(&mut self, ui: &dyn Ui, section: usize, button: &str);
    /// Validate before saving. An error names the section to correct.
    fn check(&mut self, ui: &dyn Ui) -> Result<(), usize>;
}

#[derive(Clone, PartialEq)]
struct Values {
    launch: bool,
    downloads: Vec<DownloadLocation>,
    storage: Vec<PreservationLocation>,
    limit: String,
    bandwidth: [String; 2],
    estimate: bool,
    private: bool,
    /// Extension, option, label and state.
    extensions: Vec<(&'static str, Option<&'static str>, &'static str, bool)>,
    new_id_on_start: bool,
}

pub struct Settings {
    node: Arc<Nova>,
    bus: Bus,
    system: PathBuf,
    config: PathBuf,
    config_text: String,
    usage: Vec<PreservationUsage>,
    used: String,
    peer_id: String,
    keys: Vec<StoredKey>,
    keys_hint: String,
    /// Changes to keys and previews are made at once, not on save.
    keys_changed: bool,
    saved: Values,
    now: Values,
    forget: Vec<PathBuf>,
    previews: Vec<preview::Handler>,
    selected: [usize; 4],
    lists: [Grid; 4],
    /// Sliders for storage in all locations and for speeds.
    scales: [Limit; 2],
    section: usize,
}

fn speed(scale: &Limit, text: &str) -> Result<Option<u64>, String> {
    let speed = scale.parse(text)?;
    if speed.is_some_and(|n| n < MIN_BANDWIDTH) {
        return Err(format!("Use at least {}.", scale.text(0)));
    }
    Ok(speed)
}

impl Settings {
    pub(super) fn load(node: Arc<Nova>, bus: Bus) -> Result<Self, String> {
        let usage = node.preservation_usage()?;
        // A full count fails while a drive is offline, which is when this window is needed.
        let report = node.replication_snapshot()?;
        // A key that cannot be read is replaced or imported here, so it must not keep the window closed.
        let identity = node.peer_identity();
        let bandwidth = node.bandwidth()?;
        let mut extensions = vec![];
        for e in node.extensions()? {
            extensions.push((e.id, None, e.name, e.enabled));
            extensions.extend(e.options.iter().map(|o| (e.id, Some(o.id), o.label, o.value)));
        }
        let scales = [Limit::storage(None), Limit::speed()];
        let values = Values {
            launch: system::launches(),
            downloads: node.download_locations()?,
            storage: usage.iter().map(|item| item.location.clone()).collect(),
            limit: scales[0].show(report.limit),
            bandwidth: [bandwidth.download, bandwidth.upload].map(|n| scales[1].show(n)),
            estimate: node.peer_estimate().is_some(),
            private: node.private_peers_only()?,
            extensions,
            new_id_on_start: identity.as_ref().is_ok_and(|i| i.new_id_on_start),
        };
        let config = std::path::absolute(node.directory()).map_err(|e| e.to_string())?;
        let count = report.datasets.len();
        let mut settings = Self {
            system: node.default_downloads_dir(),
            config_text: config.to_string_lossy().into_owned(),
            config,
            usage,
            used: format!(
                "{} used across {count} {}",
                size(report.used),
                if count == 1 { "dataset" } else { "datasets" }
            ),
            peer_id: identity.map_or_else(|e| e, |i| i.peer_id),
            keys: node.all_keys()?,
            keys_hint: keys::hint(&node),
            keys_changed: false,
            saved: values.clone(),
            now: values,
            forget: vec![],
            previews: preview::Library::load(node.directory()).handlers().to_vec(),
            selected: [0; 4],
            lists: Default::default(),
            scales,
            section: 0,
            node,
            bus,
        };
        settings.describe();
        Ok(settings)
    }

    fn describe(&mut self) {
        let downloads = self.now.downloads.iter().enumerate().map(|(i, item)| {
            [(if i == 0 { "Yes" } else { "" }).into(), item.alias.clone(), item.path.display().to_string()]
        });
        let storage = self.now.storage.iter().map(|item| {
            let used = match self.usage.iter().find(|u| u.location.path == item.path) {
                Some(PreservationUsage { used: Some(n), .. }) => size(*n),
                Some(_) => "Offline".into(),
                None => "New".into(),
            };
            let cap = item.limit.map_or_else(|| "No limit".into(), amount);
            [used, cap, item.path.display().to_string()]
        });
        self.scales[0] = Limit::storage(
            self.now.storage.iter().filter_map(|item| nova_core::drive_size(&item.path)).reduce(u64::saturating_add),
        );
        self.lists = [
            Grid::new(&[("Default", 76), ("Alias", 132), ("Path", 0)], downloads),
            Grid::new(&[("Used", 98), ("Limit", 106), ("Path", 0)], storage),
            keys::grid(&self.keys),
            Grid::new(
                &[("Name", 150), ("Shows", 0)],
                self.previews.iter().map(|handler| [handler.name().to_owned(), handler.shows()]),
            ),
        ];
        for (at, list) in self.selected.iter_mut().zip(&self.lists) {
            *at = (*at).min(list.rows.len().saturating_sub(1));
        }
    }

    fn press_keys(&mut self, ui: &dyn Ui, button: &str) {
        let node = &self.node;
        let changed = match button {
            NEW_KEY => keys::generate(ui, node),
            DETAILS => self.keys.get(self.selected[2]).and_then(|key| keys::details(ui, node, key)),
            EXPORT => {
                keys::export(ui, node, &self.keys);
                None
            }
            IMPORT => keys::import(ui, node),
            _ => None,
        };
        let Some(select) = changed else { return };
        self.keys_changed = true;
        match node.all_keys() {
            Ok(keys) => self.keys = keys,
            Err(e) => ui.alert("Keys", &e),
        }
        if let Some(at) = self.keys.iter().position(|k| k.id == select) {
            self.selected[2] = at;
        }
        self.describe();
    }

    /// Previews are added and removed at once, not on save.
    fn press_previews(&mut self, ui: &dyn Ui, button: &str) {
        let profile = self.node.directory();
        let done = if button == ADD {
            let Some(folder) = ui.files(Action::AddFolder).pop() else { return };
            preview::add(profile, &folder).map(Some)
        } else {
            let Some(handler) = self.previews.get(self.selected[3]) else { return };
            preview::remove(handler).map(|()| None)
        };
        self.previews = preview::Library::load(profile).handlers().to_vec();
        match done {
            Ok(Some(name)) => self.selected[3] = self.previews.iter().position(|p| p.name() == name).unwrap_or(0),
            Ok(None) => (),
            Err(error) => ui.alert("Previews", &error),
        }
        self.keys_changed = true;
        self.describe();
    }

    fn save(&mut self) -> Result<(), String> {
        let (node, now, was) = (&self.node, &self.now, &self.saved);
        if now.launch != was.launch {
            system::launch_at_login(now.launch)?;
        }
        if now.downloads != was.downloads || now.storage != was.storage {
            let storage = (now.storage != was.storage).then_some(now.storage.as_slice());
            node.set_locations(&now.downloads, storage, &self.forget)?;
        }
        if now.limit != was.limit {
            node.replication_limit(self.scales[0].parse(&now.limit)?)?;
        }
        if now.bandwidth != was.bandwidth {
            node.set_bandwidth(Bandwidth {
                download: speed(&self.scales[1], &now.bandwidth[0])?,
                upload: speed(&self.scales[1], &now.bandwidth[1])?,
            })?;
        }
        if now.new_id_on_start != was.new_id_on_start {
            node.set_new_peer_id_on_start(now.new_id_on_start)?;
        }
        if now.private != was.private {
            node.set_private_peers_only(now.private)?;
        }
        if now.estimate != was.estimate {
            node.set_peer_estimation(now.estimate)?;
        }
        for (new, old) in now.extensions.iter().zip(&was.extensions).filter(|(new, old)| new != old) {
            match *new {
                (id, Some(option), _, on) => node.set_option(id, option, on)?,
                // Private peers only already turned it off.
                (id, None, _, on) if !now.private => node.set_extension(id, on)?,
                _ => debug_assert!(!old.3 || now.private),
            }
        }
        Ok(())
    }
}

impl Pages for Settings {
    fn names(&self) -> &'static [&'static str] {
        SECTIONS
    }

    fn hint(&self, section: usize) -> &str {
        match section {
            GENERAL if cfg!(target_os = "macos") => "Nova then starts in the menu bar and shares your files.",
            GENERAL => "Nova then starts in the tray and shares your files.",
            PRESERVATION => "A lower limit can remove volunteer copies.",
            BANDWIDTH => "All transfers share these limits.",
            NETWORK => {
                "Bridges contact external sources or queue files in local clients. Private peers only disables all bridges and the peer estimate."
            }
            IDENTITY => "A new ID takes effect immediately. Your indexes and signing keys stay.",
            KEYS => &self.keys_hint,
            PREVIEWS => "A preview runs without network access and sees only the file that it shows.",
            _ => "",
        }
    }

    fn fields(&self, section: usize) -> Vec<Field<'_>> {
        let now = &self.now;
        let list =
            |label, i: usize| Field::List(label, &self.lists[i], self.selected[i], if i >= 2 { 220 } else { 116 });
        match section {
            GENERAL => vec![Field::Check(system::LAUNCH, now.launch)],
            DOWNLOADS => vec![
                list("Download locations", 0),
                Field::Buttons(if now.downloads.len() == 1 { &[ADD, EDIT] } else { &[ADD, EDIT, DEFAULT, REMOVE] }),
                Field::Path("Config folder", &self.config_text),
                Field::Buttons(&[OPEN]),
            ],
            PRESERVATION => vec![
                list("Preservation locations", 1),
                Field::Buttons(if now.storage.len() == 1 { &[ADD, EDIT] } else { &[ADD, EDIT, REMOVE] }),
                Field::Limit("Limit for all locations", &now.limit, &self.scales[0]),
                Field::Path("Storage", &self.used),
            ],
            BANDWIDTH => vec![
                Field::Limit("Download speed", &now.bandwidth[0], &self.scales[1]),
                Field::Limit("Upload speed", &now.bandwidth[1], &self.scales[1]),
            ],
            NETWORK => {
                let extensions = now.extensions.iter().map(|e| Field::Check(e.2, e.3));
                [Field::Check("Private peers only", now.private), Field::Check("Estimate active peers", now.estimate)]
                    .into_iter()
                    .chain(extensions)
                    .collect()
            }
            IDENTITY => vec![
                Field::Path("Peer ID", &self.peer_id),
                Field::Buttons(&[NEW_ID]),
                Field::Check("Generate a new peer ID on each restart", now.new_id_on_start),
            ],
            PREVIEWS => vec![
                list("Installed previews", 3),
                Field::Buttons(if self.previews.iter().any(|p| !p.is_built_in()) { &[ADD, REMOVE] } else { &[ADD] }),
            ],
            _ => vec![
                list("Signing, peering and encryption keys", 2),
                Field::Buttons(if self.keys.is_empty() {
                    &[NEW_KEY, IMPORT]
                } else {
                    &[NEW_KEY, DETAILS, EXPORT, IMPORT]
                }),
            ],
        }
    }

    fn keep(&mut self, section: usize, values: Vec<String>) {
        self.section = section;
        let now = &mut self.now;
        let on = |i: usize| values[i] == "true";
        let mut choose = |list: usize| {
            if let Some(i) = values[0].parse().ok().filter(|&i: &usize| i < self.lists[list].rows.len()) {
                self.selected[list] = i;
            }
        };
        match section {
            GENERAL => now.launch = on(0),
            DOWNLOADS => choose(0),
            PRESERVATION => {
                choose(1);
                now.limit = values[2].trim().to_owned();
            }
            BANDWIDTH => now.bandwidth = [values[0].trim().to_owned(), values[1].trim().to_owned()],
            NETWORK => {
                (now.private, now.estimate) = (on(0), on(1));
                for (i, item) in now.extensions.iter_mut().enumerate() {
                    item.3 = on(i + 2);
                }
            }
            IDENTITY => now.new_id_on_start = on(2),
            PREVIEWS => choose(3),
            _ => choose(2),
        }
    }

    fn press(&mut self, ui: &dyn Ui, section: usize, button: &str) {
        match section {
            KEYS => return self.press_keys(ui, button),
            PREVIEWS => return self.press_previews(ui, button),
            _ => (),
        }
        let now = &mut self.now;
        match (section, button) {
            (DOWNLOADS, OPEN) => {
                let (path, bus) = (self.config.clone(), self.bus.clone());
                std::thread::spawn(move || {
                    if let Err(e) = reveal(path, true) {
                        bus.send(Event::RevealFailed(e));
                    }
                });
            }
            (DOWNLOADS, ADD | EDIT) => {
                let (list, at) = (&mut now.downloads, &mut self.selected[0]);
                let editing = button == EDIT;
                let current = editing.then(|| &list[*at]);
                let Some((item, default)) = edit(ui, current, &self.system, editing && *at == 0) else { return };
                if editing {
                    list[*at] = item;
                } else {
                    *at = list.len();
                    list.push(item);
                }
                if default {
                    list.swap(0, *at);
                    *at = 0;
                }
            }
            (DOWNLOADS, DEFAULT) => now.downloads.swap(0, std::mem::take(&mut self.selected[0])),
            (DOWNLOADS, REMOVE) if now.downloads.len() > 1 => {
                now.downloads.remove(self.selected[0]);
            }
            (PRESERVATION, ADD | EDIT) => {
                let (list, at) = (&mut now.storage, &mut self.selected[1]);
                let editing = button == EDIT;
                let current = editing.then(|| &list[*at]);
                let Some(item) = edit_storage(ui, current, &self.config.join("replicas")) else { return };
                if editing {
                    list[*at] = item;
                } else {
                    *at = list.len();
                    list.push(item);
                }
            }
            (PRESERVATION, REMOVE) if now.storage.len() > 1 => {
                now.storage.remove(self.selected[1]);
            }
            (IDENTITY, NEW_ID) => match self.node.regenerate_peer_id() {
                Ok(identity) => self.peer_id = identity.peer_id,
                Err(e) => ui.alert("Peer identity", &e),
            },
            _ => (),
        }
        self.describe();
    }

    fn check(&mut self, ui: &dyn Ui) -> Result<(), usize> {
        if let Err(e) = self.scales[0].parse(&self.now.limit) {
            ui.alert("Volunteer storage limit", &e);
            return Err(PRESERVATION);
        }
        for text in &self.now.bandwidth {
            if let Err(e) = speed(&self.scales[1], text) {
                ui.alert("Bandwidth", &e);
                return Err(BANDWIDTH);
            }
        }
        let storage = &self.now.storage;
        self.forget = self
            .usage
            .iter()
            .filter(|u| u.used.is_none() && !storage.iter().any(|d| d.path == u.location.path))
            .map(|u| u.location.path.clone())
            .collect();
        if !self.forget.is_empty() {
            let paths = self.forget.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ");
            if !ui.confirm("Forget offline storage?", &format!("Nova cannot move objects from {paths}. Reconnect the drive to keep them, or forget it and try to fetch replacements from peers."), "Forget and save") {
                return Err(PRESERVATION);
            }
        }
        Ok(())
    }
}

impl Controller {
    /// Read everything first, so the window opens complete.
    pub(super) fn open_settings(&mut self) {
        if self.configuring.is_some() {
            return;
        }
        let (node, bus) = (self.node.clone(), self.bus.clone());
        let read = move || Ok(Outcome::Settings(Box::new(Settings::load(node, bus)?), None));
        self.configuring = Some(self.start_job("Reading settings", "", move |_, _, _| read()));
    }

    pub(super) fn settings(&mut self, ui: &dyn Ui, mut draft: Box<Settings>, error: Option<String>) {
        if let Some(error) = error {
            ui.alert(Action::Settings.label(), &error);
        }
        let section = draft.section;
        let saved = ui.settings(&mut *draft, section);
        self.configuring = None;
        if std::mem::take(&mut draft.keys_changed) {
            self.refresh(true);
        }
        if !saved || draft.now == draft.saved {
            return;
        }
        self.configuring = Some(self.start_job("Saving settings", "", move |_, _, _| match draft.save() {
            Ok(()) => Ok(Outcome::Message("Settings saved".into())),
            Err(error) => Ok(Outcome::Settings(draft, Some(error))),
        }));
    }
}
