use super::*;
use crate::detail::{Chosen, Tab};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

#[derive(Default)]
struct TestUi {
    draws: Cell<usize>,
    transfers_paused: Cell<bool>,
    alerts: Cell<usize>,
    typing: Cell<usize>,
    details: Cell<usize>,
    copied: RefCell<String>,
    picked: RefCell<Vec<PathBuf>>,
    answers: RefCell<VecDeque<Option<Vec<String>>>>,
    record: RefCell<String>,
    visits: RefCell<VecDeque<Visit>>,
    changed: RefCell<Vec<(usize, String)>>,
    chosen: RefCell<Vec<usize>>,
    shields: RefCell<Shields>,
}

/// What a user does in the settings window. True saves.
type Visit = Box<dyn FnOnce(&TestUi, &mut dyn Pages) -> bool>;

impl Ui for TestUi {
    fn draw(&self, _: &Screen) {
        self.draws.set(self.draws.get() + 1);
    }
    fn transfers_paused(&self, paused: bool) {
        self.transfers_paused.set(paused);
    }
    fn shields(&self, shields: &Shields) {
        self.shields.replace(shields.clone());
    }
    fn alert(&self, _: &str, _: &str) {
        self.alerts.set(self.alerts.get() + 1);
    }
    fn status(&self, _: &str, _: usize) {}
    fn focus_form(&self) {
        self.typing.set(self.typing.get() + 1);
    }
    fn pick(&self, row: usize) {
        self.chosen.borrow_mut().push(row);
    }
    fn transfer(&self, row: usize, shown: &Row) {
        self.changed.borrow_mut().push((row, shown.cells[PROGRESS].clone()));
    }
    fn settings(&self, pages: &mut dyn Pages, _: usize) -> bool {
        let visit = self.visits.borrow_mut().pop_front().expect("Unexpected settings window");
        visit(self, pages) && pages.check(self).is_ok()
    }
    fn quit(&self) {
        unreachable!()
    }
    fn form(&self, title: &str, hint: &str, fields: &[Field], ok: &str) -> Option<Vec<String>> {
        if ok == Action::CopyVersionUrl.label() {
            let [Field::Read(details)] = fields else { panic!("Expected a read-only record") };
            self.record.replace(format!("{title}\n{hint}\n{details}"));
        }
        self.answers.borrow_mut().pop_front().unwrap_or_else(|| panic!("Unexpected form: {title}"))
    }
    fn files(&self, _: Action) -> Vec<PathBuf> {
        self.picked.borrow().clone()
    }
    fn key_file(&self, _: &str, _: Option<&str>) -> Option<PathBuf> {
        self.picked.borrow().first().cloned()
    }
    fn detail(&self, _: Option<&Shared>) {
        self.details.set(self.details.get() + 1);
    }
    fn detail_changed(&self) {}
    fn download_changed(&self) {}
    fn copy(&self, text: &str) {
        *self.copied.borrow_mut() = text.into();
    }
}

fn setup(dir: &std::path::Path) -> (Controller, mpsc::Receiver<Event>, mpsc::Receiver<Read>) {
    let node = Arc::new(Nova::open(dir).unwrap());
    let (tx, events) = mpsc::channel();
    let bus = Bus(Arc::new(move |event| {
        let _ = tx.send(event);
    }));
    let (reads, queue) = mpsc::channel();
    let controller = Controller {
        navigation: navigation::Navigation::new(node.clone(), bus.clone()),
        node,
        bus,
        reads,
        peer_reads: mpsc::channel().0,
        generation: 0,
        latest: Arc::default(),
        selected: None,
        waiting: false,
        target: Location::default(),
        current: None,
        detail: None,
        folders: VecDeque::new(),
        next_detail: 0,
        relationships: mpsc::channel().0,
        next_job: 0,
        active: BTreeMap::new(),
        downloads: BTreeMap::new(),
        queue: Default::default(),
        status: String::new(),
        offline: None,
        configuring: None,
        typing: false,
        submitted: None,
        open: HashSet::new(),
        link: None,
        sought: None,
        shields: Shields::new(),
        shield_reads: 0,
        passes: BTreeMap::new(),
        ended: 0,
    };
    (controller, events, queue)
}

fn form(values: &[&str]) -> Option<Vec<String>> {
    Some(values.iter().map(|s| s.to_string()).collect())
}

/// The current values of a section, as the window would read them.
fn values(pages: &dyn Pages, section: usize) -> Vec<String> {
    let value = |field: &Field| match field {
        Field::Text(_, v) | Field::Limit(_, v, _) => v.to_string(),
        Field::Check(_, on) => on.to_string(),
        Field::List(_, _, i, _) => i.to_string(),
        Field::Path(_, v) | Field::Table(_, v, _) => v.to_string(),
        _ => String::new(),
    };
    pages.fields(section).iter().map(value).collect()
}

fn change(pages: &mut dyn Pages, section: usize, field: usize, value: &str) {
    let mut all = values(pages, section);
    all[field] = value.into();
    pages.keep(section, all);
}

fn press(ui: &TestUi, pages: &mut dyn Pages, section: usize, row: &str, button: &str, answer: &[&[&str]]) {
    ui.answers.borrow_mut().extend(answer.iter().map(|a| form(a)));
    change(pages, section, 0, row);
    let known = pages.fields(section).iter().any(|f| matches!(f, Field::Buttons(names) if names.contains(&button)));
    assert!(known, "{button}");
    pages.press(ui, section, button);
}

fn visit(ui: &TestUi, act: impl FnOnce(&TestUi, &mut dyn Pages) -> bool + 'static) {
    ui.visits.borrow_mut().push_back(Box::new(act));
}

#[test]
fn location_editor_stages_changes_and_download_to_only_affects_one_job() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, queue) = setup(dir.path());
    let ui = TestUi::default();
    let index = c.node.create_index("Demo").unwrap();
    let file = dir.path().join("file.txt");
    std::fs::write(&file, "test").unwrap();
    c.node.add_files(&index.id, &[file], &Default::default()).unwrap();
    let inbox = dir.path().join("inbox");
    let archive = dir.path().join("archive");
    let extra = dir.path().join("extra");
    c.node.set_downloads_dir(Some(&inbox)).unwrap();
    let library = Screen::load(&c.node, Location::default(), None).unwrap();
    assert!(library.catalog.download_options().is_empty());
    c.present(&ui, Box::new(library));
    let [first, second, third] = [&inbox, &archive, &extra].map(|p| p.to_str().unwrap().to_owned());
    visit(&ui, move |ui, s| {
        press(ui, s, 1, "0", "Add…", &[&[&second, "Archive", "false"]]);
        press(ui, s, 1, "1", "Make default", &[]);
        press(ui, s, 1, "1", "Edit…", &[&[&first, "Inbox", "false"]]);
        press(ui, s, 1, "1", "Add…", &[&[&third, "", "false"]]);
        true
    });
    let wait = |c: &mut Controller| {
        while !c.active.is_empty() {
            c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
        }
    };
    c.handle(Event::Run(Action::Settings, None), &ui);
    c.handle(Event::Run(Action::Settings, None), &ui);
    assert_eq!(c.active.len(), 1, "one window at a time");
    wait(&mut c);
    let (generation, loc, cache, _) = queue.try_iter().last().unwrap();
    let updated = Screen::load(&c.node, loc, cache).unwrap();
    assert_eq!(
        updated.catalog.download_options(),
        [(Action::DownloadTo(0), "Inbox".into()), (Action::DownloadTo(1), extra.to_string_lossy().into_owned()),]
    );
    c.handle(Event::Loaded(generation, Ok(Box::new(updated))), &ui);
    visit(&ui, |ui, s| {
        press(ui, s, 1, "1", "Remove", &[]);
        false
    });
    c.handle(Event::Run(Action::Settings, None), &ui);
    wait(&mut c);
    assert_eq!(c.node.download_locations().unwrap().len(), 3);
    c.handle(Event::Run(Action::DownloadTo(99), Some(0)), &ui);
    assert!(c.downloads.is_empty());
    for (action, folder) in
        [(Action::DownloadTo(0), inbox), (Action::DownloadTo(1), extra), (Action::Download, archive.clone())]
    {
        c.handle(Event::Run(action, Some(0)), &ui);
        if matches!(action, Action::DownloadTo(_)) {
            assert_eq!(c.downloads.values().next().unwrap().destination.get(), Some(&Ok(folder.clone())));
        }
        c.handle(Event::Run(Action::DownloadTo(1), Some(0)), &ui);
        assert_eq!(c.downloads.len(), 1);
        wait(&mut c);
        let saved = folder.join("file.txt");
        assert_eq!(std::fs::read(&saved).unwrap(), b"test");
        assert_eq!(c.current.as_ref().unwrap().rows[0].saved, Some(saved));
        assert_eq!(c.node.downloads_dir().unwrap(), archive);
    }
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn download_actions_track_the_job_across_files_and_transfers() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(dir.path());
    let ui = TestUi::default();
    let index = c.node.create_index("Sample").unwrap();
    let file = dir.path().join("example.txt");
    std::fs::write(&file, "Hello").unwrap();
    c.node.add_files(&index.id, &[file], &Default::default()).unwrap();
    let folder = dir.path().join("out");
    c.node.set_downloads_dir(Some(&folder)).unwrap();
    let library = Screen::load(&c.node, Location::default(), None).unwrap();
    let index_page = Location { page: Page::Index(index.id), ..Default::default() };
    let index = Screen::load(&c.node, index_page, None).unwrap();
    let transfers = Screen::load(&c.node, Location { page: Page::Transfers, ..Default::default() }, None).unwrap();
    c.present(&ui, Box::new(library));
    let row = &c.current.as_ref().unwrap().rows[0];
    assert_eq!(row.download_state(), None);
    assert_eq!(row.actions, [Action::Download, Action::Preview]);
    c.handle(Event::Run(Action::Download, Some(0)), &ui);
    let row = &c.current.as_ref().unwrap().rows[0];
    assert_eq!(row.download_state(), Some(DownloadState::InProgress));
    let running = [Action::Reveal, Action::Pause, Action::Priority(Priority::Normal), Action::Cancel, Action::Preview];
    assert_eq!(row.actions, running);
    let job = row.job.unwrap();
    c.handle(Event::Run(Action::Download, Some(0)), &ui);
    assert_eq!(c.downloads.len(), 1);
    c.present(&ui, Box::new(transfers));
    let row = &c.current.as_ref().unwrap().rows[0];
    assert_eq!(row.job, Some(job));
    assert!(row.actions.contains(&Action::Cancel));
    c.present(&ui, Box::new(index));
    let row = &c.current.as_ref().unwrap().rows[0];
    assert_eq!(row.job, Some(job));
    assert!(row.actions.contains(&Action::Remove));
    while !c.downloads.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
    }
    let row = &c.current.as_ref().unwrap().rows[0];
    assert_eq!(row.download_state(), Some(DownloadState::Complete));
    assert_eq!(row.saved, Some(folder.join("example.txt")));
    assert!(row.actions.contains(&Action::Reveal));
    assert!(!row.actions.contains(&Action::Cancel));
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn cancelling_only_stops_the_selected_download_and_does_not_alert() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _events, _queue) = setup(dir.path());
    let ui = TestUi::default();
    let transfers = Screen::load(&c.node, Location { page: Page::Transfers, ..Default::default() }, None).unwrap();
    for id in 1..=2 {
        c.active.insert(
            id,
            Active { name: id.to_string(), status: "Working".into(), via: "Nova".into(), ..Default::default() },
        );
        c.downloads.insert(
            id,
            DownloadJob {
                key: id.to_string(),
                folder: None,
                only: Default::default(),
                destination: Default::default(),
                cancel: DownloadCancel::new(),
                saved: Default::default(),
                progress: Default::default(),
            },
        );
    }
    c.present(&ui, Box::new(transfers));
    c.handle(Event::Run(Action::Cancel, Some(0)), &ui);
    assert!(c.downloads[&2].cancel.is_cancelled());
    assert!(!c.downloads[&1].cancel.is_cancelled());
    c.handle(Event::Finished(2, Err(nova_core::DOWNLOAD_CANCELLED.into())), &ui);
    assert_eq!(c.downloads.len(), 1);
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn cached_navigation_draws_once_and_rejects_stale_replies() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, queue) = setup(dir.path());
    let ui = TestUi::default();
    let library = Screen::load(&c.node, Location::default(), None).unwrap();
    c.present(&ui, Box::new(library));
    c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
    c.handle(Event::Go(Page::Transfers), &ui);
    assert_eq!(ui.draws.get(), 2);
    assert_eq!(c.current.as_ref().unwrap().location.page, Page::Transfers);
    let (generation, loc, cache, _) = queue.try_recv().unwrap();
    let transfers = Screen::load(&c.node, loc, cache).unwrap();
    c.handle(Event::Loaded(generation, Ok(Box::new(transfers))), &ui);
    assert_eq!(ui.draws.get(), 2);

    c.handle(Event::Go(Page::Library), &ui);
    assert_eq!(c.current.as_ref().unwrap().location.page, Page::Library);
    assert_eq!(ui.draws.get(), 3);
    c.handle(Event::Loaded(generation, Err("old response".into())), &ui);
    assert_eq!(ui.alerts.get(), 0);
    c.handle(Event::Go(Page::Peers), &ui);
    assert_eq!(c.current.as_ref().unwrap().location.page, Page::Peers);
    assert_eq!(ui.draws.get(), 4);
}

