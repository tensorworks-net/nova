//! The key table on Create index. The draft contains only public keys and local IDs.
use super::{publishing::ROLES, Catalog, Nova};
use crate::view::short;
use nova_core::{IndexKeys, KeyKind, PublishingPolicy, Quorum, Secret};
use serde::{Deserialize, Serialize};

pub const ADD: [&str; 3] = ["+ Signing key", "+ Peering key", "+ Encryption key"];
pub const HEADINGS: [&str; 4] = ["Type", "Key", "Key ID", "Permissions"];
pub const ID_COLUMN: usize = 2;
pub const EMPTY: &str = "No keys added. You can choose a signing key when you first publish.";
pub const ROLES_SHORT: [&str; 4] = ["Publish files", "Add publishers", "Remove publishers", "Root administrator"];
pub const WARNINGS: [&str; 2] = [
    "Only peers with the peering key can exchange data for this index.",
    "Only peers with the encryption key can read file names, metadata and file contents.",
];
#[cfg(not(windows))]
pub const REQUIRED: &str = "Signatures required";
pub const GENERATE: &str = "Generate new key";
pub const EXTERNAL: &str = "Paste public key";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Key {
    Signing { name: String, public: String, roles: [bool; 4] },
    Peering { label: String, id: String },
    Encryption { label: String, id: String },
}

impl Key {
    pub fn signer(name: &str, public: &str) -> Self {
        Self::Signing { name: name.into(), public: public.into(), roles: [true, false, false, true] }
    }

    pub fn external(public: String) -> Self {
        Self::Signing { name: "External".into(), public, roles: [true, false, false, false] }
    }

    fn kind(&self) -> KeyKind {
        match self {
            Self::Signing { .. } => KeyKind::Signing,
            Self::Peering { .. } => KeyKind::Peering,
            Self::Encryption { .. } => KeyKind::Encryption,
        }
    }

    fn short_id(&self) -> &str {
        let public = match self {
            Self::Signing { public, .. } => public.as_str(),
            Self::Peering { id, .. } | Self::Encryption { id, .. } => id.split_once(':').map_or("", |(_, mark)| mark),
        };
        short(public)
    }

    pub fn cells(&self) -> [String; 4] {
        let (key, use_for) = match self {
            Self::Signing { name, roles, .. } => {
                let names: Vec<_> =
                    ROLES_SHORT.into_iter().zip(roles).filter_map(|(name, on)| on.then_some(name)).collect();
                let summary = if names.is_empty() { "Choose permissions".into() } else { names.join(", ") };
                (name.clone(), summary)
            }
            Self::Peering { label, .. } => (label.clone(), "Private peering".into()),
            Self::Encryption { label, .. } => (label.clone(), "Read encrypted files".into()),
        };
        [self.kind().label().into(), key, self.short_id().into(), use_for]
    }
}

/// The first two signing choices use the inline text box. Access keys
/// marked for generation are created only when the index is saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Input {
    Generate,
    External,
}

