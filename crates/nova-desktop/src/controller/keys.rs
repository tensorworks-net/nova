//! The dialogs behind Settings > Keys. A change returns the ID of the key to select, or an empty one.
use super::{Field, Grid, Nova, Pages, Ui};
use nova_core::{KeyBackup, KeyKind, KeyLock, Protection, StoredKey};
use zeroize::Zeroizing;

const USE_HELLO: &str = if cfg!(target_os = "macos") { "Use Touch ID…" } else { "Use Windows Hello…" };
const COPY_SECRET: &str = "Copy secret key";
const START_ASKING: &str = if cfg!(target_os = "macos") {
    "Ask with Touch ID or password before each publish"
} else {
    "Ask with Windows Hello before each publish"
};
const STOP_ASKING: &str = "Stop asking to publish";
const DROP_PASSPHRASE: &str = "Remove passphrase…";
const FILE_NAME: &str = "nova-keys.json";

pub(super) fn wait<T: Send>(ui: &dyn Ui, work: impl FnOnce() -> T + Send) -> T {
    let (mut work, mut result) = (Some(work), None);
    ui.wait(&mut || result = work.take().map(|work| work()));
    result.expect("the work ran")
}

fn count(n: usize) -> String {
    format!("{n} {}", if n == 1 { "key" } else { "keys" })
}

pub(super) fn hint(node: &Nova) -> String {
    match node.keystore() {
        Ok(()) => {
            "Only your account on this computer can read these keys. Export a backup in case you lose access.".into()
        }
        Err(e) => format!("No system keystore. Keys without a passphrase are stored unencrypted. {e}"),
    }
}

fn cells(key: &StoredKey) -> [String; 3] {
    let state = match key.protection {
        _ if !key.readable => "Cannot be read",
        Protection::None => "Not encrypted",
        Protection::Passphrase => "Passphrase",
        Protection::Keystore => "System keystore",
        Protection::Hello => nova_core::CONFIRMATION,
    };
    [key.kind.label().into(), key.title(), state.into()]
}

pub(super) fn grid<'a>(keys: impl IntoIterator<Item = &'a StoredKey>) -> super::Grid {
    super::Grid::new(&[("Type", 124), ("Name", 0), ("Protection", 156)], keys.into_iter().map(cells))
}

fn describe(key: &StoredKey) -> String {
    cells(key).join("   ·   ")
}

pub(super) struct NewKey {
    name: String,
    passphrase: Option<Zeroizing<String>>,
    ask: bool,
}

impl NewKey {
    pub fn create(&self, node: &Nova) -> Result<nova_core::KeyInfo, String> {
        let lock = match &self.passphrase {
            Some(passphrase) => KeyLock::Passphrase(passphrase),
            None if self.ask => KeyLock::Hello,
            None => KeyLock::Keystore,
        };
        node.generate_locked_key(&self.name, lock)
    }
}

pub(super) fn generate_named(ui: &dyn Ui, node: &Nova, name: &str) -> Result<Option<nova_core::KeyInfo>, String> {
    node.check_key_name(name)?;
    let key = if node.keystore().is_ok() {
        NewKey { name: name.into(), passphrase: None, ask: false }
    } else {
        let Some(passphrase) = ask_passphrase(ui, name) else { return Ok(None) };
        NewKey { name: name.into(), passphrase: Some(passphrase), ask: false }
    };
    wait(ui, || key.create(node)).map(Some)
}

pub(super) fn ask_passphrase(ui: &dyn Ui, name: &str) -> Option<Zeroizing<String>> {
    super::ask(
        ui,
        "Protect signing key",
        &format!("No system keystore is available. Leave both fields blank to store “{name}” unencrypted."),
        &[Field::Secret("Passphrase"), Field::Secret("Confirm passphrase")],
        "Generate",
        |v| {
            if v[0] != v[1] {
                return Err("The passphrases differ.".into());
            }
            Ok(Zeroizing::new(v[0].clone()))
        },
    )
}

pub(super) fn ask_new(ui: &dyn Ui, node: &Nova) -> Option<NewKey> {
    let title = "Generate signing key";
    if node.keystore().is_ok() {
        let mut fields = vec![Field::Text("Key name", "")];
        if node.hello_available() {
            fields.push(Field::Check(START_ASKING, false));
        }
        let hint = "A signing key proves that new versions of an index come from you.";
        let v = super::ask(ui, title, hint, &fields, "Generate", |v| {
            node.check_key_name(&v[0])?;
            Ok(v.to_vec())
        })?;
        let ask = v.get(1).is_some_and(|v| v == "true");
        return Some(NewKey { name: v[0].clone(), passphrase: None, ask });
    }
    super::ask(
        ui,
        title,
        "This computer has no keystore. Leave both passphrase fields blank to store the key unencrypted.",
        &[Field::Text("Key name", ""), Field::Secret("Passphrase"), Field::Secret("Confirm passphrase")],
        "Generate",
        |v| {
            node.check_key_name(&v[0])?;
            if v[1] != v[2] {
                return Err("The passphrases differ.".into());
            }
            Ok(NewKey { name: v[0].clone(), passphrase: Some(Zeroizing::new(v[1].clone())), ask: false })
        },
    )
}

