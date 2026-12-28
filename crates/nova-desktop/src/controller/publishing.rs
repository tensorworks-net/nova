use super::{keys, Controller, Field, Grid, Outcome, Ui};
use nova_core::{KeyInfo, Protection, PublishingPolicy};
use zeroize::Zeroizing;

pub(super) const ROLES: [&str; 4] = ["Publish files", "Add publishers", "Remove publishers", "Root administrators"];
fn summary(p: &PublishingPolicy) -> String {
    p.roles()
        .iter()
        .zip(ROLES)
        .map(|(q, role)| {
            if q.keys.is_empty() {
                format!("{role} · root only")
            } else {
                format!("{role} · {} of {}", q.required, q.keys.len())
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

const ADD: &str = "Add public key…";
const GENERATE: &str = "Generate key…";
const COPY: &str = "Copy public key";
pub(super) const SAVE: &str = "Save publishing keys";
pub(super) const REVIEW: &str = "Review and publish…";

struct Signer {
    public: String,
    name: String,
    roles: [bool; 4],
}

/// One row per signing key. Permissions and thresholds stay editable until approved.
pub(super) struct Permissions {
    node: std::sync::Arc<super::Nova>,
    pub prior: Option<PublishingPolicy>,
    pub draft: bool,
    pub editable: bool,
    table: Grid,
    requirements: Vec<[String; 2]>,
    signers: Vec<Signer>,
    selected: usize,
    counts: [String; 4],
    note: String,
    pub saved: bool,
    changed: bool,
}

impl Permissions {
    pub fn load(
        node: std::sync::Arc<super::Nova>,
        id: &str,
        editable: bool,
        draft: bool,
        owner: Option<String>,
    ) -> Result<Self, String> {
        let prior = node.publishing_policy(id)?;
        let keys = node.keys()?;
        let initial = prior.clone().or_else(|| owner.map(PublishingPolicy::single));
        let counts = std::array::from_fn(|i| initial.as_ref().map_or(1, |p| p.roles()[i].required).to_string());
        let mut this = Self {
            node,
            prior,
            draft,
            editable,
            signers: vec![],
            table: Grid::default(),
            requirements: vec![],
            selected: 0,
            counts,
            note: String::new(),
            saved: false,
            changed: false,
        };
        if let Some(p) = initial {
            for role in p.roles() {
                for public in &role.keys {
                    if this.signers.iter().any(|s| &s.public == public) {
                        continue;
                    }
                    let name = keys.iter().find(|k| k.public_key == *public).map_or("External", |k| &k.name);
                    this.signers.push(Signer {
                        public: public.clone(),
                        name: name.into(),
                        roles: p.roles().map(|q| q.keys.contains(public)),
                    });
                }
            }
        }
        if editable {
            for k in keys {
                if !this.signers.iter().any(|s| s.public == k.public_key) {
                    this.signers.push(Signer { public: k.public_key, name: k.name, roles: [false; 4] });
                }
            }
        }
        this.draw();
        Ok(this)
    }

    fn draw(&mut self) {
        self.requirements = ROLES
            .iter()
            .enumerate()
            .map(|(i, label)| {
                let count = self.signers.iter().filter(|key| key.roles[i]).count();
                [
                    label.to_string(),
                    if count == 0 { "Root only".into() } else { format!("{} of {count}", self.counts[i]) },
                ]
            })
            .collect();
        self.table = Grid::new(
            &[("Name", 115), ("Publish", 70), ("Add", 53), ("Remove", 78), ("Root", 57), ("Public key", 0)],
            self.signers.iter().map(|s| {
                let [publish, add, remove, root] = s.roles.map(|v| if v { "Yes".to_owned() } else { "—".to_owned() });
                [s.name.clone(), publish, add, remove, root, s.public.clone()]
            }),
        );
    }

    pub fn hint_text(&self) -> &str {
        if !self.note.is_empty() {
            return &self.note;
        }
        if !self.editable {
            return "Only a working copy can change publishing keys.";
        }
        if self.signers.is_empty() {
            return "Generate a signing key or add a collaborator’s public key.";
        }
        if self.draft && self.prior.is_none() && !self.signers.iter().any(|k| k.roles[3]) {
            return "Select your key and choose Grant all roles to make it an owner.";
        }
        "Root administrators can change any permission. Keep backups of their keys."
    }

    pub fn controls(&self, embedded: bool) -> Vec<Field<'_>> {
        let mut fields = vec![Field::List(
            if self.editable { "Select a key, then toggle its roles below" } else { "Authorized keys" },
            &self.table,
            self.selected,
            142,
        )];
        if self.editable {
            fields.push(Field::Buttons(&ROLES));
            fields.push(if self.draft && self.prior.is_none() {
                Field::Buttons(&["Grant all roles", ADD, GENERATE, COPY])
            } else {
                Field::Buttons(&[ADD, GENERATE, COPY])
            });
        } else {
            fields.push(Field::Buttons(&[COPY]));
        }
        fields.push(Field::Heading("Signatures required"));
        if self.editable {
            for (role, count) in ROLES.iter().zip(&self.counts) {
                fields.push(Field::Row(role, count, super::Editor::Text));
            }
        } else {
            fields.push(Field::Facts(&self.requirements));
        }
        if embedded && self.editable {
            fields.push(if self.draft { Field::Buttons(&[SAVE]) } else { Field::Buttons(&[REVIEW]) });
        }
        fields
    }

    pub fn capture(&mut self, values: &[String]) {
        self.selected = values[0].parse().unwrap_or(0);
        if self.editable {
            for (value, count) in values[4..].iter().zip(&mut self.counts) {
                self.changed |= value.trim() != count;
                *count = value.trim().to_owned();
            }
        }
    }

    pub fn policy(&self) -> Result<PublishingPolicy, String> {
        let role = |i: usize| -> Result<nova_core::Quorum, String> {
            let keys = self.signers.iter().filter(|s| s.roles[i]).map(|s| s.public.clone()).collect::<Vec<_>>();
            let required = self.counts[i].parse().map_err(|_| format!("Enter a whole number for {}.", ROLES[i]))?;
            if (required == 0 || required > keys.len()) && !(matches!(i, 1 | 2) && keys.is_empty() && required == 1) {
                return Err(format!(
                    "{} requires {required} signatures. Select enough keys or change the requirement.",
                    ROLES[i]
                ));
            }
            Ok(nova_core::Quorum { keys, required })
        };
        let mut p = PublishingPolicy { publish: role(0)?, mint: role(1)?, revoke: role(2)?, root: role(3)? };
        p.normalize()?;
        Ok(p)
    }

    pub fn dirty(&self) -> bool {
        self.changed && !self.policy().is_ok_and(|p| Some(&p) == self.prior.as_ref())
    }

    pub fn save(&mut self, id: &str) -> Result<(), String> {
        let p = self.policy()?;
        if self.node.publishing_policy(id)? != self.prior {
            return Err("Publishing keys changed. Reopen Index details to review them.".into());
        }
        self.node.save_draft_policy(id, p.clone())?;
        self.prior = Some(p);
        self.changed = false;
        self.saved = true;
        self.note = "Publishing keys saved for first publication.".into();
        Ok(())
    }

    pub fn action(&mut self, ui: &dyn Ui, button: &str) -> Result<(), String> {
        self.note.clear();
        if button == COPY {
            let key = self.signers.get(self.selected).ok_or("Select a key first.")?;
            if ui.try_copy(&key.public) {
                self.note = "Public key copied".into();
            }
            return Ok(());
        }
        if !self.editable {
            return Ok(());
        }
        if matches!(button, ADD | GENERATE) {
            let (name, public, local) = if button == GENERATE {
                let Some(new) = keys::ask_new(ui, &self.node) else { return Ok(()) };
                let node = &self.node;
                let k = keys::wait(ui, || new.create(node))?;
                (k.name, k.public_key, true)
            } else {
                let Some(v) = ui.form(
                    "Add public key",
                    "A new collaborator can publish files. You can change their roles here.",
                    &[Field::Text("Ed25519 public key", "")],
                    "Add key",
                ) else {
                    return Ok(());
                };
                let public = v[0].trim().to_ascii_lowercase();
                PublishingPolicy::single(public.clone()).normalize()?;
                ("External".into(), public, false)
            };
            if let Some(index) = self.signers.iter().position(|s| s.public == public) {
                self.selected = index;
                self.note = "This key is already listed.".into();
                return Ok(());
            }
            let owner = local && self.draft && self.prior.is_none() && !self.signers.iter().any(|s| s.roles[3]);
            self.selected = self.signers.len();
            self.signers.push(Signer { public, name, roles: [true, owner, owner, owner] });
        } else if button == "Grant all roles" && self.draft && self.prior.is_none() {
            let key = self.signers.get_mut(self.selected).ok_or("Select a key first.")?;
            key.roles = [true; 4];
        } else if let Some(i) = ROLES.iter().position(|&label| label == button) {
            let key = self.signers.get_mut(self.selected).ok_or("Select a key first.")?;
            key.roles[i] = !key.roles[i];
        } else {
            return Ok(());
        }
        self.changed = true;
        self.draw();
        Ok(())
    }
}

impl super::Pages for Permissions {
    fn title(&self) -> &str {
        "Publishing keys"
    }
    fn names(&self) -> &'static [&'static str] {
        &["Publishing keys"]
    }
    fn size(&self) -> (i32, i32) {
        (765, 570)
    }
    fn hint(&self, _: usize) -> &str {
        self.hint_text()
    }
    fn fields(&self, _: usize) -> Vec<Field<'_>> {
        self.controls(false)
    }
    fn keep(&mut self, _: usize, values: Vec<String>) {
        self.capture(&values)
    }
    fn press(&mut self, ui: &dyn Ui, _: usize, button: &str) {
        if let Err(e) = self.action(ui, button) {
            ui.alert("Publishing keys", &e)
        }
    }
    fn ok(&self) -> &str {
        "Review and publish"
    }
    fn check(&mut self, ui: &dyn Ui) -> Result<(), usize> {
        self.policy().map(|_| ()).map_err(|e| {
            ui.alert("Publishing keys", &e);
            0
        })
    }
}

impl Controller {
    pub(super) fn publishing_keys(&mut self, ui: &dyn Ui, id: String, owner: Option<String>) {
        let mut editor = match Permissions::load(self.node.clone(), &id, true, false, owner) {
            Ok(p) => p,
            Err(e) => return ui.alert("Publishing keys", &e),
        };
        while ui.settings(&mut editor, 0) {
            match editor.review(ui, &id) {
                Ok(Some(p)) => return p.submit(self),
                Ok(None) => (),
                Err(e) => ui.alert("Publishing keys", &e),
            }
        }
    }

    pub(super) fn sign_together(
        &mut self,
        ui: &dyn Ui,
        id: String,
        keys: &[&KeyInfo],
        hint: &str,
        change: Option<(Option<String>, PublishingPolicy)>,
        private: bool,
    ) {
        let prior = if matches!(change, Some((None, _))) {
            None
        } else {
            match self.node.publishing_policy(&id) {
                Ok(p) => p,
                Err(e) => return ui.alert("Publishing keys", &e),
            }
        };
        let Some(policy) = change.as_ref().map(|(_, p)| p).or(prior.as_ref()) else { return };
        match approvals(ui, keys, hint, prior.as_ref(), policy, None) {
            Ok(Some(credentials)) => Publication { id, change, private, credentials }.submit(self),
            Ok(None) => (),
            Err(e) => ui.alert("Signing keys", &e),
        }
    }
}

impl Permissions {
    pub fn review(&self, ui: &dyn Ui, id: &str) -> Result<Option<Publication>, String> {
        let node = &self.node;
        let policy = self.policy()?;
        let prior = node.publishing_policy(id)?;
        if self.prior != prior {
            return Err("Publishing keys changed. Reopen Index details to review them.".into());
        }
        let own = node.indexes()?.into_iter().find(|i| i.id == id).ok_or("This working copy was removed.")?;
        let keys = node.keys()?;
        let parent = own.published.map(|p| p.id);
        let hint = if parent.is_some() {
            "Publish permissions only. Pending file edits stay local. Root keys can change any role."
        } else {
            "Publish this index and its initial permissions. Select enough root and publishing keys."
        };
        let mut rows = vec![];
        for (i, (role, q)) in ROLES.iter().zip(policy.roles()).enumerate() {
            let before = prior.as_ref().map(|p| p.roles()[i]);
            let mut note = |action: &str, k: &String| {
                let name = keys.iter().find(|v| v.public_key == *k).map_or("External", |v| v.name.as_str());
                rows.push([format!("{action} {role}"), name.to_string(), k.clone()]);
            };
            for k in &q.keys {
                if before.is_none_or(|old| !old.keys.contains(k)) {
                    note("+", k)
                }
            }
            for k in before.into_iter().flat_map(|q| &q.keys) {
                if !q.keys.contains(k) {
                    note("−", k)
                }
            }
        }
        let table = Grid::new(&[("Role", 168), ("Name", 100), ("Public key", 0)], rows);
        let hint = format!("{}\n{}\n{hint}", own.name, summary(&policy));
        let eligible = prior.as_ref().unwrap_or(&policy);
        let usable: Vec<_> = keys
            .iter()
            .filter(|k| {
                let has = |q: &nova_core::Quorum| q.keys.contains(&k.public_key);
                has(&eligible.root)
                    || if parent.is_none() {
                        has(&eligible.publish)
                    } else {
                        has(&eligible.mint) || has(&eligible.revoke)
                    }
            })
            .collect();
        let Some(credentials) = approvals(ui, &usable, &hint, prior.as_ref(), &policy, Some(&table))? else {
            return Ok(None);
        };
        Ok(Some(Publication {
            id: id.into(),
            change: Some((parent, policy)),
            private: own.peered || own.encrypted,
            credentials,
        }))
    }
}

type Credentials = Vec<(String, Option<Zeroizing<String>>)>;
pub(super) struct Publication {
    id: String,
    change: Option<(Option<String>, PublishingPolicy)>,
    private: bool,
    credentials: Credentials,
}
fn approvals(
    ui: &dyn Ui,
    keys: &[&KeyInfo],
    hint: &str,
    prior: Option<&PublishingPolicy>,
    policy: &PublishingPolicy,
    review: Option<&Grid>,
) -> Result<Option<Credentials>, String> {
    if keys.is_empty() {
        return Err("Import an authorized signing key in Settings > Keys.".into());
    }
    let mut grid = Grid::new(
        &[("Signing key", 150), ("Public key", 0)],
        keys.iter().map(|k| [k.name.clone(), k.public_key.clone()]),
    );
    let enough = |checks: &[bool]| {
        let public: Vec<_> =
            keys.iter().zip(checks).filter(|(_, on)| **on).map(|(k, _)| k.public_key.clone()).collect();
        policy.has_approvals(prior, &public)
    };
    let mut checks = vec![true; keys.len()];
    if !enough(&checks) {
        return Err("This device needs enough signing keys to meet the existing thresholds. Check the roles or import missing keys in Settings > Keys.".into());
    }
    // Suggest a sufficient subset while leaving the final choice with the user.
    for i in (0..keys.len()).rev() {
        checks[i] = false;
        if !enough(&checks) {
            checks[i] = true
        }
    }
    grid.check_height = Some(148);
    loop {
        let mut fields = vec![];
        if let Some(table) = review.filter(|t| !t.rows.is_empty()) {
            fields.push(Field::List("Changes", table, 0, 128));
        }
        fields.push(Field::Checks("Approvals", &grid, &checks));
        let Some(v) = ui.form(
            if review.is_some() { "Review publishing permissions" } else { "Sign and publish" },
            hint,
            &fields,
            "Publish",
        ) else {
            return Ok(None);
        };
        checks = v.last().unwrap().bytes().map(|b| b == b'1').collect();
        if enough(&checks) {
            break;
        }
        ui.alert("More approvals needed", "Select enough authorized keys for this operation.");
    }
    let mut credentials = vec![];
    for (k, _) in keys.iter().zip(checks).filter(|(_, on)| *on) {
        let secret = if k.protection == Protection::Passphrase {
            let Some(v) = ui.form("Unlock signing key", &k.name, &[Field::Secret("Passphrase")], "Unlock") else {
                return Ok(None);
            };
            Some(Zeroizing::new(v.into_iter().next().unwrap()))
        } else {
            None
        };
        credentials.push((k.name.clone(), secret));
    }
    if credentials.is_empty() {
        return Err("Select at least one key.".into());
    }
    Ok(Some(credentials))
}
impl Publication {
    pub fn submit(self, controller: &mut Controller) {
        let Self { id, change, private, credentials } = self;
        controller.job("Publishing index", move |node, _| {
            let input: Vec<_> = credentials.iter().map(|(k, s)| (k.as_str(), s.as_ref().map(|p| p.as_str()))).collect();
            let published =
                node.publish_signed(&id, &input, change.as_ref().map(|(parent, p)| (parent.as_deref(), p.clone())))?;
            if published.seq == 0 {
                Ok(Outcome::FirstPublish { index_id: published.index_id, private })
            } else {
                Ok(Outcome::Message(format!("Published version {}", published.seq)))
            }
        });
    }
}