impl Input {
    pub fn labels(self) -> (&'static str, &'static str) {
        match self {
            Self::Generate => ("New signing key name", "Generate"),
            Self::External => ("Collaborator’s public key", "Add public key"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Choice {
    Type(Input),
    Add(Key),
}

/// Display columns are independent of the full key carried by the action.
#[derive(Clone, Debug, PartialEq)]
pub struct MenuLabel {
    pub name: String,
    pub id: String,
}

impl MenuLabel {
    fn action(name: String) -> Self {
        Self { name, id: String::new() }
    }

    /// The native menu also needs a plain title for type-ahead and accessibility.
    #[cfg(any(windows, target_os = "macos"))]
    pub fn title(&self) -> String {
        if self.id.is_empty() {
            self.name.clone()
        } else {
            format!("{}\t{}", self.name, self.id)
        }
    }
}

pub type Options = [Vec<(MenuLabel, Choice)>; 3];

pub fn options(catalog: &Catalog) -> Options {
    let mut signing = vec![
        (MenuLabel::action(format!("{GENERATE}…")), Choice::Type(Input::Generate)),
        (MenuLabel::action(format!("{EXTERNAL}…")), Choice::Type(Input::External)),
    ];
    for k in &catalog.keys {
        let key = Key::signer(&k.name, &k.public_key);
        signing.push((MenuLabel { name: k.name.clone(), id: key.short_id().into() }, Choice::Add(key)));
    }
    let access = |kind| {
        catalog
            .key_options(kind)
            .into_iter()
            .map(|(id, name)| {
                let shown = if id.is_empty() { "Generate on creation".into() } else { name.clone() };
                let key = if kind == KeyKind::Peering {
                    Key::Peering { label: shown, id }
                } else {
                    Key::Encryption { label: shown, id }
                };
                (MenuLabel { name, id: key.short_id().into() }, Choice::Add(key))
            })
            .collect()
    };
    [signing, access(KeyKind::Peering), access(KeyKind::Encryption)]
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Draft {
    pub rows: Vec<Key>,
    pub selected: Option<usize>,
    pub required: [usize; 4],
    pub input: Option<Input>,
    pub text: String,
}

impl Default for Draft {
    fn default() -> Self {
        Self { rows: vec![], selected: None, required: [1; 4], input: None, text: String::new() }
    }
}

impl Draft {
    pub fn restore(values: &[String]) -> Self {
        values.get(1).and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default()
    }

    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap()
    }

    pub fn access(&self) -> [bool; 2] {
        [KeyKind::Peering, KeyKind::Encryption].map(|kind| self.rows.iter().any(|r| r.kind() == kind))
    }

    pub fn can_add(&self) -> [bool; 3] {
        let [peering, encryption] = self.access();
        [self.input.is_none(), !peering, !encryption]
    }

    pub fn choose(&mut self, choice: &Choice) {
        match choice {
            Choice::Type(input) => self.input = Some(*input),
            Choice::Add(key) => self.add(key.clone()),
        }
    }

    pub fn add(&mut self, mut key: Key) {
        let same = |row: &Key| match (row, &key) {
            (Key::Signing { public: a, .. }, Key::Signing { public: b, .. }) => a == b,
            (a, b) => a.kind() == b.kind(),
        };
        let at = self.rows.iter().position(same);
        if let Key::Signing { roles, .. } = &mut key {
            self.cancel();
            // Only a local key added as the first signer gets root by default.
            roles[3] &= !self.rows.iter().any(|r| r.kind() == KeyKind::Signing);
        }
        self.selected = Some(at.unwrap_or_else(|| {
            self.rows.push(key);
            self.rows.len() - 1
        }));
    }

    pub fn cancel(&mut self) {
        self.text.clear();
        self.input = None;
    }

    pub fn remove(&mut self) {
        let Some(i) = self.selected.filter(|&i| i < self.rows.len()) else { return };
        self.rows.remove(i);
        self.selected = self.rows.len().checked_sub(1).map(|end| end.min(i));
        self.limit_counts();
    }

    pub fn roles(&self) -> Option<[bool; 4]> {
        match self.rows.get(self.selected?)? {
            Key::Signing { roles, .. } => Some(*roles),
            _ => None,
        }
    }

    pub fn toggle(&mut self, role: usize) {
        if let Some(Key::Signing { roles, .. }) = self.selected.and_then(|i| self.rows.get_mut(i)) {
            roles[role] = !roles[role];
            self.limit_counts();
        }
    }

    pub fn counts(&self) -> [usize; 4] {
        std::array::from_fn(|i| {
            self.rows.iter().filter(|r| matches!(r, Key::Signing { roles, .. } if roles[i])).count()
        })
    }

    fn limit_counts(&mut self) {
        let counts = self.counts();
        for (required, count) in self.required.iter_mut().zip(counts) {
            *required = (*required).min(count.max(1));
        }
    }

    pub fn resolve(&self, node: &Nova) -> Result<(IndexKeys, Option<PublishingPolicy>), String> {
        if let Some(input) = self.input {
            return Err(format!("Choose {} or cancel the unfinished key.", input.labels().1));
        }
        let mut access = IndexKeys::default();
        let mut groups = self.required.map(|required| Quorum { keys: vec![], required });
        let secret = |id: &str, parse: fn(&str) -> Result<Secret, String>| {
            if id.is_empty() {
                Ok(Secret::generate())
            } else {
                parse(&node.key_text(id)?)
            }
        };
        for key in &self.rows {
            match key {
                Key::Peering { id, .. } if access.peering.is_none() => {
                    access.peering = Some(secret(id, IndexKeys::parse_peering)?)
                }
                Key::Encryption { id, .. } if access.encryption.is_none() => {
                    access.encryption = Some(secret(id, IndexKeys::parse_encryption)?)
                }
                Key::Signing { roles, public, name } => {
                    if !roles.contains(&true) {
                        return Err(format!("Choose a permission for “{name}” or remove the key."));
                    }
                    for (group, on) in groups.iter_mut().zip(roles) {
                        if *on {
                            group.keys.push(public.clone());
                        }
                    }
                }
                _ => return Err(format!("Only one {} key is allowed.", key.kind().label().to_lowercase())),
            }
        }
        if groups.iter().all(|q| q.keys.is_empty()) {
            return Ok((access, None));
        }
        if groups[0].keys.is_empty() {
            return Err("Choose at least one signing key to publish files.".into());
        }
        if groups[3].keys.is_empty() {
            return Err("Choose at least one root administrator to manage signing permissions.".into());
        }
        for (group, role) in groups.iter().zip(ROLES) {
            if !(1..=group.keys.len().max(1)).contains(&group.required) {
                return Err(format!("Check the number of signatures required for {role}."));
            }
        }
        let [publish, mint, revoke, root] = groups;
        let mut policy = PublishingPolicy { publish, mint, revoke, root };
        policy.normalize()?;
        Ok((access, Some(policy)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_key_slots_are_independent_and_duplicate_keys_cannot_be_submitted() {
        let dir = tempfile::tempdir().unwrap();
        let node = Nova::open(dir.path()).unwrap();
        let options = options(&Catalog::read(&node).unwrap());
        for i in [1, 2] {
            let mut draft = Draft::default();
            let choice = &options[i][0].1;
            draft.choose(choice);
            draft.choose(choice);
            assert_eq!(draft.rows.len(), 1);
            assert!(!draft.can_add()[i]);
            let (keys, policy) = draft.resolve(&node).unwrap();
            assert_eq!((keys.peering.is_some(), keys.encryption.is_some()), (i == 1, i == 2));
            assert!(policy.is_none());
            draft.rows.push(draft.rows[0].clone());
            assert!(draft.resolve(&node).is_err());
            draft.remove();
            draft.remove();
            assert_eq!(draft.can_add(), [true; 3]);
        }
    }
}
