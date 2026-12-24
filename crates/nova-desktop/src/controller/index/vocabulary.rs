//! Edit an index's vocabulary using the same forms on Windows and GTK.
use super::super::Grid;
use super::{metadata, Field, IndexWindow, Ui};
use nova_core::semantic::{self, Profile, Property, CLASSES, VOCABULARY};

pub(super) const VOCAB: usize = 3;
pub(super) const ABOUT: usize = 4;
const ADD: &str = "Add property…";
const EDIT: &str = "Edit property…";
const REMOVE: &str = "Unmap";
const IMPORT: &str = "Import…";
const CUSTOM: &str = "Custom type…";
const NO_CLASS: &str = "Any resource";
const OTHER: &str = "Custom property";

#[derive(Default)]
pub(super) struct Vocabulary {
    pub profile: Profile,
    pub original: Profile,
    pub about: String,
    pub initial_about: String,
    mappings: Grid,
    selected: usize,
    description: String,
}

impl Vocabulary {
    pub fn new(profile: Profile) -> Self {
        let mut rows = metadata::rows(&profile.about, &Default::default());
        for row in &mut rows {
            if let Some(id) = profile.about.get(&row.name).and_then(|v| v.get("@id")).and_then(|v| v.as_str()) {
                row.kind = metadata::REFERENCE;
                row.value = id.into();
            }
        }
        let about = metadata::encode(&rows);
        let mut v =
            Self { original: profile.clone(), profile, initial_about: about.clone(), about, ..Default::default() };
        v.refresh();
        v
    }

    fn refresh(&mut self) {
        let yes = |flag| if flag { "Yes".to_owned() } else { String::new() };
        self.mappings = Grid::new(
            &[("Property", 148), ("Shared property", 0), ("Required", 78), ("Single", 62), ("Allowed values", 126)],
            self.profile
                .properties
                .values()
                .map(|p| [p.display_name(), p.iri.clone(), yes(p.required), yes(p.single), p.allowed.join(", ")]),
        );
        self.selected = self.selected.min(self.mappings.rows.len().saturating_sub(1));
        self.description = self
            .profile
            .about
            .iter()
            .map(|(key, v)| format!("{key}   {}", v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())))
            .collect::<Vec<_>>()
            .join("\n");
        if self.description.is_empty() {
            self.description = "No index properties".into();
        }
    }

    pub fn changed(&self) -> bool {
        self.original != self.profile || self.initial_about != self.about
    }

    pub fn read(&self) -> Result<Profile, String> {
        let mut profile = self.profile.clone();
        let rows = metadata::decode(&self.about);
        profile.about = metadata::fields(&rows, &profile.about)?;
        for row in rows.iter().filter(|r| r.kind == metadata::REFERENCE && !r.value.trim().is_empty()) {
            profile.about.insert(row.name.trim().into(), serde_json::json!({"@id":row.value.trim()}));
        }
        Ok(profile)
    }

    pub fn fields(&self, own: bool) -> Vec<Field<'_>> {
        let current = if self.profile.class.is_empty() { NO_CLASS } else { &self.profile.class };
        let mut fields = if own {
            let options = std::iter::once(current)
                .chain(std::iter::once(NO_CLASS).chain(CLASSES.iter().copied().skip(1)).filter(|s| *s != current))
                .map(String::from)
                .collect();
            vec![Field::Choice("Resource type", options)]
        } else {
            vec![Field::Path("Resource type", current)]
        };
        fields.push(Field::List("Properties", &self.mappings, self.selected, 145));
        if own {
            fields.push(Field::Buttons(&[ADD, EDIT, REMOVE]));
            fields.push(Field::Buttons(&[IMPORT, CUSTOM]));
        } else {
            fields.push(Field::Read(&self.description));
        }
        fields
    }
    pub fn keep(&mut self, values: &[String]) {
        self.profile.class = if values[0] == NO_CLASS { String::new() } else { values[0].clone() };
        self.selected = values[1].parse().unwrap_or(0);
    }
}

