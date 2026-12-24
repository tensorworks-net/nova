//! The versions of an index above the changes of the selected one.
use super::form::url_menu;
use super::kit::*;
use super::table::{Cell, Hooks, Key, Lead, Look, Table, LIST};
use crate::history::{Mark, Told, View, LINE_COLUMNS, VERSION_COLUMNS};
use crate::view::Tone;
use objc2::rc::Retained;
use objc2_app_kit::*;
use std::cell::{Cell as Shared, RefCell};
use std::ops::Range;
use std::rc::Rc;

const VERSIONS_HEIGHT: f64 = 150.;

pub struct Pane {
    versions: Table,
    lines: Rc<Table>,
    summary: Retained<NSTextField>,
    copy: Retained<Push>,
    details: Retained<Push>,
    view: Rc<RefCell<View>>,
    told: Rc<RefCell<Option<Told>>>,
    /// Set while the lists change by themselves.
    quiet: Rc<Shared<bool>>,
    /// Lines that `set` asked for already.
    asked: RefCell<Option<Range<usize>>>,
}

/// Whether there is more to say about a change.
fn has_details(mark: Option<Mark>) -> bool {
    mark.is_some_and(|m| m.tone() != Tone::Plain)
}

impl Pane {
    pub fn new(area: &NSStackView, view: &View, pressed: impl Fn() + 'static) -> Self {
        let shown = Rc::<RefCell<View>>::default();
        let (told, quiet) = (Rc::<RefCell<Option<Told>>>::default(), Rc::<Shared<bool>>::default());
        let tell = {
            let (told, quiet) = (told.clone(), quiet.clone());
            Rc::new(move |what: Option<Told>| {
                // Something that was pressed goes first.
                let waits = matches!(
                    (&*told.borrow(), &what),
                    (Some(Told::Version(_) | Told::CopyVersion(_) | Told::Line(_)), Some(Told::Seen(_)))
                );
                if let Some(what) = what.filter(|_| !quiet.get() && !waits) {
                    *told.borrow_mut() = Some(what);
                    pressed();
                }
            })
        };

        let columns: Vec<_> = VERSION_COLUMNS.into_iter().zip([148., 170., 84., 164.]).collect();
        let (rows, act) = (shown.clone(), tell.clone());
        let hooks = Hooks {
            cell: Box::new(move |row, col| {
                Cell::text(rows.borrow().versions.get(row).map(|v| v[col].clone()).unwrap_or_default())
            }),
            pick: Box::new(move |row| act(row.map(Told::Version))),
            ..Default::default()
        };
        let versions = Table::new(&columns, Look { grow: 3, ..LIST }, hooks);
        versions.frame.setBorderType(NSBorderType::LineBorder);
        height(&versions.frame, VERSIONS_HEIGHT);
        add_wide(area, &versions.frame);

        let head = line(6.);
        let summary = label("", TEXT, INK);
        head.addArrangedSubview(&summary);
        head.addArrangedSubview(&spring());
        let (rows, act) = (shown.clone(), tell.clone());
        let copy = Push::new("Copy version ID", false, move || act(Some(Told::CopyVersion(rows.borrow().selected))));
        head.addArrangedSubview(&copy);

        let (rows, tones) = (shown.clone(), shown.clone());
        let hooks = Hooks {
            cell: Box::new(move |row, col| {
                let view = rows.borrow();
                let Some(line) = view.lines.get(row) else { return Cell::default() };
                let short = |text: &str| text.chars().take(400).collect::<String>();
                let mut cell = Cell::text(short(view.cell(line, col)));
                if col == 0 {
                    cell.leads.push(Lead::Sign(line.mark.sign(), CELL));
                }
                cell
            }),
            tone: Box::new(move |row| tones.borrow().lines.get(row).map_or(Tone::Plain, |l| l.mark.tone())),
            ..Default::default()
        };
        let lines = Rc::new(Table::new(&[(LINE_COLUMNS[0], 224.), (LINE_COLUMNS[1], 124.)], LIST, hooks));
        let (weak, act) = (Rc::downgrade(&lines), tell.clone());
        let details = Push::new("Details", false, move || act(weak.upgrade().and_then(|l| l.picked()).map(Told::Line)));
        head.addArrangedSubview(&details);
        add_wide(area, &head);
        lines.frame.setBorderType(NSBorderType::LineBorder);
        lines.frame.setContentHuggingPriority_forOrientation(1., NSLayoutConstraintOrientation::Vertical);
        add_wide(area, &lines.frame);

        let (rows, button) = (shown.clone(), details.clone());
        let (current, urls, seen) = (shown.clone(), shown.clone(), shown.clone());
        let [pick, open, look] = [(); 3].map(|_| tell.clone());
        lines.hook(move |hooks| {
            hooks.pick = Box::new(move |row| {
                let mark = row.and_then(|i| Some(rows.borrow().lines.get(i)?.mark));
                button.setEnabled(has_details(mark));
                if mark == Some(Mark::Retry) {
                    pick(row.map(Told::Line));
                }
            });
            hooks.open = Box::new(move |row| open(Some(Told::Line(row))));
            hooks.menu = Box::new(move |row| urls.borrow().urls(row).map(url_menu));
            hooks.key = Box::new(move |key, row| {
                let view = current.borrow();
                let line = view.lines.get(row).filter(|_| key == Key::Copy);
                line.map(|line| super::kit::copy(&line.name)).is_some()
            });
            hooks.seen = Box::new(move |range| {
                let lacks = seen.borrow().lines.lacks(&range);
                if lacks {
                    look(Some(Told::Seen(range)));
                }
            });
        });
        let pane =
            Self { versions, lines, summary, copy, details, view: shown, told, quiet, asked: RefCell::default() };
        pane.set(view);
        focus(&pane.versions.view);
        pane
    }