pub(super) fn generate(ui: &dyn Ui, node: &Nova) -> Option<String> {
    let key = ask_new(ui, node)?;
    match wait(ui, || key.create(node)) {
        Ok(key) => Some(format!("signing:{}", key.public_key)),
        Err(e) => {
            ui.alert("Signing key", &e);
            None
        }
    }
}

struct KeyDetails<'a> {
    node: &'a Nova,
    key: &'a StoredKey,
    facts: Vec<[String; 2]>,
    indexes: Grid,
    actions: Vec<&'static str>,
    copy_public: bool,
    note: &'static str,
    changed: bool,
}

const ID_COPIED: &str = "Key ID copied";
const PUBLIC_COPIED: &str = "Public key copied";

impl Pages for KeyDetails<'_> {
    fn title(&self) -> &str {
        "Key details"
    }

    fn names(&self) -> &'static [&'static str] {
        &["Key details"]
    }

    fn saves(&self) -> bool {
        false
    }

    fn size(&self) -> (i32, i32) {
        let rows = if self.key.kind == KeyKind::Signing { 550 } else { 505 };
        (824, rows + if self.actions.is_empty() { 0 } else { 44 })
    }

    fn hint(&self, _: usize) -> &str {
        self.note
    }

    fn fields(&self, _: usize) -> Vec<Field<'_>> {
        let mut fields =
            vec![Field::Facts(&self.facts), Field::Copyable("Key ID", &self.key.id, self.note == ID_COPIED)];
        if self.key.kind == KeyKind::Signing {
            fields.push(Field::Copyable("Public key", self.key.public(), self.note == PUBLIC_COPIED));
        }
        if !self.actions.is_empty() {
            fields.push(Field::Buttons(&self.actions));
        }
        if self.indexes.rows.is_empty() {
            fields.push(Field::Path("Indexes", "None on this device"));
        } else {
            fields.push(Field::List("Indexes", &self.indexes, 0, 120));
        }
        fields
    }

    fn keep(&mut self, _: usize, values: Vec<String>) {
        self.copy_public = self.key.kind == KeyKind::Signing && values.get(2).is_some_and(|v| v == Field::COPY);
    }

    fn press(&mut self, ui: &dyn Ui, _: usize, button: &str) {
        let key = self.key;
        self.note = "";
        if button == Field::COPY {
            let (value, note) =
                if self.copy_public { (key.public(), PUBLIC_COPIED) } else { (key.id.as_str(), ID_COPIED) };
            if ui.try_copy(value) {
                self.note = note;
            }
        } else if self.actions.contains(&button) {
            if button == COPY_SECRET {
                match self.node.key_text(&key.id) {
                    Ok(text) => {
                        if ui.try_copy(&text) {
                            self.note = "Secret key copied · treat it like a password";
                        }
                    }
                    Err(e) => ui.alert(self.title(), &e),
                }
            } else {
                self.changed = protect(ui, self.node, key, button).is_some();
            }
        }
    }

    fn done(&self) -> bool {
        self.changed
    }

    fn check(&mut self, _: &dyn Ui) -> Result<(), usize> {
        Ok(())
    }
}

pub(super) fn details(ui: &dyn Ui, node: &Nova, key: &StoredKey) -> Option<String> {
    let [kind, name, protection] = cells(key);
    let mut facts = vec![
        ["Name".into(), name],
        ["Type".into(), kind],
        ["Algorithm".into(), key.kind.algorithm().into()],
        ["Protection".into(), protection],
    ];
    let mut actions = vec![];
    if key.kind == KeyKind::Signing {
        if key.readable {
            match key.protection {
                Protection::Hello => actions.push(STOP_ASKING),
                _ if node.hello_available() => actions.push(USE_HELLO),
                _ => (),
            }
            if key.protection == Protection::Passphrase && node.keystore().is_ok() {
                actions.push(DROP_PASSPHRASE);
            }
        }
    } else {
        facts.push(["Public key".into(), "None (shared secret)".into()]);
        if key.readable {
            actions.push(COPY_SECRET);
        }
    }
    let indexes =
        Grid::indexes(key.index_refs.iter().map(|(name, root)| (name.as_str(), root.as_deref().unwrap_or_default())));
    let mut details = KeyDetails { node, key, facts, indexes, actions, copy_public: false, note: "", changed: false };
    ui.settings(&mut details, 0);
    details.changed.then(|| key.id.clone())
}

