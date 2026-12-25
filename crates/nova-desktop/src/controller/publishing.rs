use super::{keys, Controller, Field, Grid, Outcome, Ui};
use nova_core::{KeyInfo, Protection, PublishingPolicy};
use zeroize::Zeroizing;

pub(super) const ROLES: [&str; 4] = ["Publish files", "Add publishers", "Remove publishers", "Root administrators"];
const REVIEW: &str = "Review and publish";
const GENERATE: &str = "Generate a signing key";
const HELP: [&str; 4] = [
    "Publish new content and edit index metadata.",
    "These keys can add publishers. Leave empty for root approval only.",
    "These keys can remove publishers. Leave empty for root approval only.",
    "Change any permission or threshold, including root access. Keep backups of these keys.",
];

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

fn grid(keys: &[KeyInfo], public: &[String]) -> Grid {
    Grid::new(
        &[("Local name", 140), ("Public key", 0)],
        public.iter().map(|k| {
            let name = keys.iter().find(|v| &v.public_key == k).map_or("External", |v| &v.name);
            [name.to_string(), k.clone()]
        }),
    )
}

impl Controller {
    pub(super) fn publishing_keys(&mut self, ui: &dyn Ui, id: String, owner: Option<String>) {
        if let Err(e) = self.edit_permissions(ui, id, owner) {
            ui.alert("Publishing keys", &e)
        }
    }

    pub(super) fn choose_policy(
        &self,
        ui: &dyn Ui,
        prior: Option<&PublishingPolicy>,
        owner: Option<String>,
        editable: bool,
        draft: bool,
    ) -> Result<Option<PublishingPolicy>, String> {
        let node = &self.node;
        let mut keys = node.keys()?;
        if editable && keys.is_empty() {
            let Some(new) = keys::ask_new(ui, node) else { return Ok(None) };
            keys.push(keys::wait(ui, || new.create(node))?);
        }
        let mut policy = match prior {
            Some(p) => p.clone(),
            None if draft => {
                let public: Vec<_> = keys.iter().map(|k| k.public_key.clone()).collect();
                let table = grid(&keys, &public);
                let checks = vec![false; keys.len()];
                let fields = [
                    Field::Choice("Owner", keys.iter().map(|k| k.name.clone()).collect()),
                    Field::Checks("Additional publishing keys", &table, &checks),
                    Field::Text("Collaborator’s public key (optional)", ""),
                    Field::Check("Customize roles, thresholds or generate more keys", false),
                ];
                let Some(v) = ui.form(
                    "Publishing keys",
                    "The owner can publish and manage keys. Each publisher can sign independently by default.",
                    &fields,
                    "Continue",
                ) else {
                    return Ok(None);
                };
                let mut p = PublishingPolicy::single(
                    keys.iter().find(|k| k.name == v[0]).ok_or("Unknown key")?.public_key.clone(),
                );
                for (key, on) in public.into_iter().zip(v[1].bytes()) {
                    if on == b'1' && !p.publish.keys.contains(&key) {
                        p.publish.keys.push(key)
                    }
                }
                let extra = v[2].trim().to_ascii_lowercase();
                if !extra.is_empty() && !p.publish.keys.contains(&extra) {
                    p.publish.keys.push(extra)
                }
                p.normalize()?;
                if v[3] != "true" {
                    return Ok(Some(p));
                }
                p
            }
            None if owner.is_some() => PublishingPolicy::single(owner.unwrap()),
            None => {
                let Some(v) = ui.form(
                    "Shared publishing",
                    "Start with one owner. Add more keys and choose permissions on the next screen.",
                    &[Field::Choice("First owner", keys.iter().map(|k| k.name.clone()).collect())],
                    "Continue",
                ) else {
                    return Ok(None);
                };
                PublishingPolicy::single(keys.iter().find(|k| k.name == v[0]).ok_or("Unknown key")?.public_key.clone())
            }
        };
        let finish = if draft { "Save publishing keys" } else { REVIEW };
        loop {
            let mut options: Vec<_> = ROLES.iter().map(|s| s.to_string()).collect();
            if editable {
                options.extend([GENERATE.to_string(), finish.to_string()]);
            }
            let Some(v) =
                ui.form("Publishing keys", &summary(&policy), &[Field::Choice("Action", options)], "Continue")
            else {
                return Ok(None);
            };
            if editable && v[0] == finish {
                if let Err(e) = policy.normalize() {
                    ui.alert("Publishing keys", &e);
                    continue;
                }
                if prior == Some(&policy) {
                    ui.alert("Publishing keys", "Permissions are unchanged.");
                    continue;
                }
                break;
            }
            if editable && v[0] == GENERATE {
                if let Some(new) = keys::ask_new(ui, node) {
                    keys.push(keys::wait(ui, || new.create(node))?);
                }
                continue;
            }
            let i = ROLES.iter().position(|r| *r == v[0]).ok_or("Choose a role")?;
            let known: Vec<_> = policy.roles().into_iter().flat_map(|r| r.keys.iter().cloned()).collect();
            let role = [&mut policy.publish, &mut policy.mint, &mut policy.revoke, &mut policy.root]
                .into_iter()
                .nth(i)
                .unwrap();
            let mut public = role.keys.clone();
            if editable {
                for key in keys
                    .iter()
                    .map(|k| &k.public_key)
                    .chain(&known)
                    .chain(prior.iter().flat_map(|p| p.roles()).flat_map(|q| q.keys.iter()))
                {
                    if !public.contains(key) {
                        public.push(key.clone())
                    }
                }
            }
            let table = grid(&keys, &public);
            if !editable {
                ui.form(ROLES[i], HELP[i], &[Field::List("Keys", &table, 0, 160)], "Back");
                continue;
            }
            let checks: Vec<_> = public.iter().map(|k| role.keys.contains(k)).collect();
            let required = role.required.to_string();
            let fields = [
                Field::Checks("Allowed keys", &table, &checks),
                Field::Text("Add a collaborator’s public key (optional)", ""),
                Field::Text("Signatures required", &required),
            ];
            let Some(v) = ui.form(ROLES[i], HELP[i], &fields, "Apply") else { continue };
            let Ok(count) = v[2].trim().parse() else {
                ui.alert("Threshold", "Enter a whole number.");
                continue;
            };
            let mut selected: Vec<_> =
                public.into_iter().zip(v[0].bytes()).filter(|(_, b)| *b == b'1').map(|(key, _)| key).collect();
            let extra = v[1].trim().to_ascii_lowercase();
            if !extra.is_empty() && !selected.contains(&extra) {
                selected.push(extra)
            }
            role.keys = selected;
            role.required = count;
        }
        Ok(Some(policy))
    }

