//! The window for an index that this device helps preserve.
use super::{size, Controller, Event, Field, Kept, Limit, Nova, Outcome, Pages, Progress, Ui};
use crate::graph::Meter;
use crate::history::{count, number};
use crate::limit::space;
use crate::view::{short, Action};
use nova_core::replication::{Policy, PreservationGroup, Status, STOPPED};

pub(super) const STOP: &str = "Stop preserving";
const LEAVE: &str = "Prepare to leave";
const STAY: &str = "Stay in the group";

/// An index that is not preserved yet has only the last two.
const TABS: &[&str] = &["Status", "Health", "Settings", "Advanced"];
const STATUS: usize = 0;
const HEALTH: usize = 1;
const SETTINGS: usize = 2;

#[derive(Clone, PartialEq)]
struct Values {
    budget: String,
    metadata: bool,
    content: bool,
    prioritize: bool,
    follow: bool,
    target: String,
    /// Name, failure domain and peer IDs.
    group: [String; 3],
    prefixes: String,
}

/// What to do when the window has closed.
#[derive(Clone, Copy, PartialEq)]
enum Ending {
    Stop,
    Leave(bool),
}

struct Preservation {
    title: String,
    known: bool,
    /// A bar with its value, and the facts below it.
    state: (&'static str, String, Option<Meter>),
    status: Vec<[String; 2]>,
    copies: Option<(String, Meter)>,
    health: Vec<[String; 2]>,
    error: Option<String>,
    leaving: Option<bool>,
    scale: Limit,
    old: Policy,
    saved: Values,
    now: Values,
    policy: Policy,
    ending: Option<Ending>,
}

pub(super) fn held_counts(metadata: u64, chunks: u64) -> String {
    let entries = count(metadata, "metadata entry", "metadata entries");
    let chunks = count(chunks, "file chunk", "file chunks");
    format!("{entries} · {chunks}")
}

/// What it is doing in a word or two. `running` is how far a pass is now.
fn state(x: &Status, running: Option<u8>) -> &'static str {
    let group = x.group.as_ref();
    if x.failed > 0 || group.is_some_and(|g| g.failed_handoffs > 0) {
        "Needs attention"
    } else if let Some(g) = group.filter(|g| g.leaving) {
        if x.checked_at > 0 && g.retained_chunks == 0 && g.unchecked == 0 {
            "Safe to leave"
        } else {
            "Preparing to leave"
        }
    } else if running.is_some_and(|percent| percent < 100) {
        "Copying"
    } else if x.checked_at == 0 {
        "Checking"
    } else if x.limited {
        "At capacity"
    } else if group.is_some_and(|g| g.below_domains > 0 || g.domains < x.policy.target as usize) {
        "Group below target"
    } else {
        "Up to date"
    }
}

fn coverage(x: &Status, running: Option<u8>) -> (&'static str, String, Option<Meter>) {
    let held = |enabled: bool, n: u64, total: u64| if enabled { (n.min(total), total) } else { (0, 0) };
    let (entries, metadata) = held(x.policy.metadata, x.metadata_held, x.metadata_total);
    let (chunks, content) = held(x.policy.content, x.chunks_held, x.chunks_total);
    let total = u128::from(metadata) + u128::from(content);
    let goal = running.unwrap_or(x.percent);
    let title = state(x, running);
    if total == 0 {
        return (title, format!("{goal}% of goal"), None);
    }
    let local = (u128::from(entries) + u128::from(chunks)) * 100 / total;
    let value =
        if local == u128::from(goal) { format!("{local}%") } else { format!("{local}% held · {goal}% of goal") };
    (title, value, Some(Meter::coverage(chunks, entries, total)))
}