#[test]
fn reveal_failure_keeps_history_selection_and_does_not_schedule_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, queue) = setup(dir.path());
    let ui = TestUi::default();
    let loc = Location { page: Page::Transfers, ..Default::default() };
    let mut transfers = Screen::load(&c.node, loc, None).unwrap();
    transfers.rows.push(Row {
        actions: vec![Action::Reveal],
        saved: Some(dir.path().join("missing")),
        ..Default::default()
    });
    c.present(&ui, Box::new(transfers));
    c.handle(Event::Run(Action::Reveal, Some(0)), &ui);
    while ui.alerts.get() == 0 {
        c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
    }
    assert!(c.active.is_empty());
    assert!(queue.try_recv().is_err());
    assert_eq!(ui.draws.get(), 1);
    assert_eq!(c.current.as_ref().unwrap().rows.len(), 1);
}

#[test]
fn cache_excludes_search_results_old_catalogs_and_live_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _events, _) = setup(dir.path());
    let mut library = Screen::load(&c.node, Location::default(), None).unwrap();
    c.navigation.accept(&mut library);
    let loc = Location { page: Page::Transfers, ..Default::default() };
    c.navigation.invalidate();
    let mut transfers = Screen::load(&c.node, loc.clone(), c.navigation.catalog.clone()).unwrap();
    c.navigation.accept(&mut transfers);
    c.navigation.remember(Box::new(library), &loc);
    assert!(c.navigation.take(&c.node, &Page::Library).is_none());
    let mut search = Screen::load(&c.node, Location::default(), Some(transfers.catalog.clone())).unwrap();
    search.location.query = "private".into();
    c.navigation.remember(Box::new(search), &loc);
    assert!(c.navigation.take(&c.node, &Page::Library).is_none());
    let job = Active { name: "chunk".into(), via: "Nova".into(), ..Default::default() };
    transfers.rows.push(job.row(1, true));
    c.navigation.remember(Box::new(transfers), &Location::default());
    assert!(c.navigation.take(&c.node, &Page::Transfers).unwrap().rows.is_empty());
}

/// An index with this many small files.
fn many(node: &Nova, dir: &std::path::Path, count: usize) -> String {
    let files: Vec<_> = (0..count).map(|i| dir.join(format!("{i:05}.txt"))).collect();
    files.iter().enumerate().for_each(|(i, path)| std::fs::write(path, i.to_string()).unwrap());
    let id = node.create_index("Many").unwrap().id;
    node.add_files(&id, &files, &Default::default()).unwrap();
    id
}

#[test]
fn a_long_list_holds_the_rows_in_view_and_keeps_its_place() {
    const COUNT: usize = 1600;
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, queue) = setup(&dir.path().join("node"));
    let ui = TestUi::default();
    let id = many(&c.node, dir.path(), COUNT);
    let settle = |c: &mut Controller| {
        while let Ok(event) = events.recv_timeout(Duration::from_millis(200)) {
            c.handle(event, &ui);
        }
    };
    let answer = |c: &mut Controller| {
        let (generation, location, cache, want) = queue.try_iter().last().unwrap();
        let at = match want {
            Want::First => {
                let screen = Screen::load(&c.node, location, cache).unwrap();
                c.handle(Event::Loaded(generation, Ok(Box::new(screen))), &ui);
                return want;
            }
            Want::Rest => 0,
            Want::Whole(at) => at,
        };
        if want == Want::Rest {
            let list = Screen::list(&c.node, &location, &cache.unwrap(), at, &|| false).unwrap().unwrap();
            c.handle(Event::Whole(generation, Ok(list)), &ui);
        } else {
            let screen = Screen::load_whole(&c.node, location, cache, at, &|| false).unwrap().unwrap();
            c.handle(Event::Loaded(generation, Ok(Box::new(screen))), &ui);
        }
        want
    };
    let name = |c: &Controller, i: usize| {
        c.current.as_ref().unwrap().rows.get(i).map(|r| r.file.as_ref().unwrap().file.name.clone())
    };
    let reach = |c: &mut Controller, seen: std::ops::Range<usize>| {
        // What the list does as it paints.
        let mut rows = c.current.as_ref().unwrap().rows.clone();
        rows.reach(seen.clone(), c.selected, &c.bus);
        // They are read elsewhere, which takes longer on a busy computer.
        let until = Instant::now() + Duration::from_secs(20);
        settle(c);
        while name(c, seen.start).is_none() && Instant::now() < until {
            settle(c);
        }
    };

    c.target = Location { page: Page::Index(id), ..Default::default() };
    c.refresh(false);
    assert_eq!(answer(&mut c), Want::First);
    let screen = c.current.as_ref().unwrap();
    assert_eq!((screen.rows.len(), screen.more, screen.range().as_str()), (200, true, "200+ items"));
    let first = name(&c, 0).unwrap();
    assert_eq!(answer(&mut c), Want::Rest);
    let screen = c.current.as_ref().unwrap();
    assert_eq!((screen.rows.len(), screen.more, screen.range().as_str()), (COUNT, false, "1,600 items"));
    assert_eq!(name(&c, 0), Some(first.clone()));
    assert!(screen.rows.is_long() && screen.rows.iter().len() < 700, "only a part is held");
    assert_eq!(name(&c, COUNT - 1), None);

    // A row that is selected before it was read gets its details once it is there.
    c.select(&ui, Some(COUNT - 1));
    assert!(c.detail.is_none() && c.waiting);
    reach(&mut c, COUNT - 30..COUNT);
    let last = name(&c, COUNT - 1).unwrap();
    assert!(c.detail.is_some() && !c.waiting);
    assert_eq!(name(&c, 0), None);

    // It stays when it is scrolled away, and so do the actions on it.
    reach(&mut c, 0..30);
    assert_eq!((name(&c, 0), name(&c, COUNT - 1), name(&c, COUNT - 2)), (Some(first), Some(last.clone()), None));
    let key = c.current.as_ref().unwrap().rows[COUNT - 1].key();
    assert_eq!(c.current.as_ref().unwrap().rows.position(&key), Some(COUNT - 1));

    // A refresh waits for the whole list, around the place that is shown.
    reach(&mut c, 800..830);
    let shown = name(&c, 810);
    c.refresh(true);
    assert!(matches!(answer(&mut c), Want::Whole(700..=900)));
    assert_eq!((name(&c, 810), c.current.as_ref().unwrap().rows.len()), (shown, COUNT));

    // Progress is shown on rows that arrive later too.
    reach(&mut c, 0..30);
    c.node.set_downloads_dir(Some(&dir.path().join("out"))).unwrap();
    c.handle(Event::Run(Action::Download, Some(5)), &ui);
    let row = |c: &Controller| c.current.as_ref().unwrap().rows.get(5).map(Row::download_state);
    assert!(row(&c).unwrap().is_some());
    reach(&mut c, 1500..1530);
    assert_eq!(row(&c), None);
    reach(&mut c, 0..30);
    assert!(row(&c).unwrap().is_some());

    // Searching starts over, and an answer to an older request is dropped.
    let old = c.generation;
    c.handle(Event::Search("0000".into()), &ui);
    c.handle(Event::Whole(old, Err("late".into())), &ui);
    assert_eq!(answer(&mut c), Want::First);
    let screen = c.current.as_ref().unwrap();
    assert_eq!((screen.rows.len(), screen.more, screen.range().as_str()), (10, false, "10 items"));
}

#[test]
fn preservation_editor_stages_limits_separately_from_file_downloads() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(tmp.path());
    let ui = TestUi::default();
    let screen = Screen::load(&c.node, Location::default(), None).unwrap();
    c.present(&ui, Box::new(screen));
    let downloads = c.node.download_locations().unwrap();
    let storage = tmp.path().join("drive");
    let first = tmp.path().join("replicas");
    let run = |c: &mut Controller| {
        c.handle(Event::Run(Action::Settings, None), &ui);
        while !c.active.is_empty() {
            c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
        }
        assert!(ui.answers.borrow().is_empty() && ui.visits.borrow().is_empty());
    };
    let [one, two] = [&first, &storage].map(|p| p.to_str().unwrap().to_owned());
    let (edit, add) = (one.clone(), two.clone());
    visit(&ui, move |ui, s| {
        press(ui, s, 2, "0", "Edit…", &[&[&edit, "10 GB"]]);
        press(ui, s, 2, "0", "Add…", &[&[&add, "invalid"], &[&add, "2 TiB"]]);
        let Field::List(_, grid, _, _) = s.fields(2)[0] else { panic!() };
        assert_eq!(grid.columns.iter().map(|c| c.0).collect::<Vec<_>>(), ["Used", "Limit", "Path"]);
        assert_eq!(grid.rows[1], ["New", "2 TiB", &add]);
        true
    });
    run(&mut c);
    assert_eq!(ui.alerts.get(), 1);
    let usage = c.node.preservation_usage().unwrap();
    assert_eq!(usage.len(), 2);
    assert_eq!(usage[0].location.limit, Some(10_000_000_000));
    assert_eq!(usage[1].location.path, storage);
    assert_eq!(usage[1].location.limit, Some(2 << 40));
    visit(&ui, |ui, s| {
        press(ui, s, 2, "0", "Remove", &[]);
        false
    });
    run(&mut c);
    assert_eq!(c.node.preservation_usage().unwrap().len(), 2);
    visit(&ui, move |ui, s| {
        press(ui, s, 2, "0", "Remove", &[]);
        press(ui, s, 2, "0", "Edit…", &[&[&two, ""]]);
        true
    });
    run(&mut c);
    let usage = c.node.preservation_usage().unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].location.path, storage);
    assert_eq!(usage[0].location.limit, None);
    assert_eq!(c.node.download_locations().unwrap(), downloads);
    let detached = tmp.path().join("detached");
    std::fs::rename(&storage, &detached).unwrap();
    for confirmed in [false, true] {
        let one = one.clone();
        visit(&ui, move |ui, s| {
            press(ui, s, 2, "0", "Edit…", &[&[&one, ""]]);
            ui.answers.borrow_mut().push_back(confirmed.then(Vec::new));
            true
        });
        run(&mut c);
        let usage = c.node.preservation_usage().unwrap();
        assert_eq!(usage[0].used, confirmed.then_some(0));
        assert_eq!(&usage[0].location.path, if confirmed { &first } else { &storage });
        assert!(!storage.exists());
        assert!(detached.is_dir());
    }
    assert_eq!(ui.alerts.get(), 1);
}