fn protect(ui: &dyn Ui, node: &Nova, key: &StoredKey, button: &str) -> Option<()> {
    let lock = match button {
        USE_HELLO => {
            let warning = if cfg!(target_os = "macos") {
                "Resetting your keychain also removes access to this key. Export a backup first."
            } else {
                "Removing your Windows Hello PIN also removes access to this key. Export a backup first."
            };
            if !ui.confirm("Ask before each publish", warning, "Turn on") {
                return None;
            }
            KeyLock::Hello
        }
        STOP_ASKING | DROP_PASSPHRASE => KeyLock::Keystore,
        _ => return None,
    };
    let passphrase = if key.protection == Protection::Passphrase {
        let hint = if button == DROP_PASSPHRASE {
            "Enter the current passphrase to remove it and use the system keystore.".into()
        } else {
            describe(key)
        };
        let v = ui.form("Unlock key", &hint, &[Field::Secret("Passphrase")], "Unlock")?;
        Some(Zeroizing::new(v.into_iter().next()?))
    } else {
        None
    };
    let name = key.name.as_deref()?;
    match wait(ui, || node.protect_key(name, passphrase.as_ref().map(|p| p.as_str()), lock)) {
        Ok(_) => Some(()),
        Err(e) => {
            ui.alert("Signing key", &e);
            None
        }
    }
}

pub(super) fn export(ui: &dyn Ui, node: &Nova, keys: &[StoredKey]) {
    let title = "Export keys";
    let (keys, lost): (Vec<_>, Vec<_>) = keys.iter().partition(|k| k.readable);
    if keys.is_empty() {
        return ui.alert(title, "This computer cannot read any of these keys.");
    }
    let rows = grid(keys.iter().copied());
    let mut checked = vec![true; keys.len()];
    loop {
        let Some(v) = ui.form(
            title,
            "Anyone with this file and its passphrase can use the keys in it.",
            &[
                Field::Checks("Keys to export", &rows, &checked),
                Field::Secret("Passphrase · leave blank for an unencrypted file"),
                Field::Secret("Confirm passphrase"),
            ],
            "Export…",
        ) else {
            return;
        };
        let v = Zeroizing::new(v);
        checked.iter_mut().zip(v[0].chars()).for_each(|(on, c)| *on = c == '1');
        let ids: Vec<_> = keys.iter().zip(&checked).filter(|(_, on)| **on).map(|(k, _)| k.id.clone()).collect();
        if ids.is_empty() {
            ui.alert(title, "Choose at least one key.");
            continue;
        }
        if v[1] != v[2] {
            ui.alert(title, "The passphrases differ.");
            continue;
        }
        let Some(path) = ui.key_file(title, Some(FILE_NAME)) else { continue };
        match wait(ui, || node.export_keys(&path, &ids, Some(&v[1]), true)) {
            Ok(n) => {
                let mut text = format!("Saved {} to {}.", count(n), path.display());
                if !lost.is_empty() {
                    text.push_str(&format!(" Left out {} that this computer cannot read.", count(lost.len())));
                }
                return ui.alert(title, &text);
            }
            Err(e) => ui.alert(title, &e),
        }
    }
}

pub(super) fn import(ui: &dyn Ui, node: &Nova) -> Option<String> {
    let title = "Import keys";
    let backup = match KeyBackup::read(&ui.key_file(title, None)?) {
        Ok(backup) => backup,
        Err(e) => {
            ui.alert(title, &e);
            return None;
        }
    };
    let keystore = node.keystore().is_ok();
    loop {
        let mut fields = vec![];
        if backup.encrypted() {
            fields.push(Field::Secret("Passphrase of the file"));
        }
        if !keystore {
            fields.push(Field::Secret("New passphrase for signing keys · blank stores them unencrypted"));
            fields.push(Field::Secret("Confirm new passphrase"));
        }
        let v = match fields.is_empty() {
            true => vec![],
            false => ui.form(title, "Keys that are already on this device stay as they are.", &fields, "Import")?,
        };
        let v = Zeroizing::new(v);
        let (passphrase, new) = v.split_at(usize::from(backup.encrypted()));
        if new.first() != new.last() {
            ui.alert(title, "The passphrases differ.");
            continue;
        }
        let passphrase = passphrase.first().map(|s| s.as_str());
        match wait(ui, || node.import_keys(&backup, passphrase, new.first().map(|s| s.as_str()))) {
            Ok(result) => {
                let mut text = format!("Added {}.", count(result.added));
                if result.present > 0 {
                    text.push_str(&format!(" {} already here.", count(result.present)));
                }
                if result.added > 0 {
                    text.push_str(
                        " The file has no indexes. Follow an index with its invite to get it on this device.",
                    );
                }
                ui.alert(title, &text);
                return Some(String::new());
            }
            Err(e) => ui.alert(title, &e),
        }
        if fields.is_empty() {
            return None;
        }
    }
}