fn status_facts(x: &Status) -> Vec<[String; 2]> {
    let held = |on: bool, held, total| {
        if on {
            format!("{} of {}", number(held), number(total))
        } else {
            "Not hosted".into()
        }
    };
    let limit = x.policy.budget.map_or_else(|| ", no limit".into(), |n| format!(" of {}", crate::limit::amount(n)));
    let mut facts = vec![
        ["Storage used".into(), space(x.used) + &limit],
        ["Metadata".into(), held(x.policy.metadata, x.metadata_held, x.metadata_total)],
        ["File chunks".into(), held(x.policy.content, x.chunks_held, x.chunks_total)],
        ["Version".into(), short(&x.version).into()],
    ];
    if let Some(g) = &x.policy.group {
        facts.push(["Group".into(), format!("{} · {}", g.name, g.domain)]);
    }
    facts
}

fn health_facts(x: &Status) -> Vec<[String; 2]> {
    let mut facts = vec![
        ["Target".into(), format!("{} copies", x.policy.target)],
        ["Below target".into(), number(x.below_target)],
        ["No other copy reported".into(), number(x.no_peer_claims)],
    ];
    for (name, n) in [
        ("Files from bridges", x.bridged),
        ("Files only in outside sources", x.external_only),
        ("Failed downloads", x.failed),
    ] {
        if n > 0 {
            facts.push([name.into(), number(n)]);
        }
    }
    if let Some(g) = &x.group {
        facts.extend([
            [
                "Group members".into(),
                format!("{} in {} failure domains · {} agree", g.members, g.domains, g.matching_peers),
            ],
            ["Group gaps".into(), {
                let [below, gone, unchecked] = [g.below_domains, g.unavailable, g.unchecked].map(number);
                format!("{below} below target · {gone} unavailable · {unchecked} unchecked")
            }],
            [
                "Chunks assigned here".into(),
                format!("{} · {} extra kept", number(g.assigned_chunks), number(g.retained_chunks)),
            ],
            [
                "Handoffs".into(),
                format!("{} verified · {} failed", number(g.verified_handoffs), number(g.failed_handoffs)),
            ],
        ]);
    }
    facts
}

impl Preservation {
    fn new(name: &str, status: Option<&Status>, running: Option<u8>, scale: Limit) -> Self {
        let old = status.map(|x| x.policy.clone()).unwrap_or_default();
        let group = old.group.clone().unwrap_or_default();
        let values = Values {
            budget: scale.show(old.budget),
            metadata: old.metadata,
            content: old.content,
            prioritize: old.prioritize,
            follow: old.follow,
            target: status.map(|_| old.target.to_string()).unwrap_or_default(),
            group: [group.name, group.domain, group.members.join(", ")],
            prefixes: old.prefixes.join(", "),
        };
        Self {
            title: format!("{} {name}", if status.is_some() { "Preserving" } else { "Help preserve" }),
            known: status.is_some(),
            state: status.map(|x| coverage(x, running)).unwrap_or_default(),
            status: status.map(status_facts).unwrap_or_default(),
            copies: status.filter(|x| x.observed > 0).map(|x| {
                let enough = x.observed.saturating_sub(x.below_target);
                (
                    format!("{} of {}", number(enough), number(x.observed)),
                    Meter::health(x.observed, x.below_target, x.no_peer_claims),
                )
            }),
            health: status.map(health_facts).unwrap_or_default(),
            error: status.filter(|x| x.failed > 0).and_then(|x| x.last_error.clone()).filter(|e| !e.is_empty()),
            // Leaving safely needs a list of members.
            leaving: status
                .filter(|x| x.policy.group.as_ref().is_some_and(|g| !g.members.is_empty()))
                .map(|x| x.group.as_ref().is_some_and(|g| g.leaving)),
            scale,
            policy: old.clone(),
            old,
            saved: values.clone(),
            now: values,
            ending: None,
        }
    }

    /// The place in [`TABS`] of a section on the screen.
    fn tab(&self, section: usize) -> usize {
        section + if self.known { 0 } else { SETTINGS }
    }