#[test]
fn settings_change_only_what_the_user_edited_and_reject_bad_limits() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(dir.path());
    let ui = TestUi::default();
    c.present(&ui, Box::new(Screen::load(&c.node, Location::default(), None).unwrap()));
    let run = |c: &mut Controller| {
        c.handle(Event::Run(Action::Settings, None), &ui);
        while !c.active.is_empty() {
            c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
        }
        assert!(ui.answers.borrow().is_empty() && ui.visits.borrow().is_empty() && c.configuring.is_none());
    };
    visit(&ui, |ui, s| {
        for section in 0..s.names().len() {
            assert_eq!(values(s, section).len(), s.fields(section).len());
        }
        for bad in ["fast", "10 KB"] {
            change(s, 3, 1, bad);
            assert_eq!(s.check(ui), Err(3));
        }
        change(s, 3, 0, "5 MB/s");
        change(s, 3, 1, "750 KB");
        change(s, 2, 2, "25 GB");
        for (field, on) in [(1, "false"), (2, "true"), (3, "true")] {
            change(s, 4, field, on);
        }
        // Saving this would change the system, so the test leaves it.
        let launches = values(s, 0);
        change(s, 0, 0, if launches[0] == "true" { "false" } else { "true" });
        assert_ne!(values(s, 0), launches);
        change(s, 0, 0, &launches[0]);
        change(s, 5, 2, "true");
        let id = |s: &dyn Pages| match s.fields(5)[0] {
            Field::Path(_, id) => id.to_owned(),
            _ => unreachable!(),
        };
        let before = id(s);
        s.press(ui, 5, "Generate new ID");
        assert_ne!(id(s), before);
        press(ui, s, 6, "", "Generate key…", &[&["main", "", ""]]);
        press(ui, s, 6, "0", "Details…", &[&["", "Copy public key"]]);
        true
    });
    run(&mut c);
    assert_eq!(ui.alerts.get(), 2);
    let limits = nova_core::Bandwidth { download: Some(5_000_000), upload: Some(750_000) };
    assert_eq!(c.node.bandwidth().unwrap(), limits);
    assert_eq!(c.node.replication_status().unwrap().limit, Some(25_000_000_000));
    assert!(c.node.peer_identity().unwrap().new_id_on_start);
    assert_eq!(*ui.copied.borrow(), c.node.keys().unwrap()[0].public_key);
    let bridge = |c: &Controller| {
        let e = c.node.extensions().unwrap().remove(0);
        (e.enabled, e.options[0].value)
    };
    assert_eq!(bridge(&c), (true, true));

    for private in [true, false] {
        visit(&ui, move |_, s| {
            assert_eq!(values(s, 3), ["5 MB/s", "750 KB/s"]);
            change(s, 4, 0, &private.to_string());
            true
        });
        run(&mut c);
        assert_eq!(c.node.private_peers_only().unwrap(), private);
        assert_eq!(bridge(&c), (!private, true));
    }
    visit(&ui, |_, s| {
        change(s, 3, 0, "Max");
        change(s, 3, 1, "");
        change(s, 2, 2, "Max");
        true
    });
    run(&mut c);
    assert_eq!(c.node.bandwidth().unwrap(), Default::default());
    assert_eq!(c.node.replication_status().unwrap().limit, None);
    assert_eq!(ui.alerts.get(), 2);
}

#[test]
fn transfers_list_folder_downloads_as_one_row_that_opens() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(&dir.path().join("profile"));
    let ui = TestUi::default();
    let index = c.node.create_index("Music").unwrap();
    let album = dir.path().join("Album");
    std::fs::create_dir_all(album.join("Disc 1")).unwrap();
    for name in ["Disc 1/1.flac", "Disc 1/2.flac", "cover.png"] {
        std::fs::write(album.join(name), vec![1; 4000]).unwrap();
    }
    let single = dir.path().join("single.txt");
    std::fs::write(&single, "one").unwrap();
    c.node.add_files(&index.id, &[album, single], &Default::default()).unwrap();
    let out = dir.path().join("out");
    let folder = (1..=2).map(|i| c.node.file(&index.id, i).unwrap()).find(|h| h.file.is_folder()).unwrap();
    let file = (1..=2).map(|i| c.node.file(&index.id, i).unwrap()).find(|h| !h.file.is_folder()).unwrap();
    c.node.download(&folder, &[], Some(&out), |_| {}).unwrap();
    c.node.download(&file, &[], Some(&out), |_| {}).unwrap();
    let page = Location { page: Page::Transfers, ..Default::default() };
    let load = |c: &Controller| Box::new(Screen::load(&c.node, page.clone(), None).unwrap());
    let screen = load(&c);
    c.present(&ui, screen);
    let names = |c: &Controller| -> Vec<String> {
        c.current.as_ref().unwrap().rows.iter().map(|r| r.cells[0].clone()).collect()
    };
    let opened = ["single.txt", "Album", "Disc 1/1.flac", "Disc 1/2.flac", "cover.png"];
    assert_eq!(names(&c), opened[..2]);
    let row = &c.current.as_ref().unwrap().rows[1];
    assert_eq!((row.kind, row.cells[1].as_str(), row.cells[PROGRESS].as_str()), (Kind::Folder, "Complete", "100%"));
    assert_eq!((row.download_state(), &row.saved), (Some(DownloadState::Complete), &Some(out.join("Album"))));
    assert_eq!(default_action(false, &row.actions), Some(Action::Expand));
    c.handle(Event::Run(Action::Expand, Some(1)), &ui);
    assert_eq!(names(&c), opened);
    let drawn = ui.draws.get();
    let screen = load(&c);
    c.present(&ui, screen);
    assert_eq!((names(&c), ui.draws.get()), (opened.map(String::from).to_vec(), drawn), "a refresh keeps it open");
    c.handle(Event::Run(Action::Expand, Some(1)), &ui);
    assert_eq!(names(&c), opened[..2]);

    // File and folder transfers both start on Files.
    let tabs = |c: &Controller| c.detail.as_ref().unwrap().borrow().tabs().map(|(tab, _)| tab).collect::<Vec<_>>();
    let tab = |c: &Controller| c.detail.as_ref().unwrap().borrow().tab(Chosen::default());
    c.handle(Event::Select(Some(1)), &ui);
    assert_eq!((tabs(&c), tab(&c)), (Tab::ALL.map(|(tab, _)| tab).to_vec(), Tab::Files));
    c.handle(Event::Select(Some(0)), &ui);
    assert_eq!((tabs(&c), tab(&c)), (Tab::ALL.map(|(tab, _)| tab).to_vec(), Tab::Files));
    {
        let detail = c.detail.as_ref().unwrap().borrow();
        assert!(detail.text(Tab::Details).contains(out.join("single.txt").to_str().unwrap()));
        assert!(detail.text(Tab::Details).contains("Index  "));
    }
    c.present(&ui, Box::new(Screen::load(&c.node, Location::default(), None).unwrap()));
    let at = c.current.as_ref().unwrap().rows.iter().position(|r| r.cells[0] == "Album").unwrap();
    c.handle(Event::Select(Some(at)), &ui);
    assert_eq!((tabs(&c).len(), tab(&c)), (4, Tab::Files));
    assert!(c.detail.as_ref().unwrap().borrow().download.as_ref().unwrap().chart.is_some());
    let screen = load(&c);
    c.present(&ui, screen);

    // A running folder takes its finished files and adds the current one.
    let group = c.current.as_ref().unwrap().rows[1].group.as_ref().unwrap().id;
    let state = |file: &str, done| Active {
        name: file.into(),
        status: "Downloading".into(),
        via: "Nova".into(),
        percent: Some(50),
        kind: Kind::Folder,
        folder: Some(nova_core::FolderProgress {
            id: group,
            name: "Album".into(),
            file: file.into(),
            done,
            total: 20_000,
        }),
        ..Default::default()
    };
    c.active.insert(7, state("live.flac", 13_000));
    let screen = load(&c);
    c.present(&ui, screen);
    assert_eq!(names(&c), ["Album", "single.txt"]);
    for _ in 0..2 {
        c.handle(Event::Run(Action::Expand, Some(0)), &ui);
        assert_eq!(names(&c), ["Album", "Disc 1/1.flac", "Disc 1/2.flac", "cover.png", "live.flac", "single.txt"]);
        c.handle(Event::Run(Action::Expand, Some(0)), &ui);
        assert_eq!(names(&c), ["Album", "single.txt"]);
    }
    c.handle(Event::Run(Action::Expand, Some(0)), &ui);
    c.handle(Event::Progress(7, Arc::new(Mutex::new(Some(state("live.flac", 15_000))))), &ui);
    assert_eq!(*ui.changed.borrow(), [(0, "75%".to_string()), (4, "50%".to_string())]);
    drop(events);
}

#[test]
fn file_lists_show_live_progress() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _events, _queue) = setup(dir.path());
    let ui = TestUi::default();
    let index = c.node.create_index("Sample").unwrap();
    let file = dir.path().join("example.txt");
    std::fs::write(&file, "Hello").unwrap();
    c.node.add_files(&index.id, &[file], &Default::default()).unwrap();
    c.node.set_downloads_dir(Some(&dir.path().join("out"))).unwrap();
    c.present(&ui, Box::new(Screen::load(&c.node, Location::default(), None).unwrap()));
    let cell = |c: &Controller| c.current.as_ref().unwrap().rows[0].cells[PROGRESS].clone();
    assert_eq!(cell(&c), "");
    assert!(c.current.as_ref().unwrap().rows[0].progress_bar().is_none(), "it was never downloaded");
    c.handle(Event::Select(Some(0)), &ui);
    let facts = |c: &Controller| Some(c.detail.as_ref()?.borrow().download.as_ref()?.facts.clone());
    assert_eq!(facts(&c), None);
    c.handle(Event::Run(Action::Download, Some(0)), &ui);
    assert!(facts(&c).is_some(), "the tab is there from the start");
    assert_eq!(cell(&c), "0%");
    let id = *c.downloads.keys().next().unwrap();
    for _ in 0..2 {
        let active = Active { via: "Nova".into(), percent: Some(40), ..Default::default() };
        c.handle(Event::Progress(id, Arc::new(Mutex::new(Some(active)))), &ui);
    }
    assert_eq!((cell(&c).as_str(), ui.changed.borrow().len()), ("40%", 1), "an equal value is not repainted");
    let job = c.downloads.get_mut(&id).unwrap();
    job.saved.insert(job.key.clone(), dir.path().join("example.txt"));
    c.redraw_downloads(&ui);
    assert_eq!(cell(&c), "100%");
}