    fn edit_permissions(&mut self, ui: &dyn Ui, id: String, owner: Option<String>) -> Result<(), String> {
        let node = &self.node;
        let own = node.indexes()?.into_iter().find(|i| i.id == id);
        let prior = node.publishing_policy(&id)?;
        let draft = own.as_ref().is_some_and(|i| i.published.is_none()) && owner.is_none();
        let Some(policy) = self.choose_policy(ui, prior.as_ref(), owner, own.is_some(), draft)? else { return Ok(()) };
        if draft {
            node.save_draft_policy(&id, policy)?;
            self.status = "Publishing keys saved for first publication".into();
            self.refresh(true);
            return Ok(());
        }
        let keys = node.keys()?;
        let own = own.unwrap();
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
        let fields = if table.rows.is_empty() { vec![] } else { vec![Field::List("Changes", &table, 0, 160)] };
        if ui
            .form(
                "Review publishing permissions",
                &format!("{}\n{}\n\n{hint}", own.name, summary(&policy)),
                &fields,
                "Choose signing keys",
            )
            .is_none()
        {
            return Ok(());
        }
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
        self.sign_together(ui, id, &usable, hint, Some((parent, policy)), own.peered || own.encrypted);
        Ok(())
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
        if keys.is_empty() {
            return ui.alert("Signing keys", "Import an authorized signing key in Settings > Keys.");
        }
        let grid = Grid::new(
            &[("Signing key", 150), ("Public key", 0)],
            keys.iter().map(|k| [k.name.clone(), k.public_key.clone()]),
        );
        let prior = if matches!(&change, Some((None, _))) {
            None
        } else {
            match self.node.publishing_policy(&id) {
                Ok(p) => p,
                Err(e) => return ui.alert("Publishing keys", &e),
            }
        };
        let Some(policy) = change.as_ref().map(|(_, p)| p).or(prior.as_ref()) else { return };
        let enough = |checks: &[bool]| {
            let public: Vec<_> =
                keys.iter().zip(checks).filter(|(_, on)| **on).map(|(k, _)| k.public_key.clone()).collect();
            policy.has_approvals(prior.as_ref(), &public)
        };
        let mut checks = vec![true; keys.len()];
        if !enough(&checks) {
            return ui.alert("More approvals needed","This device needs enough signing keys to meet the existing thresholds. Check the roles or import missing keys in Settings > Keys.");
        }
        // Suggest a sufficient subset while leaving the final choice with the user.
        for i in (0..keys.len()).rev() {
            checks[i] = false;
            if !enough(&checks) {
                checks[i] = true
            }
        }
        loop {
            let Some(v) = ui.form("Sign and publish", hint, &[Field::Checks("Approvals", &grid, &checks)], "Publish")
            else {
                return;
            };
            checks = v[0].bytes().map(|b| b == b'1').collect();
            if enough(&checks) {
                break;
            }
            ui.alert("More approvals needed", "Select enough authorized keys for this operation.");
        }
        let mut credentials = vec![];
        for (k, _) in keys.iter().zip(checks).filter(|(_, on)| *on) {
            let secret = if k.protection == Protection::Passphrase {
                let Some(v) = ui.form("Unlock signing key", &k.name, &[Field::Secret("Passphrase")], "Unlock") else {
                    return;
                };
                Some(Zeroizing::new(v.into_iter().next().unwrap()))
            } else {
                None
            };
            credentials.push((k.name.clone(), secret));
        }
        if credentials.is_empty() {
            return ui.alert("Signing keys", "Select at least one key.");
        }
        self.job("Publishing index", move |node, _| {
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