    /// The policy, or what is wrong and whether that is among the advanced settings.
    fn read(&self) -> Result<Policy, (String, bool)> {
        let now = &self.now;
        let list = |text: &str| -> Vec<String> {
            text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
        };
        let grouped = now.group.iter().any(|text| !text.trim().is_empty());
        // A limit that no text shows exactly stays as it was until it is changed.
        let budget = if self.known && now.budget == self.saved.budget {
            self.old.budget
        } else {
            self.scale.parse(&now.budget).map_err(|e| (e, false))?
        };
        let target = match now.target.trim() {
            "" => Policy::default_target(grouped),
            text => text.parse().map_err(|_| ("Enter target copies as a whole number.".to_owned(), false))?,
        };
        let prefixes = list(&now.prefixes.to_lowercase());
        let advanced = grouped || !prefixes.is_empty();
        let [name, domain, members] = &now.group;
        let policy = Policy {
            group: grouped.then(|| PreservationGroup {
                name: name.trim().into(),
                domain: domain.trim().into(),
                members: list(members),
            }),
            metadata: now.metadata,
            content: now.content,
            budget,
            prefixes,
            target,
            prioritize: now.prioritize,
            follow: now.follow,
        };
        policy.validate().map_err(|e| (e, advanced))?;
        Ok(policy)
    }
}

impl Pages for Preservation {
    fn title(&self) -> &str {
        &self.title
    }
    fn size(&self) -> (i32, i32) {
        (580, 536)
    }
    fn ok(&self) -> &str {
        if self.known {
            "Save"
        } else {
            "Preserve"
        }
    }
    fn tabs(&self) -> bool {
        true
    }
    fn aside(&self) -> Option<&str> {
        self.known.then_some(STOP)
    }
    fn done(&self) -> bool {
        self.ending.is_some()
    }
    fn names(&self) -> &'static [&'static str] {
        &TABS[self.tab(0)..]
    }

    fn hint(&self, section: usize) -> &str {
        match self.tab(section) {
            STATUS => "",
            HEALTH => "Peers report these copies, and may be out of date.",
            SETTINGS => "Enabled bridges may contact external networks for missing content.",
            _ => "Members of a group use the same name, target and peer IDs. Partitions are for use without a group.",
        }
    }

    fn fields(&self, section: usize) -> Vec<Field<'_>> {
        let now = &self.now;
        match self.tab(section) {
            STATUS => {
                let (state, percent, full) = &self.state;
                let mut fields = vec![Field::Meter(state, percent, full.as_ref()), Field::Facts(&self.status)];
                if let Some(leaving) = self.leaving {
                    fields.push(Field::Buttons(if leaving { &[STAY] } else { &[LEAVE] }));
                }
                fields.extend(self.error.as_deref().map(Field::Read));
                fields
            }
            HEALTH => vec![
                self.copies.as_ref().map_or(Field::Meter("No copies checked yet", "", None), |(text, full)| {
                    Field::Meter("Enough copies", text, Some(full))
                }),
                Field::Facts(&self.health),
            ],
            SETTINGS => vec![
                Field::Limit("Storage allocation", &now.budget, &self.scale),
                Field::Check("Host searchable metadata", now.metadata),
                Field::Check("Host file contents", now.content),
                Field::Check("Prioritize under-replicated data", now.prioritize),
                Field::Check("Automatically follow updates", now.follow),
                Field::Text("Target copies · blank for 3, or 4 in a group", &now.target),
            ],
            _ => vec![
                Field::Text("Preservation group", &now.group[0]),
                Field::Text("Failure domain of this device · e.g. building-a", &now.group[1]),
                Field::Text("Allowed peer IDs · include yours, separated by commas", &now.group[2]),
                Field::Text("Partitions · hex prefixes, separated by commas", &now.prefixes),
            ],
        }
    }

    fn keep(&mut self, section: usize, values: Vec<String>) {
        let tab = self.tab(section);
        let now = &mut self.now;
        let on = |i: usize| values[i] == "true";
        match tab {
            STATUS | HEALTH => (),
            SETTINGS => {
                (now.metadata, now.content, now.prioritize, now.follow) = (on(1), on(2), on(3), on(4));
                now.budget = values[0].trim().into();
                now.target = values[5].trim().into();
            }
            _ => {
                now.group = [0, 1, 2].map(|i| values[i].clone());
                now.prefixes.clone_from(&values[3]);
            }
        }
    }

    fn press(&mut self, ui: &dyn Ui, _: usize, button: &str) {
        self.ending = match button {
            STOP => ui
                .confirm(
                    "Stop preserving?",
                    "This releases the storage. Published files and saved downloads stay on disk.",
                    STOP,
                )
                .then_some(Ending::Stop),
            LEAVE => Some(Ending::Leave(true)),
            STAY => Some(Ending::Leave(false)),
            _ => None,
        };
    }

    fn check(&mut self, ui: &dyn Ui) -> Result<(), usize> {
        match self.read() {
            Ok(policy) => {
                self.policy = policy;
                Ok(())
            }
            Err((error, advanced)) => {
                ui.alert(Action::Preserve.label(), &error);
                Err(self.names().len() - if advanced { 1 } else { 2 })
            }
        }
    }
}