#[test]
fn private_indexes_are_created_shared_and_shown_as_such() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(dir.path());
    let ui = TestUi::default();
    c.node.generate_key("key", None).unwrap();
    let wait = |c: &mut Controller| {
        while !c.active.is_empty() {
            c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
        }
    };
    let show = |c: &mut Controller, page: Page| {
        let screen = Screen::load(&c.node, Location { page, ..Default::default() }, None).unwrap();
        c.target = screen.location.clone();
        c.present(&ui, Box::new(screen));
    };
    show(&mut c, Page::Library);
    c.handle(Event::Browse(Page::Create), &ui);
    assert_eq!(
        (&c.target.page, ui.typing.get()),
        (&Page::Create, 0),
        "the arrow keys leave the keyboard in the sidebar"
    );
    c.handle(Event::Run(Action::Create, None), &ui);
    assert_eq!(ui.typing.get(), 1);
    let submit = |c: &mut Controller, page: Page, values: &[&str]| {
        c.handle(Event::Submit(page, form(values).unwrap().into()), &ui);
    };
    // A bad name or key is refused, and the page stays as it is.
    let draws = ui.draws.get();
    submit(&mut c, Page::Create, &["", "false", "false", "", "false", ""]);
    submit(&mut c, Page::Create, &["Deals", "true", "true", "peering:00", "false", ""]);
    submit(&mut c, Page::Follow, &["not an invite", "false"]);
    assert_eq!((ui.alerts.take(), ui.draws.get(), c.active.len()), (3, draws, 0));
    let good = ["Deals", "true", "true", "", "true", ""];
    submit(&mut c, Page::Create, &good);
    submit(&mut c, Page::Create, &good);
    assert_eq!(c.active.len(), 1, "a second press creates nothing");
    wait(&mut c);
    assert!(matches!(c.target.page, Page::Index(_)) && c.submitted.is_none());
    // Advanced fields only count while they are enabled.
    submit(&mut c, Page::Create, &["Plain", "false", "true", "peering:00", "true", ""]);
    wait(&mut c);
    assert_eq!(ui.alerts.get(), 0);
    let plain = c.node.indexes().unwrap().into_iter().find(|i| i.name == "Plain").unwrap();
    assert!(!plain.peered && !plain.encrypted);
    c.node.delete_index(&plain.id).unwrap();
    let own = c.node.indexes().unwrap();
    assert_eq!((own.len(), own[0].peered, own[0].encrypted), (1, true, true));
    let id = own[0].id.clone();
    let published = c.node.publish(&id, "key", None).unwrap();
    for key in c.node.all_keys().unwrap() {
        assert_eq!(key.index_refs, [("Deals".to_owned(), Some(published.index_id.clone()))]);
    }
    show(&mut c, Page::Index(id.clone()));
    assert!(c.current.as_ref().unwrap().subtitle.contains("Private  ·  Encrypted"));
    c.handle(Event::Run(Action::CopyIndexId, None), &ui);
    assert_eq!(*ui.copied.borrow(), published.index_id);
    for (action, expected) in [
        ("Copy index ID", published.index_id.clone().into()),
        ("Copy invite", c.node.invite(&id, true).unwrap()),
        ("Copy storage invite", c.node.invite(&id, false).unwrap()),
        ("Copy keys", String::new().into()),
    ] {
        visit(&ui, move |ui, s| {
            press(ui, s, 0, "Deals", action, &[]);
            assert!(s.hint(0).contains("copied"));
            false
        });
        c.handle(Event::Run(Action::Manage, None), &ui);
        assert!(expected.is_empty() || *ui.copied.borrow() == *expected);
    }
    // A new index can use the same keys. A key that is chosen counts only with its check box.
    let catalog = c.current.as_ref().unwrap().catalog.clone();
    let [peering, encryption] = [KeyKind::Peering, KeyKind::Encryption].map(|kind| {
        let options = catalog.key_options(kind);
        let names: Vec<_> = options.iter().map(|(_, name)| name.as_str()).collect();
        assert_eq!((names, options[0].0.as_str()), (vec!["Generate new key", "Deals"], ""));
        options[1].0.clone()
    });
    submit(&mut c, Page::Create, &["Both", "true", "true", &peering, "true", &encryption]);
    wait(&mut c);
    submit(&mut c, Page::Create, &["One", "true", "false", &peering, "true", &encryption]);
    wait(&mut c);
    assert_eq!(ui.alerts.get(), 0);
    let made = c.node.indexes().unwrap();
    let keys = |name: &str| c.node.index_keys(&made.iter().find(|i| i.name == name).unwrap().id).unwrap();
    let deals = keys("Deals");
    assert_eq!(keys("Both"), deals);
    assert_eq!(keys("One"), nova_core::IndexKeys { peering: None, encryption: deals.encryption });
}

#[test]
fn the_sidebar_menu_opens_details_and_unfollows_without_leaving_the_page() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(&dir.path().join("node"));
    let ui = TestUi::default();
    c.node.generate_key("main", None).unwrap();
    let file = dir.path().join("a.txt");
    std::fs::write(&file, "a").unwrap();
    let own = c.node.create_index("Mine").unwrap().id;
    c.node.add_files(&own, &[file], &Default::default()).unwrap();
    let version = c.node.publish(&own, "main", None).unwrap();
    let signer = c.node.keys().unwrap()[0].public_key.clone();
    c.node.follow_for_replication(&version.id, Some(&signer)).unwrap();
    let followed = c.node.followed().unwrap()[0].index_id.clone();
    let screen = Screen::load(&c.node, Location { page: Page::Library, ..Default::default() }, None).unwrap();
    let actions = |id: &str| screen.catalog.page_actions(&Page::Index(id.into()), false);
    assert_eq!(actions(&own), [Action::Manage, Action::CopyUrl]);
    assert_eq!(actions(&followed), [Action::Manage, Action::Preserve, Action::CopyUrl, Action::Unfollow]);
    assert!(screen.catalog.page_actions(&Page::Peers, false).is_empty());
    c.target = screen.location.clone();
    c.present(&ui, Box::new(screen));
    for id in [&own, &followed] {
        ui.copied.borrow_mut().clear();
        c.handle(Event::OnPage(Page::Index(id.clone()), Action::CopyUrl), &ui);
        assert_eq!(*ui.copied.borrow(), format!("nova:index:{}", version.index_id));
        assert_eq!(c.target.page, Page::Library);
    }
    visit(&ui, |_, s| {
        assert_eq!(s.title(), "Mine");
        false
    });
    c.handle(Event::OnPage(Page::Index(own.clone()), Action::Manage), &ui);
    assert!(ui.visits.borrow().is_empty());
    // Nothing asks about an index of your own.
    c.handle(Event::OnPage(Page::Index(own), Action::Preserve), &ui);
    let preserve = |c: &mut Controller, action| {
        ui.answers.borrow_mut().push_back(form(&["100 MB", "true", "false", "true", "true", action]));
        c.handle(Event::OnPage(Page::Index(followed.clone()), Action::Preserve), &ui);
        assert!(ui.answers.borrow().is_empty());
        while !c.active.is_empty() {
            c.handle(events.recv_timeout(Duration::from_secs(20)).unwrap(), &ui);
        }
        assert_eq!((ui.alerts.get(), &c.target.page), (0, &Page::Library));
        c.node.replication_snapshot().unwrap().datasets
    };
    let shield = |c: &mut Controller| {
        let last = |c: &Controller, event: &Event| matches!(event, Event::Preserved(n, _) if *n == c.shield_reads);
        while !matches!(
            events.recv_timeout(Duration::from_secs(5)).map(|e| (last(c, &e), c.handle(e, &ui))),
            Ok((true, _))
        ) {}
        ui.shields.borrow().get(&followed).copied()
    };
    c.read_shields();
    assert_eq!(shield(&mut c), None);
    let kept = preserve(&mut c, "Apply");
    assert_eq!(shield(&mut c), Some(Shield { percent: 100, working: false }), "the sidebar shows what is preserved");
    // Nova also works in the background, without a job.
    let policy = nova_core::replication::Policy { budget: Some(50_000_000), ..Default::default() };
    let (began, start) = std::sync::mpsc::channel();
    let (end, held) = std::sync::mpsc::channel::<()>();
    let (node, id) = (c.node.clone(), followed.clone());
    let pass = std::thread::spawn(move || {
        let status = node.replicate_with_progress(&id, policy, |_| {
            let _ = began.send(());
            let _ = held.recv();
        });
        status.unwrap().percent
    });
    start.recv_timeout(Duration::from_secs(10)).unwrap();
    c.handle(Event::Tick, &ui);
    let now = ui.shields.borrow()[&followed];
    assert!(now.working && (1..100).contains(&now.percent), "{now:?}");
    drop(end);
    let percent = pass.join().unwrap();
    c.handle(Event::Tick, &ui);
    assert_eq!(shield(&mut c), Some(Shield { percent, working: false }));
    // A pass can also begin and end between two looks.
    let policy = nova_core::replication::Policy { budget: Some(100_000_000), ..Default::default() };
    c.shields.get_mut(&followed).unwrap().percent = 7;
    c.node.replicate_with_progress(&followed, policy, |_| ()).unwrap();
    c.handle(Event::Tick, &ui);
    assert_eq!(shield(&mut c), Some(Shield { percent: 100, working: false }));
    assert_eq!((kept.len(), &kept[0].index_id), (1, &followed));
    assert!(kept[0].policy.metadata && !kept[0].policy.content);
    ui.answers.borrow_mut().push_back(form(&["", "", "", "", "", "Stop and reclaim storage"]));
    ui.answers.borrow_mut().push_back(form(&[]));
    c.handle(Event::OnPage(Page::Index(followed.clone()), Action::Preserve), &ui);
    while !c.active.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
    }
    assert!(c.node.replication_snapshot().unwrap().datasets.is_empty());
    assert_eq!(shield(&mut c), None);
    ui.answers.borrow_mut().push_back(None);
    c.handle(Event::OnPage(Page::Index(followed.clone()), Action::Unfollow), &ui);
    assert!(c.active.is_empty(), "nothing goes without a yes");
    ui.answers.borrow_mut().push_back(form(&[]));
    c.handle(Event::OnPage(Page::Index(followed), Action::Unfollow), &ui);
    while !c.active.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
    }
    assert!(c.node.followed().unwrap().is_empty());
    assert_eq!(c.target.page, Page::Library);
}