impl IndexWindow {
    pub(super) fn vocabulary_action(&mut self, ui: &dyn Ui, button: &str) -> Result<(), String> {
        let mut cfg = self.draft_config()?;
        let selected = cfg.semantics.properties.keys().nth(self.vocab.selected).cloned();
        match button {
            IMPORT => {
                let mut sources = vec![];
                for i in self.node.indexes()? {
                    if i.id != self.id && !i.peered && !i.encrypted {
                        if let Some(p) = i.published {
                            sources.push((i.name, i.id, p.index_id));
                        }
                    }
                }
                for i in self.node.followed()? {
                    let a = self.node.index_access(&i.index_id)?;
                    if !a.peered && !a.encrypted {
                        sources.push((i.name, i.index_id.clone(), i.index_id));
                    }
                }
                if sources.is_empty() {
                    return Err("Publish or follow a public index to import its vocabulary.".into());
                }
                let indexes = Grid::indexes(sources.iter().map(|(name, _, root)| (name.as_str(), root.as_str())));
                let Some(values) = ui.form(
                    "Import vocabulary",
                    "Replace the current field types and mappings with a copy from this published index. Your index description stays.",
                    &[Field::List("Public index", &indexes, 0, 170)],
                    "Import",
                ) else { return Ok(()) };
                let Some((_, source, _)) = values[0].parse::<usize>().ok().and_then(|i| sources.get(i)) else {
                    return Ok(());
                };
                self.node.import_vocabulary(&self.id, source, &mut cfg)?;
            }
            CUSTOM => {
                let Some(v) = ui.form(
                    "Resource type",
                    "Enter a vocabulary term or an absolute IRI.",
                    &[Field::Text("Type", &cfg.semantics.class)],
                    "Apply",
                ) else {
                    return Ok(());
                };
                cfg.semantics.class = v[0].trim().into();
            }
            REMOVE => {
                if let Some(key) = selected {
                    cfg.semantics.properties.remove(&key);
                }
            }
            ADD | EDIT => {
                let key = if button == EDIT { selected.ok_or("Select a mapping first.")? } else { String::new() };
                let old = cfg.semantics.properties.get(&key).cloned().unwrap_or_default();
                let known = VOCABULARY.iter().any(|(p, _)| *p == old.iri);
                let custom = if known { "" } else { &old.iri };
                let mut choices: Vec<_> = VOCABULARY.iter().map(|(s, _)| s.to_string()).chain([OTHER.into()]).collect();
                if button == EDIT {
                    let first = if known { &old.iri } else { OTHER };
                    choices.sort_by_key(|p| p != first);
                }
                let allowed = serde_json::to_string(&old.allowed).unwrap_or_default();
                let mut fields = vec![
                    Field::Choice("Shared property", choices),
                    Field::Text("Custom property IRI", custom),
                    Field::Text("Display name (optional)", &old.label),
                    Field::Check("Required", old.required),
                    Field::Check("Single value", old.single),
                    Field::Text(
                        "Permitted values (optional JSON list)",
                        if old.allowed.is_empty() { "" } else { &allowed },
                    ),
                ];
                const AUTO: &str = "Create automatically";
                if button == ADD {
                    let unbound = super::keys::wait(ui, || self.node.unmapped_fields(&self.id, &cfg))?;
                    let available: Vec<_> = std::iter::once(AUTO.to_string()).chain(unbound).collect();
                    if available.len() > 1 {
                        fields.push(Field::Choice("Field to use", available));
                    }
                }
                let Some((next, alias)) = super::super::ask(
                    ui,
                    if button == ADD { "Add property" } else { "Edit property" },
                    "Leave the display name blank to derive it from the shared property.",
                    &fields,
                    "Apply",
                    |v| {
                        let mut next = cfg.clone();
                        let iri = if v[0] == OTHER { v[1].trim().to_string() } else { v[0].clone() };
                        if let Some(existing) = next.semantics.alias(&iri) {
                            if existing != key {
                                return Err("This property is already in the vocabulary. Choose Edit property.".into());
                            }
                        }
                        let alias = if button == EDIT {
                            key.clone()
                        } else if let Some(local) = v.get(6).filter(|k| k.as_str() != AUTO) {
                            local.clone()
                        } else {
                            super::keys::wait(ui, || self.node.property_key(&self.id, &next, &iri))?
                        };
                        let kind = semantic::property_type(&iri).unwrap_or(nova_core::query::FieldType::Text);
                        next.schema.entry(alias.clone()).or_insert(kind);
                        let allowed = if v[5].trim().is_empty() {
                            vec![]
                        } else {
                            serde_json::from_str(&v[5]).map_err(|_| "Use a JSON list of strings.")?
                        };
                        next.semantics.properties.insert(
                            alias.clone(),
                            Property {
                                iri,
                                label: v[2].trim().into(),
                                required: v[3] == "true",
                                single: v[4] == "true",
                                allowed,
                            },
                        );
                        next.validate()?;
                        Ok((next, alias))
                    },
                ) else {
                    return Ok(());
                };
                self.vocab.selected = next.semantics.properties.keys().position(|k| k == &alias).unwrap_or_default();
                cfg = next;
            }
            _ => return Ok(()),
        }
        cfg.validate()?;
        self.now[1] = metadata::encode(&metadata::type_rows(&cfg.schema));
        self.vocab.profile = cfg.semantics;
        self.vocab.refresh();
        Ok(())
    }
}