impl Controller {
    /// Preserve an index that you follow, or see, change or stop that.
    pub(super) fn preserve(&mut self, ui: &dyn Ui, id: String) {
        use Outcome::Message;
        // It can be opened from the sidebar, over the page of another index.
        let name = self.current.as_ref().and_then(|s| Some(s.catalog.followed(&id)?.name.clone()));
        let Some(name) = name else { return };
        let report = match self.node.replication_snapshot() {
            Ok(report) => report,
            Err(error) => return ui.alert(Action::Preserve.label(), &error),
        };
        let status = report.datasets.iter().find(|x| x.index_id == id);
        let known = status.is_some();
        let running = self.node.preserving().running.get(&id).copied();
        let drives = self.node.preservation_usage().unwrap_or_default();
        let sizes = drives.iter().filter_map(|d| nova_core::drive_size(&d.location.path));
        let scale = Limit::storage(sizes.reduce(u64::saturating_add));
        let mut pages = Preservation::new(&name, status, running, scale);
        let saved = ui.settings(&mut pages, 0);
        match pages.ending {
            Some(Ending::Stop) => {
                return self.job("Reclaiming space", move |n, _| {
                    n.remove_replication(&id)?;
                    Ok(Message(STOPPED.into()))
                })
            }
            Some(Ending::Leave(leaving)) => {
                return self.job("Telling the group", move |n, _| {
                    n.leave_group(&id, leaving)?;
                    Ok(Message(
                    if leaving {
                        "The other members are copying this data. Keep Nova running until the status is Safe to leave."
                    } else {
                        "Staying in the group"
                    }
                    .into(),
                ))
                })
            }
            None if !saved || (known && pages.policy == pages.old) => return,
            None => (),
        }
        self.start_preserving(id, name, pages.policy, known);
    }

    fn start_preserving(&mut self, id: String, name: String, policy: Policy, known: bool) {
        let root = Some(id.clone());
        let (bus, mut begun) = (self.bus.clone(), known);
        let job = self.start_job("Preserving dataset", "Preservation", move |_, n: &Nova, report| {
            let result = n.replicate_with_progress(&id, policy, |s| {
                // The first copy can take hours. The sidebar shows it from the start.
                if !std::mem::replace(&mut begun, true) {
                    bus.send(Event::Preserving);
                }
                report(
                    Progress {
                        name: name.clone(),
                        via: "Preservation",
                        blocks: None,
                        folder: None,
                        done: s.used,
                        total: s.policy.budget.unwrap_or_default(),
                        position: 1,
                        count: 1,
                    },
                    Some(Kept { metadata: s.metadata_held, chunks: s.chunks_held, percent: s.percent }),
                )
            });
            let status = match result {
                Err(e) if e == STOPPED => return Ok(Outcome::Message(e)),
                result => result?,
            };
            Ok(Outcome::Message(format!(
                "{} used · {} · {}",
                size(status.used),
                held_counts(status.metadata_held, status.chunks_held),
                count(status.failed, "failure", "failures")
            )))
        });
        self.active.get_mut(&job).unwrap().index_id = root;
    }
}