#[test]
fn links_lead_to_an_index_or_a_file_in_it() {
    const COUNT: usize = 1600;
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, queue) = setup(&dir.path().join("node"));
    let ui = TestUi::default();
    c.node.generate_key("main", None).unwrap();
    let files: Vec<_> = (0..COUNT).map(|i| dir.path().join(format!("{i:04}.txt"))).collect();
    files.iter().for_each(|file| std::fs::write(file, "a").unwrap());
    let publish = |name: &str, files: &[PathBuf]| {
        let id = c.node.create_index(name).unwrap().id;
        c.node.add_files(&id, files, &Default::default()).unwrap();
        (Page::Index(id.clone()), c.node.publish(&id, "main", None).unwrap().index_id)
    };
    let (small, small_id) = publish("Small", &files[..3]);
    let (long, long_id) = publish("Long", &files);
    let entry = |c: &Controller, page: &Page, name: &str| {
        let Page::Index(id) = page else { panic!() };
        c.node.search(Some(id), name, 1, 0).unwrap().hits[0].file.id
    };
    // Answer the reads until none is left.
    let settle = |c: &mut Controller| {
        while let Some((generation, location, cache, want)) = queue.try_iter().last() {
            let event = match want {
                Want::First => Event::Loaded(generation, Screen::load(&c.node, location, cache).map(Box::new)),
                Want::Whole(at) => {
                    let screen = Screen::load_whole(&c.node, location, cache, at, &|| false);
                    Event::Loaded(generation, screen.map(|s| Box::new(s.unwrap())))
                }
                Want::Rest => {
                    let list = Screen::list(&c.node, &location, &cache.unwrap(), 0, &|| false);
                    Event::Whole(generation, list.map(Option::unwrap))
                }
            };
            c.handle(event, &ui);
        }
    };

    let resolve = |c: &mut Controller| loop {
        let event = events.recv_timeout(Duration::from_secs(5)).unwrap();
        if matches!(event, Event::Resolved(..)) {
            c.handle(event, &ui);
            break;
        }
    };
    // A link that starts Nova waits for the first page.
    let id = entry(&c, &small, "0002");
    c.handle(Event::Open(nova_core::url(&small_id, Some(id))), &ui);
    assert!(c.current.is_none());
    c.refresh(true);
    settle(&mut c);
    assert_eq!((&c.target.page, ui.chosen.take()), (&small, vec![2]));

    // The file can be far down, and the first rows come without it.
    let id = entry(&c, &long, "1599");
    c.handle(Event::Open(nova_core::url(&long_id, Some(id))), &ui);
    settle(&mut c);
    assert_eq!((&c.target.page, ui.chosen.take()), (&long, vec![COUNT - 1]));
    // A search does not hide it.
    c.handle(Event::Search("0001".into()), &ui);
    settle(&mut c);
    c.handle(Event::Open(nova_core::url(&long_id, Some(id))), &ui);
    settle(&mut c);
    assert_eq!((c.target.query.as_str(), ui.chosen.take()), ("", vec![COUNT - 1]));

    c.handle(Event::Open(nova_core::url(&small_id, None)), &ui);
    settle(&mut c);
    assert_eq!((&c.target.page, ui.chosen.take()), (&small, vec![]));
    c.handle(Event::Open(nova_core::url(&small_id, Some(99))), &ui);
    settle(&mut c);
    assert_eq!((&c.target.page, ui.chosen.take()), (&small, vec![]));
    resolve(&mut c);
    assert!(c.status == NOT_HERE && c.sought.is_none());
    c.handle(Event::Open(nova_core::url(&small_id, Some(1))), &ui);
    settle(&mut c);
    assert_eq!((c.status.as_str(), ui.chosen.take()), ("Ready", vec![0]));
    // One that is still sought is dropped when the user goes elsewhere.
    c.navigation = navigation::Navigation::new(c.node.clone(), c.bus.clone());
    c.handle(Event::Open(nova_core::url(&long_id, Some(id))), &ui);
    c.handle(Event::Go(Page::Library), &ui);
    settle(&mut c);
    assert_eq!((&c.target.page, ui.chosen.take()), (&Page::Library, vec![]));
    assert!(c.sought.is_none());

    let Page::Index(local) = &small else { unreachable!() };
    let pinned = nova_core::version_url(&small_id, 1);
    let updated = serde_json::json!({"title":"New title"}).as_object().unwrap().clone();
    c.node.set_fields(local, 1, updated).unwrap();
    let second = c.node.publish(local, "main", None).unwrap();
    ui.answers.borrow_mut().push_back(form(&[]));
    c.handle(Event::Open(pinned.clone()), &ui);
    settle(&mut c);
    resolve(&mut c);
    assert!(ui.record.borrow().contains("Version 0"));
    assert!(!ui.record.borrow().contains("New title"));
    assert_eq!(*ui.copied.borrow(), pinned);
    assert!(ui.chosen.take().is_empty(), "a version link never selects the current row");
    c.node.remove_file(local, 1).unwrap();
    c.node.publish(local, "main", None).unwrap();
    ui.answers.borrow_mut().push_back(form(&[]));
    c.handle(Event::Open(nova_core::url(&small_id, Some(1))), &ui);
    settle(&mut c);
    resolve(&mut c);
    assert!(ui.record.borrow().contains("Removed in version 2"));
    assert!(ui.record.borrow().contains("New title"));
    assert_eq!(*ui.copied.borrow(), nova_core::version_url(&second.id, 1));
    ui.answers.borrow_mut().push_back(None);
    c.handle(Event::Submit(Page::Follow, form(&[&pinned, "false"]).unwrap().into()), &ui);
    settle(&mut c);
    resolve(&mut c);
    assert!(ui.record.borrow().contains("Version 0"));
    assert_eq!(ui.alerts.get(), 0);
    for bad in ["nova:", "nova:index:12", "nova:version:00", &format!("nova:index:{small_id}/entry/x")] {
        c.handle(Event::Open(bad.into()), &ui);
    }
    assert_eq!((ui.alerts.get(), &c.target.page), (4, &small));
}

#[test]
fn rapid_folder_switches_share_pending_reads_and_ignore_stale_replies() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _) = setup(&dir.path().join("profile"));
    let ui = TestUi::default();
    let id = c.node.create_index("Music").unwrap().id;
    let albums = ["One", "Two"].map(|name| {
        let folder = dir.path().join(name);
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("song"), name).unwrap();
        folder
    });
    c.node.add_files(&id, &albums, &Default::default()).unwrap();
    c.present(&ui, Box::new(Screen::load(&c.node, Location::default(), None).unwrap()));
    let selected = |c: &Controller| c.detail.as_ref().unwrap().clone();
    c.select(&ui, Some(0));
    let first = selected(&c).borrow().id;
    c.select(&ui, Some(1));
    let second = selected(&c).borrow().id;
    c.select(&ui, Some(0));
    let current = selected(&c);
    assert_ne!(current.borrow().id, first);
    assert!(matches!(current.borrow().files, Files::Loading(n) if n == first));
    let mut replies = BTreeMap::new();
    while replies.len() < 2 {
        if let Event::Listed(id, result) = events.recv_timeout(Duration::from_secs(5)).unwrap() {
            replies.insert(id, result);
        }
    }
    let drawn = ui.details.get();
    c.listed(&ui, second, replies.remove(&second).unwrap());
    assert_eq!(ui.details.get(), drawn);
    assert!(current.borrow().loading());
    c.listed(&ui, first, replies.remove(&first).unwrap());
    assert!(current.borrow().tree().is_some());
    assert_eq!(ui.details.get(), drawn + 1);
    c.select(&ui, Some(1));
    let cached = selected(&c);
    assert!(cached.borrow().tree().is_some());
    c.listed(&ui, first, Err("late".into()));
    assert!(cached.borrow().tree().is_some());

    // A new file list for the same entry must never show the previous tree.
    let row = &mut c.current.as_mut().unwrap().rows[1];
    row.file.as_mut().unwrap().file.files.as_mut().unwrap().root = "0".repeat(64);
    c.select(&ui, Some(1));
    let changed = selected(&c);
    assert!(changed.borrow().loading());
    let request = changed.borrow().id;
    c.listed(&ui, request, Err("Unavailable".into()));
    assert_eq!(changed.borrow().note(Default::default()), "Unavailable");
    c.select(&ui, None);
    c.select(&ui, Some(1));
    assert!(selected(&c).borrow().loading(), "a failed read must be retried");
}