    pub fn first(&self) -> &NSView {
        &self.versions.view
    }

    pub fn take(&self) -> Option<Told> {
        self.told.take()
    }

    /// Change only what differs, so that the lists keep their place.
    pub fn set(&self, view: &View) {
        self.quiet.set(true);
        let old = self.view.replace(view.clone());
        if old.columns != view.columns {
            let same = old.columns.iter().zip(&view.columns).take_while(|(a, b)| a == b).count();
            self.lines.cut_columns(LINE_COLUMNS.len() + same);
            for title in view.columns.iter().skip(same) {
                self.lines.add_column(title, if matches!(title.as_str(), "Size" | "Files") { 108. } else { 154. });
            }
        }
        if old.versions != view.versions || self.versions.picked() != Some(view.selected) {
            let top = (old.versions.len() == view.versions.len()).then(|| self.versions.top());
            let picked = (!view.versions.is_empty()).then_some(view.selected);
            self.versions.show(view.versions.len(), picked, top);
            if let Some(row) = picked {
                self.versions.view.scrollRowToVisible(row as isize);
            }
        }
        self.copy.setEnabled(view.versions.get(view.selected).is_some_and(|v| !v[3].is_empty()));
        set_text(&self.summary, &view.summary);
        let same = old.selected == view.selected && old.versions == view.versions;
        let picked = self.lines.picked().filter(|_| same);
        self.lines.show(view.lines.len(), picked, same.then(|| self.lines.top()));
        self.quiet.set(false);
        // Another line may be in the selected place.
        self.details.setEnabled(has_details(picked.and_then(|i| Some(view.lines.get(i)?.mark))));
        // Lines that came into view while this was quiet.
        let seen = self.lines.in_view();
        let asked = self.asked.replace(Some(seen.clone())).filter(|_| same);
        // They can take a while, and are asked for once.
        if view.lines.lacks(&seen) && asked.as_ref() != Some(&seen) {
            self.lines.report(seen);
        }
    }
}