/// The window with made-up values, to look at.
#[cfg(all(test, windows))]
pub fn sample(known: bool) -> impl Pages {
    let group = nova_core::replication::GroupHealth {
        members: 5,
        domains: 3,
        matching_peers: 4,
        assigned_chunks: 9_120,
        retained_chunks: 14,
        verified_handoffs: 310,
        ..Default::default()
    };
    let status = Status {
        version: "8c1f0a52be77".into(),
        policy: Policy {
            budget: Some(20_000_000_000),
            target: 4,
            group: Some(PreservationGroup {
                name: "town-archive".into(),
                domain: "building-a".into(),
                members: vec!["7f3a91c0".into(), "b20de4f6".into()],
            }),
            ..Default::default()
        },
        group: Some(group),
        used: 12_420_000_000,
        metadata_held: 18_204,
        metadata_total: 18_204,
        chunks_held: 11_873,
        chunks_total: 24_310,
        observed: 42_514,
        below_target: 1_630,
        no_peer_claims: 212,
        percent: 64,
        ..Default::default()
    };
    Preservation::new("Mill Bend Archive", known.then_some(&status), known.then_some(64), Limit::storage(None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_coverage_is_separate_from_goal_progress() {
        let mut status = Status {
            metadata_held: 3,
            metadata_total: 4,
            chunks_held: 2,
            chunks_total: 6,
            percent: 100,
            limited: true,
            checked_at: 1,
            ..Default::default()
        };
        let (title, label, meter) = coverage(&status, None);
        assert_eq!((title, label.as_str()), ("At capacity", "50% held · 100% of goal"));
        assert_eq!(meter.unwrap().0.map(|p| p.2), [2, 3, 5]);
        status.policy.content = false;
        let (_, label, meter) = coverage(&status, Some(80));
        assert_eq!(label, "75% held · 80% of goal");
        assert_eq!(meter.unwrap().0.map(|p| p.2), [0, 3, 1]);
        assert!(coverage(&Status::default(), None).2.is_none());
    }

    #[test]
    fn preservation_counts_name_the_items_held() {
        assert_eq!(held_counts(0, 0), "0 metadata entries · 0 file chunks");
        assert_eq!(held_counts(1, 1), "1 metadata entry · 1 file chunk");
        assert_eq!(held_counts(1_234, 2), "1,234 metadata entries · 2 file chunks");
        let mut status = Status::default();
        status.policy.metadata = false;
        assert_eq!(status_facts(&status)[1], ["Metadata", "Not hosted"]);
    }

    #[test]
    fn counts_and_sizes_are_easy_to_read() {
        assert_eq!([0, 999, 1000, 1_234_567].map(number), ["0", "999", "1,000", "1,234,567"]);
        assert_eq!([12, 999_960, 3_300_000_000].map(space), ["12 B", "1.0 MB", "3.3 GB"]);
    }

    #[test]
    fn the_status_says_what_matters_most() {
        let done = Status { checked_at: 1, ..Default::default() };
        assert_eq!(state(&done, None), "Up to date");
        assert_eq!(state(&done, Some(100)), "Up to date", "a check of what is complete is not news");
        assert_eq!(state(&done, Some(40)), "Copying");
        assert_eq!(state(&Status::default(), None), "Checking");
        assert_eq!(state(&Status { limited: true, ..done.clone() }, None), "At capacity");
        assert_eq!(state(&Status { failed: 1, limited: true, ..done }, Some(40)), "Needs attention");
    }

    #[test]
    fn a_limit_between_two_texts_survives_a_save() {
        let policy = Policy { budget: Some(1_234_567_891), ..Default::default() };
        let status = Status { policy: policy.clone(), ..Default::default() };
        let mut pages = Preservation::new("A", Some(&status), None, Limit::storage(None));
        assert_eq!(pages.read().unwrap(), policy);
        pages.now.budget = "Max".into();
        assert_eq!(pages.read().unwrap().budget, None);
    }
}