#[test]
fn a_selected_folder_lists_its_files_and_downloads_the_checked_ones() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, queue) = setup(dir.path());
    let ui = TestUi::default();
    let album = dir.path().join("Album");
    for (path, text) in [("Disc 1/1.flac", "one"), ("Disc 1/2.flac", "two"), ("Disc 2/1.flac", "three"), ("notes", "n")]
    {
        let path = album.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let out = dir.path().join("out");
    c.node.set_downloads_dir(Some(&out)).unwrap();
    let id = c.node.create_index("Music").unwrap().id;
    let wait = |c: &mut Controller| {
        while !c.active.is_empty() {
            c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
        }
    };
    let answer = |c: &mut Controller| {
        let (generation, location, cache, _) = queue.try_iter().last().unwrap();
        let screen = Screen::load(&c.node, location, cache).unwrap();
        c.handle(Event::Loaded(generation, Ok(Box::new(screen))), &ui);
    };
    c.target = Location { page: Page::Index(id.clone()), ..Default::default() };
    c.refresh(true);
    answer(&mut c);
    assert_eq!(c.current.as_ref().unwrap().adding, [Action::AddFiles, Action::AddFolder, Action::AddIndex]);
    *ui.picked.borrow_mut() = vec![album.clone()];
    ui.answers.borrow_mut().push_back(Some(vec![r#"{"artist":"Kelvin"}"#.into()]));
    c.handle(Event::Run(Action::AddFolder, None), &ui);
    wait(&mut c);
    *ui.picked.borrow_mut() = vec![album.join("notes")];
    ui.answers.borrow_mut().push_back(Some(vec!["{}".into()]));
    c.handle(Event::Run(Action::AddFiles, None), &ui);
    wait(&mut c);
    answer(&mut c);
    let rows = &c.current.as_ref().unwrap().rows;
    let folder = rows.iter().position(|r| r.cells[0] == "Album").unwrap();
    assert_eq!(rows[folder].actions, [Action::Download, Action::Fields, Action::Remove]);
    assert_eq!(default_action(true, &rows[folder].actions), None);

    c.handle(Event::Select(Some(folder)), &ui);
    assert!(c.detail.as_ref().unwrap().borrow().loading());
    let detail = c.detail.clone().unwrap();
    while detail.borrow().tree().is_none() {
        c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
    }
    let shown = detail.borrow().id;
    let node = |name: &str| {
        let detail = detail.borrow();
        let tree = detail.tree().unwrap();
        (0..7).find(|&i| tree.name(i) == name).unwrap()
    };
    let status = |name: &str| {
        let n = node(name);
        detail.borrow().tree().unwrap().bar(n).unwrap_or_default()
    };
    let (disc, second) = (node("Disc 1"), node("2.flac"));

    detail.borrow_mut().tree_mut().unwrap().toggle(0);
    c.handle(Event::Run(Action::Download, Some(folder)), &ui);
    assert!(c.downloads.is_empty() && c.status.contains("Check at least one"));
    detail.borrow_mut().tree_mut().unwrap().toggle(second);
    c.handle(Event::Run(Action::Download, Some(folder)), &ui);
    assert_eq!((status("2.flac").state, status("Disc 2").state), (Some(DownloadState::InProgress), None));
    c.handle(Event::Node(shown, second, Action::Download), &ui);
    assert_eq!(c.downloads.len(), 1, "a file downloads once");
    wait(&mut c);
    assert_eq!(status("Album").percent, 25);
    assert_eq!(std::fs::read(out.join("Album/Disc 1/2.flac")).unwrap(), b"two");
    assert_eq!(std::fs::read_dir(out.join("Album/Disc 1")).unwrap().count(), 1);

    c.handle(Event::Node(shown, disc, Action::Download), &ui);
    wait(&mut c);
    assert_eq!((status("Disc 1").percent, status("Album").percent), (100, 50));

    // Editing the metadata keeps the tree with its checks.
    ui.answers.borrow_mut().push_back(Some(vec![r#"[{"name":"year","kind":1,"value":"2024"}]"#.into()]));
    c.handle(Event::Run(Action::Fields, Some(folder)), &ui);
    wait(&mut c);
    answer(&mut c);
    let drawn = ui.details.get();
    c.handle(Event::Select(Some(folder)), &ui);
    assert_eq!(ui.details.get(), drawn);
    assert!(Rc::ptr_eq(&detail, c.detail.as_ref().unwrap()) && detail.borrow().metadata[0].value == "2024");
    assert!(detail.borrow().own);

    detail.borrow_mut().tree_mut().unwrap().toggle(0);
    c.handle(Event::Run(Action::Download, Some(folder)), &ui);
    wait(&mut c);
    answer(&mut c);
    let row = &c.current.as_ref().unwrap().rows[folder];
    assert_eq!((row.saved.as_ref(), row.download_state()), (Some(&out.join("Album")), Some(DownloadState::Complete)));
    assert_eq!(default_action(true, &row.actions), Some(Action::Reveal));

    c.handle(Event::Select(Some(1 - folder)), &ui);
    assert!(!c.detail.as_ref().unwrap().borrow().is_folder());
    c.handle(Event::Node(shown, 0, Action::Download), &ui);
    assert!(c.downloads.is_empty(), "an action for a folder no longer shown is ignored");
    let before = ui.details.get();
    c.handle(Event::Select(Some(folder)), &ui);
    let current = c.detail.as_ref().unwrap().borrow();
    assert_eq!(ui.details.get(), before + 1);
    assert_ne!(current.id, shown);
    assert_eq!(current.tree().expect("reselecting a folder must be immediate").bar(0).unwrap().percent, 100);
    drop(current);
    c.go(&ui, Page::Library);
    answer(&mut c);
    assert!(c.detail.is_none());
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn chosen_keys_move_to_another_device_through_settings() {
    let dir = tempfile::tempdir().unwrap();
    let ui = TestUi::default();
    let file = dir.path().join("keys.json");
    ui.picked.borrow_mut().push(file.clone());
    let open = |name: &str, act: fn(&TestUi, &mut dyn Pages)| {
        let (mut c, events, _queue) = setup(&dir.path().join(name));
        if name == "old" {
            let keys = nova_core::IndexKeys {
                peering: Some(nova_core::Secret::generate()),
                encryption: Some(nova_core::Secret::generate()),
            };
            c.node.create_private_index("Deals", &keys).unwrap();
            c.node.generate_key("main", None).unwrap();
        }
        c.present(&ui, Box::new(Screen::load(&c.node, Location::default(), None).unwrap()));
        visit(&ui, move |ui, pages| {
            act(ui, pages);
            false
        });
        c.handle(Event::Run(Action::Settings, None), &ui);
        while !c.active.is_empty() {
            c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
        }
        assert!(ui.answers.borrow().is_empty() && ui.visits.borrow().is_empty());
        c.node.all_keys().unwrap()
    };
    let old = open("old", |ui, s| {
        let Field::List(_, grid, _, _) = s.fields(6)[0] else { panic!() };
        assert_eq!(grid.rows.len(), 3);
        assert_eq!(grid.columns.iter().map(|c| c.0).collect::<Vec<_>>(), ["Type", "Name", "Protection"]);
        // Nothing chosen, then different passphrases, then a good export without the peering key.
        let answers: [&[&str]; 3] = [&["000", "", ""], &["101", "a", "b"], &["101", "pass", "pass"]];
        press(ui, s, 6, "0", "Export…", &answers);
    });
    assert_eq!(ui.alerts.get(), 3);
    let new = open("new", |ui, s| press(ui, s, 6, "", "Import…", &[&["wrong", "", ""], &["pass", "", ""]]));
    assert_eq!(ui.alerts.get(), 5);
    let ids = |keys: &[nova_core::StoredKey]| keys.iter().map(|k| (k.id.clone(), k.title())).collect::<Vec<_>>();
    assert_eq!(ids(&new), [ids(&old)[0].clone(), ids(&old)[2].clone()]);
}

#[test]
fn listed_indexes_are_followed_from_their_row_and_turn_green() {
    let dir = tempfile::tempdir().unwrap();
    let owner = Nova::open(dir.path().join("owner")).unwrap();
    owner.generate_key("main", None).unwrap();
    let films = owner.create_index("Films").unwrap().id;
    let child = owner.publish(&films, "main", None).unwrap();
    let hub = owner.create_index("Hub").unwrap().id;
    owner.add_indexes(&hub, &[films], &Default::default()).unwrap();
    let head = owner.publish(&hub, "main", None).unwrap();
    let server = owner.serve_direct().unwrap();

    let profile = dir.path().join("reader");
    let mut node = Nova::open(&profile).unwrap();
    node.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
    let node = Arc::new(node);
    let (mut c, events, queue) = setup(&profile);
    c.navigation = navigation::Navigation::new(node.clone(), c.bus.clone());
    c.node = node;
    let ui = TestUi::default();
    let settle = |c: &mut Controller| {
        while !c.active.is_empty() {
            c.handle(events.recv_timeout(Duration::from_secs(20)).unwrap(), &ui);
        }
        let (generation, location, cache, _) = queue.try_iter().last().unwrap();
        let screen = Screen::load(&c.node, location, cache).unwrap();
        c.handle(Event::Loaded(generation, Ok(Box::new(screen))), &ui);
    };
    // A link to an index that is not in the library asks before anything is fetched.
    let screen = Screen::load(&c.node, Location::default(), None).unwrap();
    c.present(&ui, Box::new(screen));
    let url = nova_core::url(&head.index_id, Some(1));
    ui.answers.borrow_mut().push_back(None);
    c.handle(Event::Open(url.clone()), &ui);
    assert!(c.active.is_empty() && c.node.followed().unwrap().is_empty());
    // The first yes is to follow it and the second to trust its signer.
    ui.answers.borrow_mut().extend([form(&[]), form(&[])]);
    c.handle(Event::Open(url), &ui);
    settle(&mut c);
    let past = c.node.history_entries(&c.node.history_order().unwrap()).unwrap();
    let transfer = past_row(past.into_iter().next().unwrap().unwrap(), crate::rows::Slot::File(0));
    assert_eq!(transfer.actions, [Action::CopyUrl]);
    assert_eq!(transfer.copy, head.index_id);
    assert_eq!((ui.alerts.get(), ui.answers.borrow().len(), ui.chosen.take()), (0, 0, vec![0]));
    let page = Page::Index(head.index_id);
    let row = |c: &Controller| {
        let screen = c.current.as_ref().unwrap();
        assert_eq!(screen.location.page, page);
        screen.rows[0].clone()
    };
    assert_eq!(
        (row(&c).kind, row(&c).actions.as_slice()),
        (Kind::Index, &[Action::FollowRow, Action::CopyUrl, Action::CopyVersionUrl][..])
    );
    c.handle(Event::Run(Action::CopyUrl, Some(0)), &ui);
    assert_eq!(*ui.copied.borrow(), format!("nova:index:{}", child.index_id));
    let listed = row(&c).file.unwrap().file;
    let change =
        nova_core::Change { kind: nova_core::ChangeKind::Removed, id: listed.id, before: Some(listed), after: None };
    assert_eq!(history::line(&change).index_id, Some(child.index_id));
    assert_eq!(c.target.page, page);
    assert_eq!((row(&c).download_state(), default_action(true, &row(&c).actions)), (None, None));
    c.handle(Event::Run(Action::Open, Some(0)), &ui);
    c.queue.pause_all(true);
    c.handle(Event::Run(Action::FollowRow, Some(0)), &ui);
    assert!(row(&c).actions.contains(&Action::Pause));
    c.handle(Event::Run(Action::Pause, Some(0)), &ui);
    c.handle(Event::Run(Action::ResumeAll, None), &ui);
    assert_eq!(row(&c).held, Some("Paused"));
    c.handle(Event::Run(Action::Resume, Some(0)), &ui);
    settle(&mut c);
    assert_eq!(ui.alerts.get(), 0);
    assert_eq!(row(&c).download_state(), Some(DownloadState::Complete));
    assert_eq!(row(&c).actions, [Action::Open, Action::CopyUrl, Action::CopyVersionUrl]);
    let listed = row(&c).page.unwrap();
    c.handle(Event::Run(Action::Open, Some(0)), &ui);
    settle(&mut c);
    assert_eq!(c.current.as_ref().unwrap().location.page, listed);

    // The follower lists it in an index of their own, from the menu.
    let own = c.node.create_index("Own").unwrap().id;
    c.go(&ui, Page::Index(own));
    settle(&mut c);
    assert_eq!(
        c.node
            .addable_indexes(&match &c.target.page {
                Page::Index(id) => id.clone(),
                _ => panic!(),
            })
            .unwrap()
            .len(),
        2
    );
    ui.answers.borrow_mut().push_back(form(&["11"]));
    c.handle(Event::Run(Action::AddIndex, None), &ui);
    settle(&mut c);
    let rows = &c.current.as_ref().unwrap().rows;
    assert_eq!(rows.len(), 2);
    for row in rows.iter() {
        assert_eq!(row.actions, [Action::Open, Action::CopyUrl, Action::Fields, Action::Remove]);
        assert_eq!(row.download_state(), Some(DownloadState::Complete));
    }
    c.handle(Event::Run(Action::AddIndex, None), &ui);
    assert_eq!(ui.alerts.get(), 1);
}

#[test]
fn a_form_with_an_error_comes_back_as_it_was_filled_in() {
    #[derive(Default)]
    struct Forms(RefCell<Vec<Vec<String>>>);
    impl Ui for Forms {
        fn form(&self, _: &str, _: &str, fields: &[Field], _: &str) -> Option<Vec<String>> {
            let shown = fields.iter().map(|f| match f {
                Field::Text(_, v) => v.to_string(),
                Field::Check(_, on) => on.to_string(),
                Field::Choice(_, options) => options[0].clone(),
                _ => String::new(),
            });
            self.0.borrow_mut().push(shown.collect());
            Some(["mine", "true", "b", "secret"].map(String::from).to_vec())
        }
        fn alert(&self, _: &str, _: &str) {}
        fn draw(&self, _: &Screen) {}
        fn status(&self, _: &str, _: usize) {}
        fn transfer(&self, _: usize, _: &Row) {}
        fn settings(&self, _: &mut dyn Pages, _: usize) -> bool {
            false
        }
        fn quit(&self) {}
        fn files(&self, _: Action) -> Vec<PathBuf> {
            vec![]
        }
        fn key_file(&self, _: &str, _: Option<&str>) -> Option<PathBuf> {
            None
        }
        fn detail(&self, _: Option<&Shared>) {}
        fn detail_changed(&self) {}
        fn download_changed(&self) {}
        fn copy(&self, _: &str) {}
    }
    let ui = Forms::default();
    let fields = [
        Field::Text("Name", "old"),
        Field::Check("On", false),
        Field::Choice("Pick", vec!["a".into(), "b".into()]),
        Field::Secret("Passphrase"),
    ];
    let mut tries = 0;
    let done = ask(&ui, "", "", &fields, "", |v| {
        tries += 1;
        if tries == 1 {
            Err("No".into())
        } else {
            Ok(v[0].clone())
        }
    });
    assert_eq!(done.unwrap(), "mine");
    assert_eq!(
        *ui.0.borrow(),
        [["old", "false", "a", ""], ["mine", "true", "b", ""]].map(|v| v.map(String::from).to_vec())
    );
}

#[test]
fn a_selected_row_is_found_after_the_list_changes() {
    use crate::view::find_again;
    let list = |ids: &[i64]| -> Rows {
        let rows = ids.iter().map(|id| {
            let file = nova_core::FileEntry { id: *id as _, ..Default::default() };
            let hit = Hit { index_id: String::new(), index_name: String::new(), version: None, file };
            Row { file: Some(hit), ..Default::default() }
        });
        rows.collect::<Vec<_>>().into()
    };
    let old = list(&[1, 2, 3]);
    assert_eq!(find_again(&old, Some(1), &list(&[1, 9, 2])), Some(2));
    assert_eq!(find_again(&old, Some(1), &list(&[1, 3])), Some(1));
    assert_eq!(find_again(&old, Some(2), &list(&[1, 2])), None);
    let other = |text: &str| Rows::from(vec![Row { copy: text.into(), ..Default::default() }]);
    assert_eq!(find_again(&other("3 ms"), Some(0), &other("4 ms")), Some(0));
}

#[test]
fn rows_and_pages_are_added_to_your_own_indexes_unless_they_are_private() {
    let dir = tempfile::tempdir().unwrap();
    let node = Arc::new(Nova::open(dir.path()).unwrap());
    node.generate_key("main", None).unwrap();
    let path = dir.path().join("song.txt");
    std::fs::write(&path, "song").unwrap();
    let public = node.create_index("Public").unwrap().id;
    let keys = nova_core::IndexKeys { peering: None, encryption: Some(nova_core::Secret::generate()) };
    let private = node.create_private_index("Private", &keys).unwrap().id;
    for id in [&public, &private] {
        node.add_files(id, std::slice::from_ref(&path), &Default::default()).unwrap();
    }
    let load = |node: &Arc<Nova>, id: &str| {
        Screen::load(node, Location { page: Page::Index(id.into()), ..Default::default() }, None).unwrap()
    };
    let options = |s: &Screen| s.catalog.add_options(s.rows[0].file.as_ref().unwrap());
    let names = |options: Vec<(Action, String)>| options.into_iter().map(|(_, name)| name).collect::<Vec<_>>();
    let screen = load(&node, &public);
    assert!(options(&screen).is_empty(), "no other index of your own can hold it");
    let (mine, twin) = (node.create_index("Mine").unwrap().id, node.create_index("Twin").unwrap().id);
    node.rename_index(&twin, "Mine").unwrap();
    let screen = load(&node, &public);
    let mut shown = names(options(&screen));
    shown.sort();
    let mut expected = [&mine, &twin].map(|id| format!("Mine  ·  {}", short(id)));
    expected.sort();
    assert_eq!(shown, expected);
    assert!(options(&load(&node, &private)).is_empty(), "private entries stay where they are");
    let page = |s: &Screen, id: &str| names(s.catalog.add_page_options(&Page::Index(id.into())));
    assert!(page(&screen, &public).is_empty(), "unpublished");
    assert!(page(&screen, &private).is_empty());
    node.publish(&public, "main", None).unwrap();
    node.publish(&private, "main", None).unwrap();
    let screen = load(&node, &public);
    assert_eq!((page(&screen, &public).len(), page(&screen, &private).len()), (3, 0));
    drop(node);

    let (mut c, events, queue) = setup(dir.path());
    let ui = TestUi::default();
    let settle = |c: &mut Controller| {
        while !c.active.is_empty() {
            c.handle(events.recv_timeout(Duration::from_secs(20)).unwrap(), &ui);
        }
        let (generation, location, cache, _) = queue.try_iter().last().unwrap();
        let screen = Screen::load(&c.node, location, cache).unwrap();
        c.handle(Event::Loaded(generation, Ok(Box::new(screen))), &ui);
    };
    c.go(&ui, Page::Index(public.clone()));
    settle(&mut c);
    let own = u64::from_str_radix(&mine, 16).unwrap();
    ui.answers.borrow_mut().push_back(None);
    c.handle(Event::Run(Action::AddTo(own), Some(0)), &ui);
    assert!(c.active.is_empty(), "nothing is added without a yes");
    ui.answers.borrow_mut().extend([form(&[""]), form(&[""]), form(&[""])]);
    c.handle(Event::Run(Action::AddTo(own), Some(0)), &ui);
    settle(&mut c);
    assert_eq!((ui.alerts.get(), c.status.as_str()), (0, "Added to “Mine”"));
    c.handle(Event::OnPage(Page::Index(public), Action::AddTo(own)), &ui);
    settle(&mut c);
    assert_eq!(ui.alerts.get(), 0);
    let rows = load(&c.node, &mine).rows;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|r| r.kind == Kind::Index && r.cells[0] == "Public"));
    c.handle(Event::Run(Action::AddTo(own), Some(0)), &ui);
    settle(&mut c);
    assert_eq!(ui.alerts.get(), 1, "it is there already");
}

#[test]
fn index_details_show_the_history_and_save_edits() {
    use crate::history::Mark;
    const COUNT: usize = 400;
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(&dir.path().join("node"));
    let ui = TestUi::default();
    c.node.generate_key("main", None).unwrap();
    let id = c.node.create_index("Songs").unwrap().id;
    let files: Vec<_> = (0..COUNT + 2).map(|i| dir.path().join(format!("{i}.txt"))).collect();
    for path in &files {
        std::fs::write(path, "text").unwrap();
    }
    let show = |c: &mut Controller| {
        let location = Location { page: Page::Index(id.clone()), ..Default::default() };
        let screen = Screen::load(&c.node, location, None).unwrap();
        c.target = screen.location.clone();
        c.present(&ui, Box::new(screen));
    };
    c.node.add_files(&id, &files[..2], &Default::default()).unwrap();
    show(&mut c);
    let tones = |c: &Controller| c.current.as_ref().unwrap().rows.iter().map(Row::tone).collect::<Vec<_>>();
    assert_eq!(tones(&c), [Tone::Amber, Tone::Amber]);
    c.node.publish(&id, "main", None).unwrap();
    show(&mut c);
    assert_eq!(tones(&c), [Tone::Plain, Tone::Plain]);
    assert_eq!(c.current.as_ref().unwrap().primary(), Some(Action::Add));
    c.node.add_files(&id, &files[2..], &Default::default()).unwrap();
    let latest = c.node.publish(&id, "main", None).unwrap();
    c.node.set_fields(&id, 1, serde_json::json!({"genre": "Dub"}).as_object().unwrap().clone()).unwrap();
    show(&mut c);
    let screen = c.current.as_ref().unwrap();
    assert!(screen.subtitle.ends_with("1 unpublished change"), "{}", screen.subtitle);
    assert_eq!(screen.primary(), Some(Action::Publish));
    let row = screen.rows.iter().find(|r| r.unpublished).unwrap();
    assert_eq!((tones(&c).iter().filter(|t| **t == Tone::Amber).count(), row.file.as_ref().unwrap().file.id), (1, 1));
    assert!(row.details.contains("\nChanged since version 1\n"));

    let first = ["Not published yet", "Version 1", "Version 0"];
    visit(&ui, move |ui, s| {
        assert_eq!(s.names(), ["Overview", "History", "Metadata", "Vocabulary", "Index properties"]);
        index::settle(s);
        let view = |s: &dyn Pages| match &s.fields(1)[..] {
            [Field::History(view)] => (*view).clone(),
            _ => panic!("the history is alone in its section"),
        };
        let now = view(s);
        assert_eq!(now.versions.iter().map(|v| v[0].as_str()).collect::<Vec<_>>(), first);
        assert_eq!(now.summary, "1 changed");
        assert_eq!(now.versions[2][3], latest.index_id);
        assert_eq!(now.versions[1][3], latest.id);
        assert!(now.versions[0][3].is_empty());
        s.told(ui, Told::CopyVersion(0));
        assert!(ui.copied.borrow().is_empty());
        s.told(ui, Told::CopyVersion(1));
        assert_eq!(*ui.copied.borrow(), latest.id);
        assert_eq!(now.columns, ["genre"]);
        assert_eq!(now.cell(now.lines.get(0).unwrap(), 2), "+ Dub");
        // Older changes are read once they are asked for, some at a time.
        s.told(ui, Told::Version(1));
        assert_eq!(view(s).summary, "Loading…");
        index::settle(s);
        let now = view(s);
        assert_eq!((now.summary.as_str(), now.lines.len()), ("400 added", COUNT));
        assert_eq!(now.lines.held.len(), history::PAGE, "a long list holds a part");
        assert!(now.lines.get(COUNT - 1).is_none() && !now.lines.lacks(&(0..20)));
        s.told(ui, Told::Seen(COUNT - 20..COUNT));
        while view(s).lines.get(COUNT - 1).is_none() {
            index::settle(s);
        }
        assert_eq!(view(s).lines.get(COUNT - 1).unwrap().mark, Mark::Added);
        s.told(ui, Told::Seen(0..20));
        while view(s).lines.get(0).is_none() {
            index::settle(s);
        }
        ui.answers.borrow_mut().push_back(form(&[""]));
        s.told(ui, Told::Line(0));
        assert!(ui.copied.borrow().starts_with("2.txt\n4 B\n"));
        assert!(ui.copied.borrow().contains(&nova_core::version_url(&latest.id, 3)));
        // A bad schema leads back to its section, and nothing is saved.
        change(s, 0, 0, "Tunes");
        change(s, 2, 1, "9");
        assert_eq!(s.check(ui), Err(2));
        change(s, 2, 1, "2");
        true
    });
    c.handle(Event::Run(Action::Manage, None), &ui);
    assert_eq!(ui.alerts.get(), 1);
    assert_eq!(c.node.indexes().unwrap()[0].name, "Tunes");
    assert_eq!(c.node.index_config(&id).unwrap().depth, 2);
    assert!(c.status.starts_with("Saved"));

    let gone = id.clone();
    visit(&ui, move |ui, s| {
        ui.answers.borrow_mut().extend([None, form(&[])]);
        s.press(ui, 0, "Delete index…");
        assert!(!s.done());
        s.press(ui, 0, "Delete index…");
        assert!(s.done());
        false
    });
    c.handle(Event::Run(Action::Manage, None), &ui);
    while !c.active.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
    }
    assert!(c.node.indexes().unwrap().iter().all(|i| i.id != gone));
}

#[test]
fn publish_waits_for_a_change() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(&dir.path().join("profile"));
    let ui = TestUi::default();
    c.node.generate_key("main", None).unwrap();
    let id = c.node.create_index("Music").unwrap().id;
    let file = dir.path().join("a.txt");
    std::fs::write(&file, "a").unwrap();
    let page = Location { page: Page::Index(id.clone()), ..Default::default() };
    let load = |c: &Controller| Box::new(Screen::load(&c.node, page.clone(), None).unwrap());
    let publish = |c: &mut Controller, first: bool| {
        c.target = page.clone();
        c.present(&ui, load(c));
        ui.answers.borrow_mut().push_back(form(&["main"]));
        if first {
            ui.answers.borrow_mut().push_back(form(&[])); // Copy the permanent ID
        }
        c.handle(Event::Run(Action::Publish, None), &ui);
        while !c.active.is_empty() {
            c.handle(events.recv_timeout(Duration::from_secs(10)).unwrap(), &ui);
        }
        assert!(ui.answers.borrow().is_empty());
        c.node.indexes().unwrap().pop().unwrap().published.unwrap()
    };
    let draft = load(&c);
    assert!(draft.is_enabled(Action::Publish), "a new index can be published");
    assert_eq!(draft.catalog.page_actions(&page.page, false), [Action::Manage]);
    let first = publish(&mut c, true);
    assert_eq!(*ui.copied.borrow(), first.index_id);
    ui.copied.borrow_mut().clear();
    let screen = load(&c);
    assert!(!screen.is_enabled(Action::Publish) && screen.is_enabled(Action::Add));
    c.present(&ui, screen);
    events.try_iter().for_each(drop);
    c.handle(Event::Run(Action::Publish, None), &ui);
    assert!(c.active.is_empty());
    assert!(c.node.publish(&id, "main", None).unwrap_err().contains("Nothing has changed"));
    c.node.add_files(&id, &[file], &Default::default()).unwrap();
    assert!(load(&c).is_enabled(Action::Publish));
    let next = publish(&mut c, false);
    assert_eq!(c.status, "Published successfully");
    assert!(ui.copied.borrow().is_empty());
    assert_ne!(next.id, first.index_id);
    assert_eq!(next.index_id, first.index_id);
    c.present(&ui, load(&c));
    c.handle(Event::Run(Action::CopyIndexId, None), &ui);
    assert_eq!(*ui.copied.borrow(), first.index_id);
    ui.copied.borrow_mut().clear();
    visit(&ui, |ui, s| {
        press(ui, s, 0, "Music", "Copy index ID", &[]);
        false
    });
    c.handle(Event::Run(Action::Manage, None), &ui);
    assert_eq!(*ui.copied.borrow(), first.index_id);
    let picker = Grid::indexes(std::iter::once(("Music", next.index_id.as_str())));
    assert_eq!(picker.index_ids, [first.index_id.as_str()]);
    assert_eq!(picker.rows[0][1], short(&next.index_id));
    ui.copied.borrow_mut().clear();
    c.present(&ui, Box::new(Screen::load(&c.node, Location::default(), None).unwrap()));
    assert!(c.current.as_ref().unwrap().rows[0].actions.contains(&Action::CopyUrl));
    c.handle(Event::Run(Action::CopyUrl, Some(0)), &ui);
    let hit = c.current.as_ref().unwrap().rows[0].file.clone().unwrap();
    assert_eq!(*ui.copied.borrow(), format!("nova:index:{}/entry/{}", first.index_id, hit.file.id));
    assert_eq!(*ui.copied.borrow(), c.node.related(&hit).unwrap().subject, "reference fields use the same address");
    // Its URL leads back to the index.
    let url = ui.copied.borrow().clone();
    c.handle(Event::Run(Action::CopyVersionUrl, Some(0)), &ui);
    assert_eq!(*ui.copied.borrow(), nova_core::version_url(&next.id, hit.file.id));
    c.present(
        &ui,
        Box::new(Screen::load(&c.node, Location { page: Page::Follow, ..Default::default() }, None).unwrap()),
    );
    c.handle(Event::Submit(Page::Follow, form(&[&url, "false"]).unwrap().into()), &ui);
    assert_eq!((ui.alerts.get(), &c.target.page), (0, &Page::Index(id)));
    assert_eq!(default_action(false, &[Action::CopyUrl]), None);
}

#[test]
fn vocabulary_editor_persists_reference_types_and_index_properties() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _events, _reads) = setup(&dir.path().join("profile"));
    let id = c.node.create_index("Library").unwrap().id;
    let ui = TestUi::default();
    let location = Location { page: Page::Index(id.clone()), ..Default::default() };
    c.target = location.clone();
    let screen = Screen::load(&c.node, location, None).unwrap();
    c.present(&ui, Box::new(screen));
    visit(&ui, |ui, pages| {
        pages.keep(3, vec!["schema:Book".into(), "0".into()]);
        ui.answers.borrow_mut().push_back(form(&["dct:creator", "", "Author", "true", "false", ""]));
        pages.press(ui, 3, "Add property…");
        let Field::List(_, grid, _, _) = pages.fields(3)[1] else { panic!() };
        assert_eq!(grid.rows[0], ["Author", "dct:creator", "Yes", "", ""]);
        ui.answers.borrow_mut().push_back(form(&["dct:isPartOf", "", "", "false", "false", ""]));
        pages.press(ui, 3, "Add property…");
        let Field::List(_, grid, _, _) = pages.fields(3)[1] else { panic!() };
        assert_eq!(grid.rows[1][0], "Is Part Of");
        let rows = [metadata::Entry {
            name: "dct:license".into(),
            kind: metadata::REFERENCE,
            value: "https://example.org/LICENSE".into(),
        }];
        pages.keep(4, vec![metadata::encode(&rows)]);
        true
    });
    c.handle(Event::Run(Action::Manage, None), &ui);
    assert_eq!(ui.alerts.get(), 0);
    let cfg = c.node.index_config(&id).unwrap();
    assert_eq!(cfg.semantics.class, "schema:Book");
    assert_eq!(cfg.semantics.alias("dct:creator"), Some("creator"));
    assert_eq!(cfg.semantics.properties["creator"].display_name(), "Author");
    assert_eq!(cfg.semantics.about["dct:license"]["@id"], "https://example.org/LICENSE");
    assert_eq!(cfg.schema["creator"], nova_core::query::FieldType::Reference);
    assert!(cfg.check_fields(&Default::default()).is_err());
}

#[test]
fn tables_keep_dots_in_names_and_empty_cells_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let (c, _, _) = setup(dir.path());
    c.node.create_index("Music").unwrap();
    c.node.create_index("Music · Live").unwrap();
    let catalog = Catalog::read(&c.node).unwrap();
    assert_eq!(
        catalog.warning_cells("Music · Live · 2 of 3 records unavailable"),
        ["Music · Live", "2 of 3 records unavailable"]
    );
    let keys =
        vec![(String::new(), "Generate new key".into()), ("peering:1234567890abcdef".into(), "Music · Live".into())];
    let (choices, selected) = key_choices(&keys, &keys[1].0);
    assert_eq!(choices[0], "Generate new key");
    assert_eq!(choices[selected], "Music · Live  ·  1234567890ab");
}

#[test]
fn transfer_metrics_are_separate_from_name_and_status() {
    let dir = tempfile::tempdir().unwrap();
    let (c, _, _) = setup(dir.path());
    let mut screen = Screen::load(&c.node, Location { page: Page::Transfers, ..Default::default() }, None).unwrap();
    let download = Active { status: "Downloading".into(), speed: "1 MiB/s".into(), ..Default::default() }.row(1, true);
    assert_eq!((download.cell(1), download.cell(5)), ("Downloading", "1 MiB/s"));
    let storing = Active { via: "Preservation".into(), preservation: Some((3, 9)), ..Default::default() }.row(2, false);
    assert_eq!((storing.cell(5), storing.cell(6), storing.cell(7)), ("", "3", "9"));
    screen.arrange(&c.node, vec![(storing, None)], &HashSet::new()).unwrap();
    assert_eq!(screen.columns[5..], ["Speed", "Records", "Chunks"]);
    screen.arrange(&c.node, vec![(download, None)], &HashSet::new()).unwrap();
    assert_eq!(screen.columns[5..], ["Speed", "", ""]);
}

#[test]
fn transfers_sidebar_toggles_without_leaving_all_files() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _, _) = setup(dir.path());
    let ui = TestUi::default();
    let screen = Screen::load(&c.node, Location::default(), None).unwrap();
    let catalog = screen.catalog.clone();
    c.present(&ui, Box::new(screen));
    let menu = || catalog.page_actions(&Page::Transfers, ui.transfers_paused.get());
    assert_eq!(menu(), [Action::PauseAll]);
    c.handle(Event::OnPage(Page::Transfers, menu()[0]), &ui);
    assert_eq!(c.target.page, Page::Library);
    assert_eq!(menu(), [Action::ResumeAll]);
    assert_eq!(c.queue.all_action(), menu()[0]);
    c.handle(Event::OnPage(Page::Transfers, menu()[0]), &ui);
    assert_eq!(c.target.page, Page::Library);
    assert_eq!(menu(), [Action::PauseAll]);
    assert_eq!(c.queue.all_action(), menu()[0]);
}

#[test]
fn pause_and_priority_follow_each_download_across_views() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _) = setup(dir.path());
    let ui = TestUi::default();
    let idx = c.node.create_index("Test").unwrap();
    let out = dir.path().join("out");
    c.node.set_downloads_dir(Some(&out)).unwrap();
    for name in ["first", "second"] {
        let path = dir.path().join(name);
        std::fs::write(&path, name).unwrap();
        c.node.add_files(&idx.id, &[path], &Default::default()).unwrap();
    }
    let show = |c: &mut Controller, page| {
        let screen = Screen::load(&c.node, Location { page, ..Default::default() }, None).unwrap();
        c.present(&ui, Box::new(screen));
    };
    let row = |c: &Controller, i: usize| c.current.as_ref().unwrap().rows[i].clone();
    show(&mut c, Page::Transfers);
    assert_eq!(c.current.as_ref().unwrap().buttons[0], Action::PauseAll);
    c.handle(Event::Run(Action::PauseAll, None), &ui);
    assert_eq!(c.current.as_ref().unwrap().buttons[0], Action::ResumeAll);
    show(&mut c, Page::Library);
    for i in 0..2 {
        c.handle(Event::Run(Action::Download, Some(i)), &ui);
        assert_eq!(row(&c, i).held, Some("Paused"));
    }
    let (first, second) = (row(&c, 0), row(&c, 1));
    let individual_menu = |row: &Row| {
        assert!(!row.actions.iter().any(|a| matches!(a, Action::PauseAll | Action::ResumeAll)));
    };
    individual_menu(&first);
    assert!(first.actions.contains(&Action::Pause));
    c.handle(Event::Run(Action::Priority(Priority::High), Some(0)), &ui);
    c.handle(Event::Run(Action::Pause, Some(0)), &ui);
    show(&mut c, Page::Transfers);
    let i = c.current.as_ref().unwrap().rows.iter().position(|r| r.job == first.job).unwrap();
    assert!(row(&c, i).actions.contains(&Action::Resume));
    assert!(row(&c, i).actions.contains(&Action::Priority(Priority::High)));
    individual_menu(&row(&c, i));
    c.handle(Event::Run(Action::ResumeAll, Some(i)), &ui);
    assert_eq!(c.queue.all_action(), Action::ResumeAll);
    c.handle(Event::OnPage(Page::Transfers, Action::ResumeAll), &ui);
    assert_eq!(c.current.as_ref().unwrap().buttons[0], Action::PauseAll);
    assert_eq!(row(&c, i).cells[1], "Paused");
    while c.downloads.len() == 2 {
        c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
    }
    assert!(out.join(&second.cells[0]).is_file());
    assert!(!out.join(&first.cells[0]).exists());
    show(&mut c, Page::Library);
    c.handle(Event::Select(Some(0)), &ui);
    let detail = c.detail.clone().unwrap();
    let id = detail.borrow().id;
    assert!(detail.borrow().tree().unwrap().actions(0).contains(&Action::Resume));
    c.handle(Event::Node(id, 0, Action::Resume), &ui);
    while !c.downloads.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
    }
    assert_eq!(c.node.history().unwrap().len(), 2);
    assert!(out.join(&first.cells[0]).is_file());
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn individual_folder_files_are_reordered_and_paused_without_losing_the_group() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _) = setup(dir.path());
    let ui = TestUi::default();
    let idx = c.node.create_index("Test").unwrap();
    let album = dir.path().join("album");
    std::fs::create_dir(&album).unwrap();
    for name in ["a", "b", "c"] {
        std::fs::write(album.join(name), name).unwrap();
    }
    c.node.add_files(&idx.id, &[album], &Default::default()).unwrap();
    c.node.set_downloads_dir(Some(&dir.path().join("out"))).unwrap();
    c.queue.pause_all(true);
    c.present(&ui, Box::new(Screen::load(&c.node, Location::default(), None).unwrap()));
    c.handle(Event::Select(Some(0)), &ui);
    let detail = c.detail.clone().unwrap();
    let id = detail.borrow().id;
    while detail.borrow().tree().is_none() {
        c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
    }
    c.handle(Event::Node(id, 3, Action::FilePriority(Priority::High)), &ui);
    c.handle(Event::Run(Action::Download, Some(0)), &ui);
    c.handle(Event::Node(id, 1, Action::Pause), &ui);
    assert_eq!(detail.borrow().tree().unwrap().priority(3), "High");
    assert!(detail.borrow().tree().unwrap().actions(1).contains(&Action::Resume));
    c.handle(Event::Run(Action::ResumeAll, None), &ui);
    loop {
        let event = events.recv_timeout(Duration::from_secs(5)).unwrap();
        let waiting = matches!(event, Event::Schedule);
        c.handle(event, &ui);
        if waiting {
            break;
        }
    }
    let saved = |c: &Controller| {
        c.node.history().unwrap().into_iter().rev().map(|t| t.folder.unwrap().file).collect::<Vec<_>>()
    };
    assert_eq!(saved(&c), ["c", "b"]);
    assert_eq!(detail.borrow().tree().unwrap().bar(1).unwrap().label(), "Paused");
    assert_eq!(detail.borrow().tree().unwrap().bar(2).unwrap().label(), "100%");
    c.handle(Event::Node(id, 1, Action::Resume), &ui);
    while !c.downloads.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
    }
    assert_eq!(saved(&c), ["c", "b", "a"]);
    assert_eq!(c.node.history_order().unwrap().len(), 1);
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn advanced_search_fills_in_the_query_of_the_page() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _events, _queue) = setup(&dir.path().join("node"));
    let ui = TestUi::default();
    let id = c.node.create_index("Songs").unwrap().id;
    let file = dir.path().join("a.txt");
    std::fs::write(&file, "a").unwrap();
    let fields = serde_json::json!({"genre":"Dub","rating":8});
    c.node.add_files(&id, &[file], fields.as_object().unwrap()).unwrap();
    c.target.page = Page::Index(id);
    let screen = Screen::load(&c.node, c.target.clone(), None).unwrap();
    c.present(&ui, Box::new(screen));
    let row = |name: &str, kind, value: &str| metadata::Entry { name: name.into(), kind, value: value.into() };
    // Conditions 1 and 4: a text is this, and a number is at least this.
    let rows = [row("genre", 1, "Dub"), row("rating", 4, "7"), row("", 0, "")];
    ui.answers.borrow_mut().push_back(form(&["live", &metadata::encode(&rows)]));
    c.handle(Event::Run(Action::AdvancedSearch, None), &ui);
    assert_eq!(c.target.query, "live genre=Dub rating>=7");
    assert_eq!(c.node.search(None, "genre=Dub rating>=7", 10, 0).unwrap().hits.len(), 1);
    // What cannot be searched for is said, and the form stays.
    ui.answers.borrow_mut().push_back(form(&["", &metadata::encode(&[row("rating", 4, "high")])]));
    ui.answers.borrow_mut().push_back(None);
    c.handle(Event::Run(Action::AdvancedSearch, None), &ui);
    assert_eq!((ui.alerts.get(), c.target.query.as_str()), (1, "live genre=Dub rating>=7"));
    c.target.page = Page::Transfers;
    c.handle(Event::Run(Action::AdvancedSearch, None), &ui);
    assert!(ui.answers.borrow().is_empty());
}
