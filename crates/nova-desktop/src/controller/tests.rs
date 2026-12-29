use super::*;
use crate::detail::{Chosen, Tab};
use nova_core::KeyKind;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

#[derive(Default)]
struct TestUi {
    columns: RefCell<Option<ChooseColumns>>,
    group: RefCell<Vec<usize>>,
    draws: Cell<usize>,
    transfers_paused: Cell<bool>,
    alerts: Cell<usize>,
    typing: Cell<usize>,
    details: Cell<usize>,
    copied: RefCell<String>,
    preview_title: RefCell<String>,
    added_signer: RefCell<Option<create::Key>>,
    picked: RefCell<Vec<PathBuf>>,
    save_as: RefCell<Option<PathBuf>>,
    answers: RefCell<VecDeque<Option<Vec<String>>>>,
    record: RefCell<String>,
    visits: RefCell<VecDeque<Visit>>,
    changed: RefCell<Vec<(usize, String)>>,
    chosen: RefCell<Vec<usize>>,
    shields: RefCell<Shields>,
    quits: Cell<usize>,
}

/// What a user does in the settings window. True saves.
type Visit = Box<dyn FnOnce(&TestUi, &mut dyn Pages) -> bool>;
type ChooseColumns = Box<dyn FnOnce(Picker) -> Option<Vec<Column>>>;

impl Ui for TestUi {
    fn edit_columns(&self, picker: Picker) -> Option<Vec<Column>> {
        self.columns.take().expect("Unexpected column dialog")(picker)
    }

    fn transfer_selection(&self) -> Vec<usize> {
        self.group.borrow().clone()
    }
    fn add_signer(&self, key: create::Key) {
        self.added_signer.replace(Some(key));
    }
    fn preview(&self, session: Arc<preview::Session>) {
        self.preview_title.replace(session.title().into());
    }
    fn draw(&self, _: &Screen) {
        self.draws.set(self.draws.get() + 1);
    }
    fn transfers_paused(&self, paused: bool) {
        self.transfers_paused.set(paused);
    }
    fn shields(&self, shields: &Shields) {
        self.shields.replace(shields.clone());
    }
    fn alert(&self, title: &str, text: &str) {
        println!("alert: {title}: {text}");
        self.alerts.set(self.alerts.get() + 1);
    }
    fn status(&self, _: &str, _: NetworkStatus) {}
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
        self.quits.set(self.quits.get() + 1);
    }
    fn form(&self, title: &str, hint: &str, fields: &[Field], ok: &str) -> Option<Vec<String>> {
        if title == "BitTorrent peer discovery" {
            assert!(matches!(
                fields,
                [
                    Field::Check("Enable DHT to find more peers", true),
                    Field::Check("Enable Peer Exchange (PeX)", true),
                    Field::Check("Enable Local Peer Discovery", true),
                    Field::Check("Enable anonymous mode", false),
                ]
            ));
        }
        if matches!(title, "Delete transfer" | "Delete transfers") && !fields.is_empty() {
            assert!(matches!(fields, [Field::Check(_, false)]));
            assert_eq!(ok, "Delete");
        }
        if title == "Torrent Queueing" {
            assert!(matches!(fields[2], Field::Row("Maximum active downloads", ..)));
        }
        if title == Action::AdvancedSearch.label() {
            assert!(matches!(fields, [Field::Text("Keywords", _), Field::Table(Table::Filters, ..)]));
        }
        if title == "About Nova" {
            let [Field::Read(license), Field::Path("Data directory", path)] = fields else {
                panic!("Expected license and directory")
            };
            self.record.replace(format!("{hint}\n{license}\n{path}\n{ok}"));
        }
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
        self.save_as.take().or_else(|| self.picked.borrow().first().cloned())
    }
    fn detail(&self, _: Option<&Shared>) {
        self.details.set(self.details.get() + 1);
    }
    fn detail_changed(&self) {}
    fn download_changed(&self) {}
    fn try_copy(&self, text: &str) -> bool {
        *self.copied.borrow_mut() = text.into();
        true
    }
}

/// Waits until nothing uses the profile any more, as a test removes its folder next. SQLite can crash if the file of
/// a database is deleted and made again while another thread has it open.
#[derive(Default)]
pub(super) struct Threads(std::sync::Weak<Nova>);

impl Drop for Threads {
    fn drop(&mut self) {
        let end = Instant::now() + Duration::from_secs(10);
        while self.0.strong_count() > 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(self.0.strong_count() == 0 || std::thread::panicking(), "a thread goes on after the test");
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.cancel(self.downloads.keys().copied().collect());
    }
}

fn setup(dir: &std::path::Path) -> (Controller, mpsc::Receiver<Event>, mpsc::Receiver<Read>) {
    let node = Arc::new(Nova::open(dir).unwrap());
    let (tx, events) = mpsc::channel();
    let bus = Bus(Arc::new(move |event| {
        let _ = tx.send(event);
    }));
    let (reads, queue) = mpsc::channel();
    let threads = Threads(Arc::downgrade(&node));
    let controller = Controller {
        watcher: watch::start(node.directory().into(), bus.clone()),
        changed: None,
        navigation: navigation::Navigation::new(node.clone(), bus.clone()),
        node,
        bus,
        reads,
        peer_reads: mpsc::channel().0,
        generation: 0,
        reading: false,
        order_dirty: false,
        latest: Arc::default(),
        selected: None,
        waiting: false,
        target: Location::default(),
        current: None,
        detail: None,
        folders: VecDeque::new(),
        next_detail: 0,
        reading_activity: None,
        peer_scope: None,
        relationships: mpsc::channel().0,
        next_job: 0,
        active: BTreeMap::new(),
        downloads: BTreeMap::new(),
        queue: Default::default(),
        moves: Default::default(),
        status: String::new(),
        offline: None,
        configuring: None,
        typing: false,
        submitted: None,
        link: None,
        sought: None,
        shields: Shields::new(),
        shield_reads: 0,
        passes: BTreeMap::new(),
        ended: 0,
        threads,
    };
    (controller, events, queue)
}

/// Handle what happens until nothing is on its way to another folder.
fn settle(c: &mut Controller, events: &mpsc::Receiver<Event>, ui: &TestUi) {
    while c.is_moving() || c.downloads.values().any(|job| job.change.is_some()) {
        c.handle(events.recv_timeout(Duration::from_secs(10)).unwrap(), ui);
    }
}

fn form(values: &[&str]) -> Option<Vec<String>> {
    Some(values.iter().map(|s| s.to_string()).collect())
}

/// The current values of a section, as the window would read them.
fn values(pages: &dyn Pages, section: usize) -> Vec<String> {
    let value = |field: &Field| match field {
        Field::Row(_, v, _) | Field::Text(_, v) | Field::Limit(_, v, _) => v.to_string(),
        Field::Check(_, on) | Field::Toggle(_, on) => on.to_string(),
        Field::Checks(_, _, checks) => checks.iter().map(|on| if *on { '1' } else { '0' }).collect(),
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
    let known = pages.fields(section).iter().any(|f| {
        matches!(f, Field::Buttons(names) if names.contains(&button))
            || (matches!(f, Field::Copyable(..)) && button == Field::COPY)
    });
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
    let (generation, loc, cache, _, _) = queue.try_iter().last().unwrap();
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
        assert_eq!(c.current.as_ref().unwrap().rows[0].saved.as_ref(), Some(&saved));
        assert!(!c.current.as_ref().unwrap().rows[0].actions.contains(&Action::Download));
        std::fs::remove_file(saved).unwrap();
        let page = c.current.as_ref().unwrap().location.clone();
        c.present(&ui, Box::new(Screen::load(&c.node, page, None).unwrap()));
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
    assert!(row.actions.contains(&Action::Reveal));
    c.present(&ui, Box::new(index));
    let row = &c.current.as_ref().unwrap().rows[0];
    assert_eq!(row.job, Some(job));
    assert!(row.actions.contains(&Action::Remove));
    assert!(row.actions.contains(&Action::Cancel));
    while !c.downloads.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
    }
    let row = &c.current.as_ref().unwrap().rows[0];
    assert_eq!(row.download_state(), Some(DownloadState::Complete));
    assert_eq!(row.saved, Some(folder.join("example.txt")));
    assert!(!row.actions.contains(&Action::Download));
    assert!(row.actions.contains(&Action::Reveal));
    assert!(!row.actions.contains(&Action::Cancel));
    for present in [true, false] {
        if !present {
            std::fs::remove_file(folder.join("example.txt")).unwrap();
        }
        let all = Screen::load(&c.node, Location::default(), None).unwrap();
        assert_eq!(all.rows[0].actions.contains(&Action::Download), !present);
    }
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn header_sort_updates_live_transfers_and_actions_follow_the_selected_job() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _events, _reads) = setup(dir.path());
    let ui = TestUi::default();
    let page =
        Location { page: Page::Transfers, sort: Some(Sort { column: 5, descending: true }), ..Default::default() };
    let work = |rate| Active { via: "Nova".into(), rate, speed: size(rate), ..Default::default() };
    c.active.insert(1, work(9999));
    c.active.insert(2, work(4096));
    let screen = Screen::load(&c.node, page, None).unwrap();
    c.present(&ui, Box::new(screen));
    let original = c.current.as_ref().unwrap().rows.clone();
    assert_eq!(original[0].job, Some(1));
    c.handle(Event::Progress(2, Arc::new(Mutex::new(Some(work(20000))))), &ui);
    c.handle(Event::Tick, &ui);
    let reordered = &c.current.as_ref().unwrap().rows;
    assert_eq!(reordered[0].job, Some(2));
    assert_eq!(crate::graph::selection(&original, Some(0), reordered), Some(1));
    assert_eq!(c.active.keys().copied().collect::<Vec<_>>(), [1, 2]);
}

#[test]
fn transfer_menu_moves_the_selected_output_and_delete_defaults_to_keeping_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut c, events, _reads) = setup(&tmp.path().join("profile"));
    let ui = TestUi::default();
    let index = c.node.create_index("Samples").unwrap();
    let source = tmp.path().join("sample.txt");
    std::fs::write(&source, "hello").unwrap();
    c.node.add_files(&index.id, std::slice::from_ref(&source), &Default::default()).unwrap();
    let hit = c.node.file(&index.id, 1).unwrap();
    let old = tmp.path().join("downloads");
    let new = tmp.path().join("elsewhere");
    std::fs::create_dir(&new).unwrap();
    let saved = |c: &Controller| c.node.download_paths(std::slice::from_ref(&hit)).unwrap().pop().unwrap();
    let show = |c: &mut Controller| {
        let page = Location { page: Page::Transfers, ..Default::default() };
        let screen = Screen::load(&c.node, page, None).unwrap();
        c.present(&ui, Box::new(screen));
    };
    let first = c.node.download(&hit, &[], Some(&old), |_| {}).unwrap().remove(0);
    let second = c.node.download(&hit, &[], Some(&old), |_| {}).unwrap().remove(0);
    show(&mut c);
    let row = &c.current.as_ref().unwrap().rows[0];
    assert!(row.actions.contains(&Action::SetLocation) && row.actions.contains(&Action::DeleteTransfer));
    assert_eq!(default_action(false, &row.actions), Some(Action::Reveal));
    c.handle(Event::Run(Action::SetLocation, Some(0)), &ui);
    assert_eq!(saved(&c), Some(second.clone()), "picker cancelled");
    ui.picked.replace(vec![new.clone()]);
    c.handle(Event::Run(Action::SetLocation, Some(0)), &ui);
    settle(&mut c, &events, &ui);
    let moved = new.join(second.file_name().unwrap());
    assert_eq!(saved(&c), Some(moved.clone()));
    assert!(first.is_file() && !second.exists() && moved.is_file());
    show(&mut c);
    assert_eq!(c.current.as_ref().unwrap().rows[0].saved.as_ref(), Some(&moved));
    ui.answers.borrow_mut().extend([None, form(&["false"]), form(&["true"])]);
    c.handle(Event::Run(Action::DeleteTransfer, Some(0)), &ui);
    assert_eq!(c.node.history().unwrap().len(), 2);
    c.handle(Event::Run(Action::DeleteTransfer, Some(0)), &ui);
    assert!(moved.exists());
    assert_eq!(saved(&c), Some(moved.clone()));
    show(&mut c);
    assert_eq!(c.current.as_ref().unwrap().rows.len(), 1);
    c.handle(Event::Run(Action::Remove, Some(0)), &ui);
    assert!(!first.exists() && moved.exists() && source.exists());
    assert!(c.node.history().unwrap().is_empty());
    assert_eq!(saved(&c), Some(moved));
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn transfer_menu_moves_and_deletes_only_the_selected_finished_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut c, events, _reads) = setup(&tmp.path().join("profile"));
    let ui = TestUi::default();
    let index = c.node.create_index("Samples").unwrap();
    let new = tmp.path().join("archive");
    std::fs::create_dir(&new).unwrap();
    for (i, name) in ["one", "two", "three"].iter().enumerate() {
        let path = tmp.path().join(name);
        std::fs::write(&path, name).unwrap();
        c.node.add_files(&index.id, &[path], &Default::default()).unwrap();
        let hit = c.node.file(&index.id, (i + 1) as _).unwrap();
        c.node.download(&hit, &[], Some(&tmp.path().join("downloads")), |_| {}).unwrap();
    }
    let show = |c: &mut Controller| {
        let page = Location { page: Page::Transfers, ..Default::default() };
        c.present(&ui, Box::new(Screen::load(&c.node, page, None).unwrap()));
    };
    show(&mut c);
    let paths = [0, 1, 2].map(|i: usize| c.current.as_ref().unwrap().rows[i].saved.clone().unwrap());
    ui.group.replace(vec![0, 2]);
    ui.picked.replace(vec![new.clone()]);
    c.handle(Event::Run(Action::SetLocation, Some(2)), &ui);
    let status = |c: &Controller| [0, 1, 2].map(|i: usize| c.current.as_ref().unwrap().rows[i].cells[1].clone());
    assert_eq!(status(&c), ["Moving", "Complete", "Waiting"], "one after the other, each at its place");
    settle(&mut c, &events, &ui);
    assert_eq!(c.status, "Moved 2 of 2 transfers");
    assert_eq!(status(&c), ["Complete"; 3]);
    let moved = [0, 2].map(|i| new.join(paths[i].file_name().unwrap()));
    assert!(moved.iter().all(|path| path.is_file()));
    assert!(paths[1].is_file() && !paths[0].exists() && !paths[2].exists());
    show(&mut c);
    ui.answers.borrow_mut().extend([None, form(&["true"])]);
    c.handle(Event::Run(Action::Remove, Some(0)), &ui);
    assert_eq!(c.node.history().unwrap().len(), 3);
    c.handle(Event::Run(Action::DeleteTransfer, Some(2)), &ui);
    assert_eq!(c.node.history().unwrap().len(), 1);
    assert!(paths[1].is_file() && moved.iter().all(|path| !path.exists()));
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn a_moving_download_shows_its_progress_in_every_list_and_can_be_cancelled() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut c, events, _reads) = setup(&tmp.path().join("profile"));
    let ui = TestUi::default();
    let index = c.node.create_index("Samples").unwrap();
    let new = tmp.path().join("archive");
    std::fs::create_dir(&new).unwrap();
    for (i, name) in ["one", "two"].iter().enumerate() {
        let path = tmp.path().join(name);
        std::fs::write(&path, name).unwrap();
        c.node.add_files(&index.id, &[path], &Default::default()).unwrap();
        let hit = c.node.file(&index.id, (i + 1) as _).unwrap();
        c.node.download(&hit, &[], Some(&tmp.path().join("downloads")), |_| {}).unwrap();
    }
    let show = |c: &mut Controller, page| {
        c.present(&ui, Box::new(Screen::load(&c.node, Location { page, ..Default::default() }, None).unwrap()));
    };
    show(&mut c, Page::Transfers);
    let key = c.current.as_ref().unwrap().rows[1].key();
    let old = c.current.as_ref().unwrap().rows[1].saved.clone().unwrap();
    ui.picked.replace(vec![new.clone()]);
    // Hold the worker back, as a large file on a slow drive would.
    let busy = c.moves.hold();
    c.handle(Event::Run(Action::SetLocation, Some(1)), &ui);
    let id = c.next_job;
    let work = Active {
        name: "one".into(),
        status: MOVING.into(),
        via: MOVING.into(),
        speed: "5.0 MiB/s".into(),
        percent: Some(Percent::of(342, 1000)),
        ..Default::default()
    };
    c.handle(Event::Progress(id, Arc::new(Mutex::new(Some(work)))), &ui);
    for page in [Page::Transfers, Page::Library] {
        let transfers = page == Page::Transfers;
        show(&mut c, page);
        let rows = &c.current.as_ref().unwrap().rows;
        let at = rows.iter().position(|row| row.job == Some(id)).unwrap();
        let row = &rows[at];
        assert_eq!((row.cells[0].as_str(), row.cells[PROGRESS].as_str()), ("one", "34.2%"));
        let bar = row.progress_bar().unwrap();
        assert_eq!((bar.percent.tenths(), bar.state), (342, Some(DownloadState::Moving)));
        assert_eq!(row.facts[0], ["Status", "Moving"]);
        assert!(row.facts.contains(&["Moving to".into(), new.display().to_string()]));
        assert!(row.actions.contains(&Action::CancelMove));
        assert!(!row.actions.iter().any(|a| matches!(
            a,
            Action::Cancel | Action::Pause | Action::Download | Action::SetLocation | Action::DeleteTransfer
        )));
        if transfers {
            assert_eq!((at, row.key(), row.cells[1].as_str()), (1, key.clone(), "Moving"));
            assert_eq!(rows.position(&key), Some(1), "the selection stays on it");
            assert_eq!(rows[0].cells[PROGRESS], "100.0%");
        }
    }
    show(&mut c, Page::Transfers);
    c.handle(Event::Run(Action::CancelMove, Some(1)), &ui);
    assert_eq!(c.current.as_ref().unwrap().rows[1].cells[1], "Cancelling…");
    drop(busy);
    settle(&mut c, &events, &ui);
    assert_eq!(c.status, "Move cancelled");
    assert!(old.is_file() && std::fs::read_dir(&new).unwrap().next().is_none());
    show(&mut c, Page::Transfers);
    let row = &c.current.as_ref().unwrap().rows[1];
    assert_eq!((row.cells[1].as_str(), row.job, row.saved.as_ref()), ("Complete", None, Some(&old)));

    // The menu of a selection cancels all of its moves.
    ui.group.replace(vec![0, 1]);
    let busy = c.moves.hold();
    c.handle(Event::Run(Action::SetLocation, Some(1)), &ui);
    assert!(c.is_moving());
    c.handle(Event::Run(Action::CancelMove, Some(1)), &ui);
    drop(busy);
    settle(&mut c, &events, &ui);
    assert_eq!((c.status.as_str(), c.is_moving()), ("Move cancelled", false));
    assert!(old.is_file() && std::fs::read_dir(&new).unwrap().next().is_none());

    // Quitting stops what is on its way and what waits.
    let busy = c.moves.hold();
    c.handle(Event::Run(Action::SetLocation, Some(1)), &ui);
    drop(busy);
    ui.answers.borrow_mut().push_back(form(&[]));
    c.handle(Event::Quit, &ui);
    assert_eq!(ui.quits.get(), 1);
    assert!(old.is_file() && !new.join("one").exists(), "its turn had not come");
    assert!(new.join("two").is_file() != old.with_file_name("two").is_file(), "all or nothing");
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn changing_the_preservation_location_shows_how_much_has_moved() {
    let tmp = tempfile::tempdir().unwrap();
    let owner = Nova::open(tmp.path().join("owner")).unwrap();
    owner.generate_key("K", None).unwrap();
    let index = owner.create_index("Archive").unwrap();
    for i in 0..40 {
        let path = tmp.path().join(format!("{i}.dat"));
        std::fs::write(&path, format!("{i} ").repeat(9000)).unwrap();
        owner.add_files(&index.id, &[path], &Default::default()).unwrap();
    }
    let version = owner.publish(&index.id, "K", None).unwrap();
    let server = owner.serve_direct().unwrap();
    let mut volunteer = Nova::open(tmp.path().join("profile")).unwrap();
    volunteer.set_peers(vec![([127, 0, 0, 1], server.port).into()]);
    volunteer.fetch_light(&version.id, Some(&version.signer)).unwrap();
    volunteer.replicate(&version.index_id, Default::default()).unwrap();
    drop(volunteer);
    let (mut c, events, _reads) = setup(&tmp.path().join("profile"));
    let ui = TestUi::default();
    let before = c.node.preservation_usage().unwrap().remove(0);
    assert!(before.used.unwrap() > 0);
    c.present(
        &ui,
        Box::new(Screen::load(&c.node, Location { page: Page::Transfers, ..Default::default() }, None).unwrap()),
    );
    let to = tmp.path().join("drive");
    let path = to.to_str().unwrap().to_owned();
    visit(&ui, move |ui, s| {
        press(ui, s, 2, "0", "Edit…", &[&[&path, ""]]);
        true
    });
    c.handle(Event::Run(Action::Settings, None), &ui);
    let mut seen = vec![];
    while !c.active.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(10)).unwrap(), &ui);
        let Some((&id, active)) = c.active.iter().find(|(_, a)| a.moving.is_some()) else { continue };
        assert!(c.configuring.is_none(), "Settings can be opened again");
        let row = active.row(id, false);
        assert_eq!([0, 1, 3].map(|i: usize| row.cells[i].as_str()), ["Preserved data", "Moving", "Preservation"]);
        assert_eq!(row.progress_bar().unwrap().state, Some(DownloadState::Moving));
        assert_eq!(row.actions, [Action::CancelMove]);
        assert_eq!(active.total, before.used, "all of it moves");
        seen.push(active.percent.unwrap());
        let page = Location { page: Page::Transfers, ..Default::default() };
        let mut screen = Screen::load(&c.node, page, None).unwrap();
        c.arrange(&mut screen);
        assert!(screen.rows.iter().any(|r| r.job == Some(id)));
        assert_eq!(screen.columns.len(), 7);
    }
    assert!(!seen.is_empty() && seen.is_sorted());
    assert_eq!(c.status, "Settings saved");
    let after = c.node.preservation_usage().unwrap().remove(0);
    assert_eq!((after.location.path, after.used), (to, before.used));
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn transfer_menu_pauses_prioritizes_resumes_and_cancels_a_subset() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut c, events, _reads) = setup(&tmp.path().join("profile"));
    let ui = TestUi::default();
    let index = c.node.create_index("Samples").unwrap();
    c.queue.pause_all(true);
    for (i, name) in ["one", "two", "three"].iter().enumerate() {
        let path = tmp.path().join(name);
        std::fs::write(&path, name).unwrap();
        c.node.add_files(&index.id, &[path], &Default::default()).unwrap();
        let hit = c.node.file(&index.id, (i + 1) as _).unwrap();
        c.download(&ui, hit, vec![], Some(tmp.path().join("downloads")));
    }
    let page = Location { page: Page::Transfers, ..Default::default() };
    c.present(&ui, Box::new(Screen::load(&c.node, page, None).unwrap()));
    let jobs = [0, 1, 2].map(|i: usize| c.current.as_ref().unwrap().rows[i].job.unwrap());
    ui.group.replace(vec![0, 2]);
    c.handle(Event::Run(Action::Priority(Priority::High), Some(2)), &ui);
    c.handle(Event::Run(Action::Pause, Some(0)), &ui);
    for (i, id) in jobs.into_iter().enumerate() {
        let settings = c.queue.status(id, None).settings;
        assert_eq!(settings.paused, i != 1);
        assert_eq!(settings.priority == Priority::High, i != 1);
    }
    c.handle(Event::Run(Action::Resume, Some(2)), &ui);
    assert!(jobs.into_iter().all(|id| !c.queue.status(id, None).settings.paused));
    c.handle(Event::Run(Action::Cancel, Some(0)), &ui);
    for (i, id) in jobs.into_iter().enumerate() {
        assert_eq!(c.downloads[&id].cancel.is_cancelled(), i != 1);
    }
    c.cancel(vec![jobs[1]]);
    while !c.downloads.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(10)).unwrap(), &ui);
    }
    assert!(c.node.queued().unwrap().is_empty());
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn transfer_menu_moves_a_paused_download_and_removes_queued_work() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut c, events, _reads) = setup(&tmp.path().join("profile"));
    let ui = TestUi::default();
    let index = c.node.create_index("Samples").unwrap();
    let source = tmp.path().join("sample.txt");
    std::fs::write(&source, "hello").unwrap();
    c.node.add_files(&index.id, &[source], &Default::default()).unwrap();
    let hit = c.node.file(&index.id, 1).unwrap();
    let old = tmp.path().join("downloads");
    let new = tmp.path().join("elsewhere");
    std::fs::create_dir(&new).unwrap();
    let show = |c: &mut Controller| {
        let page = Location { page: Page::Transfers, ..Default::default() };
        let screen = Screen::load(&c.node, page, None).unwrap();
        c.present(&ui, Box::new(screen));
    };
    let finish = |c: &mut Controller, id| {
        while c.downloads.contains_key(&id) {
            c.handle(events.recv_timeout(Duration::from_secs(10)).unwrap(), &ui);
        }
    };
    c.queue.pause_all(true);
    c.download(&ui, hit.clone(), vec![], Some(old.clone()));
    show(&mut c);
    let job = c.next_job;
    let id = c.downloads[&job].queued;
    c.handle(Event::Run(Action::Priority(Priority::High), Some(0)), &ui);
    c.handle(Event::Run(Action::Pause, Some(0)), &ui);
    ui.picked.replace(vec![new.clone()]);
    c.handle(Event::Run(Action::SetLocation, Some(0)), &ui);
    finish(&mut c, job);
    let job = c.next_job;
    assert_eq!(id, c.downloads[&job].queued);
    let item = c.node.queued().unwrap().pop().unwrap();
    assert_eq!(item.folder, Some(new.clone()));
    let settings = c.queue.status(job, None).settings;
    assert!(settings.paused && settings.priority == Priority::High);
    c.queue.pause_all(false);
    show(&mut c);
    c.handle(Event::Run(Action::Resume, Some(0)), &ui);
    finish(&mut c, job);
    assert_eq!(std::fs::read(new.join("sample.txt")).unwrap(), b"hello");
    assert!(!old.exists());
    c.queue.pause_all(true);
    c.download(&ui, hit, vec![], Some(old.clone()));
    show(&mut c);
    let job = c.next_job;
    ui.answers.borrow_mut().push_back(form(&["true"]));
    c.handle(Event::Run(Action::DeleteTransfer, Some(0)), &ui);
    finish(&mut c, job);
    assert!(c.node.queued().unwrap().is_empty() && c.downloads.is_empty());
    assert_eq!(c.node.history().unwrap().len(), 1);
    assert!(new.join("sample.txt").exists() && !old.exists());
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
                queued: 0,
                change: None,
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
    let (generation, loc, cache, _, _) = queue.try_recv().unwrap();
    let transfers = Screen::load(&c.node, loc, cache).unwrap();
    c.handle(Event::Loaded(generation, Ok(Box::new(transfers))), &ui);
    assert_eq!(ui.draws.get(), 2);

    c.handle(Event::Go(Page::Library), &ui);
    assert_eq!(c.current.as_ref().unwrap().location.page, Page::Library);
    assert_eq!(ui.draws.get(), 3);
    c.handle(Event::Loaded(generation, Err("old response".into())), &ui);
    assert_eq!(ui.alerts.get(), 0);
    c.handle(Event::Go(Page::Peers), &ui);
    let peers = c.current.as_ref().unwrap();
    assert_eq!(peers.location.page, Page::Peers);
    assert!(peers.rows.is_empty());
    assert!(!peers.show_empty_state());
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

#[test]
fn header_sort_cycles_across_all_matches_and_restores_the_search() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _events, reads) = setup(&dir.path().join("node"));
    let ui = TestUi::default();
    let id = many(&c.node, dir.path(), crate::rows::WHOLE + 10);
    let query = "size>=1 sort:size-desc";
    let page = Location { page: Page::Index(id), query: query.into(), ..Default::default() };
    let screen = Screen::load_whole(&c.node, page, None, 0, &|| false, &Default::default()).unwrap().unwrap();
    let first = screen.rows[0].key();
    assert_eq!(screen.rows[0].cell(0), "01000.txt");
    c.present(&ui, Box::new(screen));
    let answer = |c: &mut Controller| {
        let (generation, location, cache, _, live) = reads.try_iter().last().unwrap();
        assert_eq!(location.query, query);
        let screen = Screen::load_whole(&c.node, location, cache, 0, &|| false, &live).unwrap().unwrap();
        assert!(screen.rows.is_long());
        assert_eq!(screen.rows.len(), crate::rows::WHOLE + 10);
        c.handle(Event::Loaded(generation, Ok(Box::new(screen))), &ui);
    };
    c.handle(Event::Sort(5), &ui);
    c.handle(Event::Sort(usize::MAX), &ui);
    assert!(reads.try_recv().is_err());
    c.handle(Event::Sort(0), &ui);
    answer(&mut c);
    let rows = &c.current.as_ref().unwrap().rows;
    assert_eq!(rows[0].cell(0), "00000.txt");
    assert_eq!(rows.position(&first), Some(1000));
    assert_eq!(c.target.heading(0, "Name"), "Name ▲");
    c.handle(Event::Sort(0), &ui);
    answer(&mut c);
    assert_eq!(c.current.as_ref().unwrap().rows[0].cell(0), "01009.txt");
    assert_eq!(c.target.heading(0, "Name"), "Name ▼");
    c.handle(Event::Sort(0), &ui);
    answer(&mut c);
    assert_eq!(c.target.sort, None);
    assert_eq!(c.target.heading(0, "Name"), "Name");
    assert_eq!(c.current.as_ref().unwrap().rows[0].key(), first);

    // Presses overtake an earlier read. Only the last order should take effect.
    c.handle(Event::Sort(1), &ui);
    let stale = c.generation;
    c.handle(Event::Sort(2), &ui);
    c.handle(Event::Sort(2), &ui);
    c.handle(Event::Loaded(stale, Err("outdated".into())), &ui);
    answer(&mut c);
    assert_eq!(c.target.sort, Some(Sort { column: 2, descending: true }));
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn all_files_header_sort_uses_raw_sizes_index_names_and_saved_progress() {
    let dir = tempfile::tempdir().unwrap();
    let (c, _events, _reads) = setup(&dir.path().join("node"));
    for (name, file, bytes) in [("zoo", "Ant.txt", 1025), ("Birds", "Swan.txt", 1024), ("cats", "Lion.txt", 192)] {
        let index = c.node.create_index(name).unwrap();
        let path = dir.path().join(file);
        std::fs::write(&path, vec![0; bytes]).unwrap();
        c.node.add_files(&index.id, &[path], &Default::default()).unwrap();
        if name == "Birds" {
            c.node.download(&c.node.file(&index.id, 1).unwrap(), &[], Some(&dir.path().join("out")), |_| {}).unwrap();
        }
    }
    let sorted = |column, descending| {
        let loc = Location { sort: Some(Sort { column, descending }), ..Default::default() };
        let screen = Screen::load(&c.node, loc, None).unwrap();
        screen.rows.iter().map(|r| r.cells[0].clone()).collect::<Vec<_>>()
    };
    assert_eq!(sorted(1, false), ["Swan.txt", "Lion.txt", "Ant.txt"]);
    assert_eq!(sorted(1, true), ["Ant.txt", "Lion.txt", "Swan.txt"]);
    assert_eq!(sorted(2, false), ["Lion.txt", "Swan.txt", "Ant.txt"]);
    assert_eq!(sorted(3, true), ["Ant.txt", "Lion.txt", "Swan.txt"]);
    assert_eq!(sorted(PROGRESS, true), ["Swan.txt", "Ant.txt", "Lion.txt"]);
    assert_eq!(sorted(PROGRESS, false), ["Ant.txt", "Lion.txt", "Swan.txt"]);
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
        let (generation, location, cache, want, live) = queue.try_iter().last().unwrap();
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
            let list = Screen::list(&c.node, &location, &cache.unwrap(), at, &|| false, &live).unwrap().unwrap();
            c.handle(Event::Whole(generation, Ok(list)), &ui);
        } else {
            let screen = Screen::load_whole(&c.node, location, cache, at, &|| false, &live).unwrap().unwrap();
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
    assert!(screen.rows.is_long() && screen.rows.iter().count() < 700, "only a part is held");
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
        let Field::Limit(_, _, limit) = s.fields(2)[2] else { panic!() };
        let bar = limit.allocation.as_ref().unwrap();
        assert_eq!(bar.locations, Some(10_000_000_000 + (2 << 40)));
        assert!(bar.summary(Some(1000000000)).contains("1.0 GB remaining"));
        assert!(matches!(s.fields(2)[3], Field::List("Storage by index", _, _, _)));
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
        assert_eq!(&s.names()[4..6], ["Bridges", "Peers"]);
        assert!(!s.names().contains(&"Peer discovery"));
        assert_eq!(&s.names()[9..], ["Seeding Limits", "BitTorrent"]);
        assert!(matches!(s.fields(0)[4], Field::Check("Estimate active peers", true)));
        assert!(matches!(s.fields(5)[3], Field::Check("Private peers only", false)));
        assert_eq!(&values(s, 5)[5..], ["false", "false", "4", "128"]);
        change(s, 5, 5, "true");
        change(s, 5, 6, "true");
        for (index, bad, good) in [(7, "0", "2"), (8, "4097", "256")] {
            change(s, 5, index, bad);
            assert_eq!(s.check(ui), Err(5));
            change(s, 5, index, good);
        }
        let fields = s.fields(4);
        let [Field::Checks("External bridges", grid, checks)] = fields.as_slice() else { panic!("bridges") };
        let torrent = s.names().iter().position(|&name| name == "BitTorrent").unwrap();
        let settings = s.fields(torrent);
        let Field::Row("BitTorrent port", port, _) = &settings[1] else { panic!("BitTorrent port") };
        assert!((20_000..32_000).contains(&port.parse::<u16>().unwrap()));
        assert_eq!(grid.columns[1].0, "Description");
        assert_eq!(grid.rows.len(), 8);
        assert_eq!(grid.rows[0][0], "BitTorrent bridge");
        assert_eq!(grid.rows.last().unwrap()[0], "Gnutella2");
        assert!(grid.rows.iter().all(|r| !r[1].is_empty()));
        assert_eq!(*checks, [true, false, false, false, false, false, false, false]);
        let connection = s.names().iter().position(|&name| name == "Connection").unwrap();
        let upnp = "Use UPnP port forwarding from my router";
        let at =
            s.fields(connection).iter().position(|f| matches!(f, Field::Check(label, true) if *label == upnp)).unwrap();
        assert!(!settings.iter().any(|f| matches!(f, Field::Check(label, _) if *label == upnp)));
        assert!(grid.check_height.unwrap() >= 280);
        ui.answers.borrow_mut().push_back(form(&["false", "false", "false", "true"]));
        s.press(ui, torrent, "Peer discovery…");
        s.press(ui, torrent, "Random");
        assert!(nova_core::TORRENT_PORTS.contains(&values(s, torrent)[1].parse::<u16>().unwrap()));
        for bad in ["80", "65535", "x"] {
            change(s, torrent, 1, bad);
            // A validation error should return to BitTorrent even when saving from Bridges.
            s.keep(4, values(s, 4));
            assert_eq!(s.check(ui), Err(torrent));
        }
        change(s, torrent, 1, "4321");
        change(s, 4, 0, "10000001");
        change(s, 0, 4, "false");
        change(s, connection, at, "false");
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
        visit(ui, |ui, detail| {
            assert_eq!(detail.title(), "Key details");
            assert!(!detail.saves() && detail.names().len() == 1);
            let fields = detail.fields(0);
            assert!(!fields.iter().any(|f| matches!(f, Field::Choice(..))));
            assert!(!fields.iter().any(|f| matches!(f, Field::Buttons(names) if names.contains(&"Copy secret key"))));
            let Field::Facts(facts) = fields[0] else { panic!() };
            assert_eq!(facts[0], ["Name", "main"]);
            assert_eq!(facts[2], ["Algorithm", "Ed25519"]);
            let Field::Copyable("Key ID", id, false) = fields[1] else { panic!() };
            let Field::Copyable("Public key", public, false) = fields[2] else { panic!() };
            assert_eq!(id, format!("signing:{public}"));
            let id = id.to_owned();
            assert!(matches!(fields.last(), Some(Field::Path("Indexes", "None on this device"))));
            change(detail, 0, 1, Field::COPY);
            detail.press(ui, 0, Field::COPY);
            assert_eq!(*ui.copied.borrow(), id);
            assert!(matches!(detail.fields(0)[1], Field::Copyable("Key ID", _, true)));
            change(detail, 0, 2, Field::COPY);
            detail.press(ui, 0, Field::COPY);
            assert!(matches!(detail.fields(0)[2], Field::Copyable("Public key", _, true)));
            assert!(!detail.done());
            false
        });
        press(ui, s, 6, "0", "Details…", &[]);
        true
    });
    run(&mut c);
    assert_eq!((ui.alerts.take(), c.node.torrent_port().unwrap()), (7, 4321));
    let limits = nova_core::Bandwidth { download: Some(5_000_000), upload: Some(750_000) };
    assert_eq!(c.node.bandwidth().unwrap(), limits);
    assert_eq!(c.node.replication_status().unwrap().limit, Some(25_000_000_000));
    assert!(c.node.peer_identity().unwrap().new_id_on_start);
    let torrent = c.node.torrent_settings().unwrap();
    assert_eq!((torrent.dht, torrent.pex, torrent.local_discovery, torrent.anonymous), (false, false, false, true));
    assert_eq!(*ui.copied.borrow(), c.node.keys().unwrap()[0].public_key);
    let bridge = |c: &Controller| {
        let e = c.node.extensions().unwrap().remove(0);
        (e.enabled, e.options[0].value)
    };
    assert_eq!(bridge(&c), (true, false));
    assert!(!c.node.connection_settings().unwrap().upnp);
    assert!(!c.node.peer_estimation_enabled().unwrap());
    assert!(c.node.extensions().unwrap().last().unwrap().enabled);

    for private in [true, false] {
        visit(&ui, move |ui, s| {
            assert_eq!(values(s, 3), ["5 MB/s", "750 KB/s"]);
            assert_eq!(values(s, 4), ["10000001"], "private mode preserves the saved bridge selections");
            assert_eq!(values(s, 0)[4], "false");
            assert_eq!(values(s, 5)[2], "true");
            assert_eq!(values(s, 5)[3], (!private).to_string());
            assert_eq!(&values(s, 5)[5..], ["true", "true", "2", "256"]);
            if !private {
                change(s, 4, 0, "11000001");
                assert_eq!(s.check(ui), Err(5));
                assert_eq!(ui.alerts.take(), 1);
                change(s, 4, 0, "10000001");
            }
            change(s, 5, 3, &private.to_string());
            true
        });
        run(&mut c);
        assert_eq!(c.node.private_peers_only().unwrap(), private);
        let saved = c.node.torrent_settings().unwrap();
        assert_eq!((saved.dht, saved.pex, saved.local_discovery, saved.anonymous), (false, false, false, true));
        assert_eq!(bridge(&c), (!private, false));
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
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn folder_files_only_appear_in_the_details_pane() {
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
    let flat = ["single.txt", "Album"];
    assert_eq!(names(&c), flat);
    assert_eq!(c.current.as_ref().unwrap().columns[2].title, "Downloaded");
    assert_eq!(c.current.as_ref().unwrap().rows[0].cell(2), "3 B / 3 B");
    assert_eq!(c.current.as_ref().unwrap().rows[1].cell(2), "11.7 KiB / 11.7 KiB");
    let row = &c.current.as_ref().unwrap().rows[1];
    assert_eq!((row.kind, row.cells[1].as_str(), row.cells[PROGRESS].as_str()), (Kind::Folder, "Complete", "100.0%"));
    assert_eq!((row.download_state(), &row.saved), (Some(DownloadState::Complete), &Some(out.join("Album"))));
    assert_eq!(row.activation(false), None);
    for row in c.current.as_ref().unwrap().rows.iter() {
        assert!(row.actions.contains(&Action::Reveal));
    }
    let sorted = Location { sort: Some(Sort { column: 2, descending: true }), ..page.clone() };
    let mut sorted = Screen::load(&c.node, sorted, None).unwrap();
    let active =
        Active { name: "middle".into(), amount: 60, total: Some(90), via: "Nova".into(), ..Default::default() };
    sorted.arrange(&c.node, vec![active.row(1, true)]).unwrap();
    assert_eq!(sorted.rows.iter().map(|r| r.cell(0)).collect::<Vec<_>>(), ["Album", "middle", "single.txt"]);
    let old = &c.current.as_ref().unwrap().rows;
    assert_eq!(crate::graph::selection(old, Some(0), &sorted.rows), Some(2));
    assert_eq!(crate::graph::selection(old, Some(1), &sorted.rows), Some(0));
    let drawn = ui.draws.get();
    let screen = load(&c);
    c.present(&ui, screen);
    assert_eq!(names(&c), flat);
    assert_eq!(ui.draws.get(), drawn);

    let check_folder = |c: &mut Controller| {
        while c.detail.as_ref().unwrap().borrow().loading() {
            c.handle(events.recv_timeout(std::time::Duration::from_secs(10)).unwrap(), &ui);
        }
        let detail = c.detail.as_ref().unwrap().borrow();
        assert_eq!(
            detail.tree().unwrap().files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
            ["Disc 1/1.flac", "Disc 1/2.flac", "cover.png"]
        );
    };
    // File and folder transfers both start on Files.
    let tabs = |c: &Controller| c.detail.as_ref().unwrap().borrow().tabs().map(|(tab, _)| tab).collect::<Vec<_>>();
    let tab = |c: &Controller| c.detail.as_ref().unwrap().borrow().tab(Chosen::default());
    c.handle(Event::Select(Some(1)), &ui);
    check_folder(&mut c);
    assert_eq!(names(&c), flat);
    assert_eq!((tabs(&c), tab(&c)), (Tab::ALL.map(|(tab, _)| tab).to_vec(), Tab::Files));
    c.handle(Event::Select(Some(0)), &ui);
    assert_eq!((tabs(&c), tab(&c)), (Tab::ALL.map(|(tab, _)| tab).to_vec(), Tab::Files));
    {
        let detail = c.detail.as_ref().unwrap().borrow();
        let fields = detail.fields(Tab::Details);
        assert!(fields.iter().any(|f| f.name == "Destination" && f.value == out.join("single.txt").to_string_lossy()));
        assert!(fields.iter().any(|f| f.name == "Local index ID" && f.value == index.id));
    }
    c.present(&ui, Box::new(Screen::load(&c.node, Location::default(), None).unwrap()));
    let at = c.current.as_ref().unwrap().rows.iter().position(|r| r.cells[0] == "Album").unwrap();
    c.handle(Event::Select(Some(at)), &ui);
    check_folder(&mut c);
    assert_eq!((tabs(&c).len(), tab(&c)), (5, Tab::Files));
    assert!(c.detail.as_ref().unwrap().borrow().download.as_ref().unwrap().chart.is_some());
    let screen = load(&c);
    c.present(&ui, screen);

    // A running folder still occupies one row even with several active files.
    let group = c.current.as_ref().unwrap().rows[1].folder_id.unwrap();
    let state = |file: &str, done| Active {
        name: file.into(),
        status: "Downloading".into(),
        via: "Nova".into(),
        percent: Some(Percent::whole(50)),
        kind: Kind::Folder,
        folder: Some(nova_core::FolderProgress {
            id: group,
            name: "Album".into(),
            file: file.into(),
            done,
            total: 20_000,
            beside: if done < 15_000 { vec![] } else { vec![("early.flac".into(), 100, 400)] },
        }),
        ..Default::default()
    };
    c.active.insert(7, state("live.flac", 13_000));
    let screen = load(&c);
    c.present(&ui, screen);
    assert_eq!(names(&c), ["Album", "single.txt"]);
    assert_eq!(c.current.as_ref().unwrap().rows[0].cell(2), "12.7 KiB / 19.5 KiB");
    c.handle(Event::Progress(7, Arc::new(Mutex::new(Some(state("live.flac", 14_999))))), &ui);
    assert_eq!(*ui.changed.borrow(), [(0, "75.0%".to_string())]);

    c.handle(Event::Progress(7, Arc::new(Mutex::new(Some(state("live.flac", 15_000))))), &ui);
    let screen = load(&c);
    c.present(&ui, screen);
    assert_eq!(names(&c), ["Album", "single.txt"]);
    ui.changed.take();
    let mut next = state("live.flac", 16_000);
    next.folder.as_mut().unwrap().beside[0].1 = 200;
    c.handle(Event::Progress(7, Arc::new(Mutex::new(Some(next)))), &ui);
    assert_eq!(*ui.changed.borrow(), [(0, "80.0%".to_string())]);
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
    assert_eq!(cell(&c), "0.0%");
    let id = *c.downloads.keys().next().unwrap();
    for _ in 0..2 {
        let active = Active { via: "Nova".into(), percent: Some(Percent::whole(40)), ..Default::default() };
        c.handle(Event::Progress(id, Arc::new(Mutex::new(Some(active)))), &ui);
    }
    assert_eq!((cell(&c).as_str(), ui.changed.borrow().len()), ("40.0%", 1), "an equal value is not repainted");
    let job = c.downloads.get_mut(&id).unwrap();
    job.saved.insert(job.key.clone(), dir.path().join("example.txt"));
    c.redraw_downloads(&ui);
    assert_eq!(cell(&c), "100.0%");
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
    let keys = |peering: Option<&str>, encryption: Option<&str>| {
        let mut draft = create::Draft::default();
        if let Some(id) = peering {
            draft.add(create::Key::Peering { id: id.into(), label: String::new() });
        }
        if let Some(id) = encryption {
            draft.add(create::Key::Encryption { id: id.into(), label: String::new() });
        }
        draft.encode()
    };
    submit(&mut c, Page::Create, &["", &keys(None, None)]);
    submit(&mut c, Page::Create, &["Deals", &keys(Some("peering:00"), None)]);
    submit(&mut c, Page::Follow, &["not an invite", "false"]);
    assert_eq!((ui.alerts.take(), ui.draws.get(), c.active.len()), (2, draws, 0));
    assert!(c.status.starts_with("Could not follow index"));
    let both = keys(Some(""), Some(""));
    let good = ["Deals", both.as_str()];
    submit(&mut c, Page::Create, &good);
    submit(&mut c, Page::Create, &good);
    assert_eq!(c.active.len(), 1, "a second press creates nothing");
    wait(&mut c);
    assert!(matches!(c.target.page, Page::Index(_)) && c.submitted.is_none());
    // A name alone still creates a public draft.
    submit(&mut c, Page::Create, &["Plain", &keys(None, None)]);
    wait(&mut c);
    assert_eq!(ui.alerts.get(), 0);
    let plain = c.node.indexes().unwrap().into_iter().find(|i| i.name == "Plain").unwrap();
    assert!(!plain.peered && !plain.encrypted);
    c.node.delete_index(&plain.id).unwrap();
    let own = c.node.indexes().unwrap();
    assert_eq!((own.len(), own[0].peered, own[0].encrypted), (1, true, true));
    let id = own[0].id.clone();
    let published = c.node.publish(&id, "key", None).unwrap();
    assert_eq!(follow_warning(&c.node.invite(&id, true).unwrap()), "");
    for key in c.node.all_keys().unwrap() {
        assert_eq!(key.index_refs, [("Deals".to_owned(), Some(published.index_id.clone()))]);
    }
    show(&mut c, Page::Index(id.clone()));
    assert!(c.current.as_ref().unwrap().subtitle.contains("Private  ·  Encrypted"));
    c.handle(Event::Run(Action::CopyIndexId, None), &ui);
    assert_eq!(*ui.copied.borrow(), published.index_id);
    for (action, expected) in [
        (Field::COPY, published.index_id.clone().into()),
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
    // A new index can use either or both of the same keys.
    let catalog = c.current.as_ref().unwrap().catalog.clone();
    let [peering, encryption] = [KeyKind::Peering, KeyKind::Encryption].map(|kind| {
        let options = catalog.key_options(kind);
        let names: Vec<_> = options.iter().map(|(_, name)| name.as_str()).collect();
        assert_eq!((names, options[0].0.as_str()), (vec!["Generate new key", "Deals"], ""));
        options[1].0.clone()
    });
    submit(&mut c, Page::Create, &["Both", &keys(Some(&peering), Some(&encryption))]);
    wait(&mut c);
    submit(&mut c, Page::Create, &["One", &keys(None, Some(&encryption))]);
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
    let preserve = |c: &mut Controller| {
        visit(&ui, |ui, s| {
            assert_eq!(
                (s.title(), s.names(), s.ok()),
                ("Help preserve Mine", &["Settings", "Advanced"][..], "Preserve")
            );
            assert!(s.tabs() && s.aside().is_none(), "there is nothing to stop yet");
            assert!(matches!(s.fields(0)[1], Field::Check("Host searchable metadata", true)));
            for wrong in ["much", "1 KB"] {
                change(s, 0, 0, wrong);
                assert_eq!(s.check(ui), Err(0), "{wrong}");
            }
            change(s, 0, 0, "100 MB");
            change(s, 0, 2, "false");
            change(s, 1, 0, "Library");
            assert_eq!(s.check(ui), Err(1), "a group needs more than a name");
            assert_eq!(ui.alerts.replace(0), 3);
            change(s, 1, 0, "");
            true
        });
        c.handle(Event::OnPage(Page::Index(followed.clone()), Action::Preserve), &ui);
        assert!(ui.visits.borrow().is_empty());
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
    let kept = preserve(&mut c);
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
    // Looking at it, or saving what it already is, starts nothing.
    for save in [false, true] {
        visit(&ui, move |_, s| {
            assert_eq!((s.title(), s.names().len(), s.ok()), ("Preserving Mine", 4, "Save"));
            let [Field::Meter("Up to date", "100%", Some(meter)), Field::Facts(facts)] = s.fields(0)[..] else {
                panic!("Expected the status")
            };
            assert_eq!(meter.0.map(|part| part.2), [1, 1, 0]);
            assert_eq!(meter.0[1].0, "Metadata held");
            assert!(facts[0][1].ends_with(" of 100 MB"), "{facts:?}");
            assert_eq!(facts[1], ["Metadata", "1 of 1"]);
            assert_eq!(facts[2], ["File chunks", "1 of 1"]);
            for section in 0..4 {
                s.keep(section, values(s, section));
            }
            save
        });
        c.handle(Event::OnPage(Page::Index(followed.clone()), Action::Preserve), &ui);
        assert!(c.active.is_empty());
    }
    for yes in [false, true] {
        visit(&ui, move |ui, s| {
            ui.answers.borrow_mut().push_back(yes.then(Vec::new));
            let stop = s.aside().unwrap().to_owned();
            s.press(ui, 0, &stop);
            assert_eq!(s.done(), yes, "it asks first");
            false
        });
        c.handle(Event::OnPage(Page::Index(followed.clone()), Action::Preserve), &ui);
        assert_eq!(c.active.is_empty(), !yes);
    }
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
fn file_menu_opens_links_and_downloads_a_current_entry_once() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(&dir.path().join("node"));
    let ui = TestUi::default();
    let idx = c.node.create_index("Sample").unwrap();
    let file = dir.path().join("link.txt");
    std::fs::write(&file, "From a link").unwrap();
    c.node.add_files(&idx.id, &[file], &Default::default()).unwrap();
    c.node.generate_key("main", None).unwrap();
    let public = c.node.publish(&idx.id, "main", None).unwrap().index_id;
    let output = dir.path().join("out");
    c.node.set_downloads_dir(Some(&output)).unwrap();
    let open = |c: &mut Controller, value: Option<&str>| {
        ui.answers.borrow_mut().push_back(value.and_then(|v| form(&[v])));
        c.handle(crate::menu::Command::OpenLink.event().unwrap(), &ui);
    };
    let load = |c: &mut Controller| {
        let result = Screen::load(&c.node, c.target.clone(), None).map(Box::new);
        c.handle(Event::Loaded(c.generation, result), &ui);
    };
    load(&mut c);
    open(&mut c, None);
    for bad in ["", "https://example.org/file.torrent", "a.torrent", "nova:index:12", "magnet:?xt=1"] {
        open(&mut c, Some(bad));
    }
    assert_eq!(ui.alerts.get(), 5);
    assert!(c.active.is_empty());
    // Cancelling the bridge prompt leaves BitTorrent disabled.
    c.node.set_extension(nova_core::BITTORRENT, false).unwrap();
    ui.answers.borrow_mut().push_back(form(&["magnet:?xt=urn:btih:c12fe1c06bba254a9dc9f519b335aa7c1367a88a"]));
    ui.answers.borrow_mut().push_back(None);
    c.handle(Event::OpenLink, &ui);
    assert!(ui.answers.borrow().is_empty() && c.active.is_empty());
    open(&mut c, Some(&nova_core::url(&public, None)));
    load(&mut c);
    assert_eq!(c.target.page, Page::Index(idx.id));
    assert!(c.downloads.is_empty());
    let url = format!("  {}  ", nova_core::url(&public, Some(1)));
    for _ in 0..2 {
        open(&mut c, Some(&url));
        load(&mut c);
        assert_eq!(c.downloads.len(), 1);
    }
    while !c.downloads.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
    }
    assert_eq!(std::fs::read(output.join("link.txt")).unwrap(), b"From a link");
    open(&mut c, Some(&url));
    load(&mut c);
    assert!(c.downloads.is_empty());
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
        while let Some((generation, location, cache, want, live)) = queue.try_iter().last() {
            let event = match want {
                Want::First => Event::Loaded(generation, Screen::load(&c.node, location, cache).map(Box::new)),
                Want::Whole(at) => {
                    let screen = Screen::load_whole(&c.node, location, cache, at, &|| false, &live);
                    Event::Loaded(generation, screen.map(|s| Box::new(s.unwrap())))
                }
                Want::Rest => {
                    let list = Screen::list(&c.node, &location, &cache.unwrap(), 0, &|| false, &live);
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

    // Only the explicit menu action downloads a current entry, including one
    // outside the first page of a large index.
    assert!(c.downloads.is_empty());
    let output = dir.path().join("downloads");
    c.node.set_downloads_dir(Some(&output)).unwrap();
    ui.answers.borrow_mut().push_back(form(&[&nova_core::url(&long_id, Some(id))]));
    c.handle(Event::OpenLink, &ui);
    settle(&mut c);
    assert_eq!(c.downloads.len(), 1);
    while !c.downloads.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
    }
    assert_eq!(std::fs::read(output.join("1599.txt")).unwrap(), b"a");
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
        let (generation, location, cache, _, _) = queue.try_iter().last().unwrap();
        let screen = Screen::load(&c.node, location, cache).unwrap();
        c.handle(Event::Loaded(generation, Ok(Box::new(screen))), &ui);
    };
    c.target = Location { page: Page::Index(id.clone()), ..Default::default() };
    c.refresh(true);
    answer(&mut c);
    assert_eq!(
        c.current.as_ref().unwrap().adding,
        [Action::AddFiles, Action::AddFolder, Action::AddIndex, Action::Import, Action::CreateTorrent]
    );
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
    assert_eq!(status("Album").percent, Percent::whole(25));
    assert_eq!(std::fs::read(out.join("Album/Disc 1/2.flac")).unwrap(), b"two");
    assert_eq!(std::fs::read_dir(out.join("Album/Disc 1")).unwrap().count(), 1);

    c.handle(Event::Node(shown, disc, Action::Download), &ui);
    wait(&mut c);
    assert_eq!((status("Disc 1").percent, status("Album").percent), (Percent::FULL, Percent::whole(50)));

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
    assert_eq!(current.tree().expect("reselecting a folder must be immediate").bar(0).unwrap().percent, Percent::FULL);
    drop(current);
    c.go(&ui, Page::Library);
    answer(&mut c);
    assert!(c.detail.is_none());
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn shared_key_details_only_copy_a_secret_on_request() {
    let dir = tempfile::tempdir().unwrap();
    let node = Nova::open(dir.path()).unwrap();
    let ui = TestUi::default();
    let secrets = nova_core::IndexKeys {
        peering: Some(nova_core::Secret::generate()),
        encryption: Some(nova_core::Secret::generate()),
    };
    node.create_private_index("Library", &secrets).unwrap();
    let all = node.all_keys().unwrap();
    assert_eq!(all.len(), 2);
    for mut key in all {
        let algorithm = key.kind.algorithm();
        let expected = node.key_text(&key.id).unwrap();
        ui.copied.borrow_mut().clear();
        visit(&ui, move |ui, detail| {
            assert!(ui.copied.borrow().is_empty());
            let fields = detail.fields(0);
            let [Field::Facts(facts), Field::Copyable("Key ID", _, false), Field::Buttons(buttons), Field::List("Indexes", indexes, _, _)] =
                &fields[..]
            else {
                panic!("expected key details and a direct action")
            };
            assert_eq!(facts[2], ["Algorithm", algorithm]);
            assert_eq!(facts[4], ["Public key", "None (shared secret)"]);
            assert_eq!(indexes.rows[0][0], "Library");
            assert_eq!(*buttons, ["Copy secret key"]);
            detail.press(ui, 0, "Copy secret key");
            assert!(detail.hint(0).starts_with("Secret key copied") && !detail.done());
            false
        });
        assert!(keys::details(&ui, &node, &key).is_none());
        assert!(ui.copied.borrow().as_str() == expected.as_str());
        key.readable = false;
        ui.copied.borrow_mut().clear();
        visit(&ui, |ui, detail| {
            assert!(!detail.fields(0).iter().any(|field| matches!(field, Field::Buttons(_))));
            detail.press(ui, 0, "Copy secret key");
            assert!(ui.copied.borrow().is_empty());
            false
        });
        assert!(keys::details(&ui, &node, &key).is_none());
    }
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
        let (generation, location, cache, _, _) = queue.try_iter().last().unwrap();
        let screen = Screen::load(&c.node, location, cache).unwrap();
        c.handle(Event::Loaded(generation, Ok(Box::new(screen))), &ui);
    };
    // No follow or signer dialogs. TestUi rejects any unexpected prompt.
    let screen = Screen::load(&c.node, Location::default(), None).unwrap();
    c.present(&ui, Box::new(screen));
    let url = nova_core::url(&head.index_id, Some(1));
    c.handle(Event::Open(url), &ui);
    settle(&mut c);
    let past = c.node.history_entries(&c.node.history_order().unwrap()).unwrap();
    let transfer = past_row(past.into_iter().next().unwrap().unwrap(), crate::rows::Slot::File(0));
    assert_eq!(transfer.actions, [Action::CopyUrl, Action::DeleteTransfer]);
    assert!(!transfer.actions.contains(&Action::SetLocation));
    assert_eq!(transfer.copy, head.index_id);
    assert_eq!((ui.alerts.get(), ui.answers.borrow().len(), ui.chosen.take()), (0, 0, vec![0]));
    let page = Page::Index(head.index_id.clone());
    visit(&ui, move |ui, details| {
        for (field, expected) in [(2, head.signer), (1, head.index_id)] {
            change(details, 0, field, Field::COPY);
            details.press(ui, 0, Field::COPY);
            assert_eq!(*ui.copied.borrow(), expected);
            assert!(matches!(details.fields(0)[field], Field::Copyable(_, _, true)));
        }
        false
    });
    c.handle(Event::Run(Action::Manage, None), &ui);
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
    assert_eq!(history::line(&change).index_id, Some(child.index_id.clone()));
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
    assert_eq!(c.current.as_ref().unwrap().location.page, Page::Index(child.index_id));
    c.go(&ui, page.clone());
    settle(&mut c);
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
        fn edit_columns(&self, _: Picker) -> Option<Vec<Column>> {
            unreachable!()
        }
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
        fn status(&self, _: &str, _: NetworkStatus) {}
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
        fn try_copy(&self, _: &str) -> bool {
            true
        }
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
        let (generation, location, cache, _, _) = queue.try_iter().last().unwrap();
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
    let row = screen.rows.iter().find(|r| r.unpublished.is_some()).unwrap();
    assert_eq!((tones(&c).iter().filter(|t| **t == Tone::Amber).count(), row.file.as_ref().unwrap().file.id), (1, 1));
    assert!(row.details.contains("\nChanged since version 1\n"));

    let first = ["Not published yet", "Version 1", "Version 0"];
    visit(&ui, move |ui, s| {
        assert_eq!(
            s.names(),
            ["Overview", "History", "Metadata", "Vocabulary", "Index properties", "Query graph", "Publishing keys"]
        );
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
        assert!(now.lines.held.iter().count() < COUNT, "a long list holds a part");
        assert!(now.lines.get(COUNT - 1).is_none() && !now.lines.lacks(&(0..20)));
        // What the list does as it paints.
        let mut painted = view(s);
        while painted.lines.lacks(&(COUNT - 20..COUNT)) {
            painted.lines.reach(&(COUNT - 20..COUNT));
        }
        while view(s).lines.get(COUNT - 1).is_none() {
            index::settle(s);
        }
        assert_eq!(view(s).lines.get(COUNT - 1).unwrap().mark, Mark::Added);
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
        assert!(matches!(s.fields(0)[1], Field::Copyable("Index ID", _, false)));
        press(ui, s, 0, "Music", Field::COPY, &[]);
        assert!(matches!(s.fields(0)[1], Field::Copyable("Index ID", _, true)));
        assert!(!s
            .fields(0)
            .iter()
            .any(|field| matches!(field, Field::Buttons(names) if names.contains(&"Copy index ID"))));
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
}

#[test]
fn create_index_keeps_names_and_short_ids_separate_and_uses_the_full_keys() {
    let dir = tempfile::tempdir().unwrap();
    let node = Nova::open(dir.path()).unwrap();
    let signer = node.generate_key("Studio", None).unwrap();
    let access = nova_core::IndexKeys {
        peering: Some(nova_core::Secret::generate()),
        encryption: Some(nova_core::Secret::generate()),
    };
    node.create_private_index("Music · Live", &access).unwrap();
    let menus = create::options(&Catalog::read(&node).unwrap());
    let mut draft = create::Draft::default();
    for (i, menu) in menus.iter().enumerate() {
        let (row, actions) = menu.split_last().unwrap();
        assert_eq!(actions.len(), if i == 0 { 2 } else { 1 });
        assert!(actions.iter().all(|(label, _)| label.id.is_empty()));
        let (label, choice) = row;
        assert_eq!(label.name, if i == 0 { "Studio" } else { "Music · Live" });
        assert_eq!(label.id.len(), 12);
        assert!(label.id.bytes().all(|b| b.is_ascii_hexdigit()));
        draft.choose(choice);
        let cells = draft.rows[i].cells();
        assert_eq!(cells[1], label.name);
        assert_eq!(cells[create::ID_COLUMN], label.id);
    }
    let (keys, policy) = draft.resolve(&node).unwrap();
    assert_eq!(keys, access);
    assert_eq!(policy.unwrap().publish.keys, [signer.public_key]);
}

#[test]
fn progress_rounds_to_the_nearest_tenth() {
    for (done, total, expected) in [
        (0, 10000, "0.0%"),
        (1, u64::MAX, "0.0%"),
        (4, 10000, "0.0%"),
        (5, 10000, "0.1%"),
        (95, 10000, "1.0%"),
        (1, 3, "33.3%"),
        (2, 3, "66.7%"),
        (9994, 10000, "99.9%"),
        (9999, 10000, "100.0%"),
        (u64::MAX, u64::MAX, "100.0%"),
        (0, 0, "100.0%"),
    ] {
        let cell = share(done, total);
        assert_eq!(cell, expected);
        let row = Row {
            amount: done,
            total: Some(total),
            cells: [String::new(), String::new(), String::new(), String::new(), cell],
            ..Default::default()
        };
        assert_eq!(row.progress_bar().unwrap().label(), expected);
        assert_eq!(row.download_state() == Some(DownloadState::Complete), done == total);
    }
}

#[test]
fn first_byte_updates_immediately_after_an_empty_report() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _reads) = setup(dir.path());
    let job = c.start_job("test", "Nova", |_, _, report| {
        for done in [0, 1] {
            report(
                Progress {
                    name: "test".into(),
                    via: "Nova",
                    done,
                    total: 10_000,
                    position: 1,
                    count: 1,
                    folder: None,
                    blocks: None,
                },
                None,
            );
        }
        Ok(Outcome::Message(String::new()))
    });
    let ui = TestUi::default();
    loop {
        let event = events.recv_timeout(Duration::from_secs(5)).unwrap();
        if matches!(event, Event::Finished(id, _) if id == job) {
            break;
        }
        c.handle(event, &ui);
    }
    let active = &c.active[&job];
    assert_eq!(active.progress(), "0.0%");
    assert_eq!(active.row(job, true).cell(2), "1 B / 9.8 KiB");
    assert!(active.eta.is_some());
}

#[test]
fn transfer_metrics_are_separate_from_name_and_status() {
    let dir = tempfile::tempdir().unwrap();
    let (c, _, _) = setup(dir.path());
    let mut screen = Screen::load(&c.node, Location { page: Page::Transfers, ..Default::default() }, None).unwrap();
    let download =
        Active { status: "Downloading".into(), speed: "1 MiB/s".into(), eta: Some(65), ..Default::default() }
            .row(1, true);
    assert_eq!(download.cell(6), "1 min 5 s");
    assert_eq!((download.cell(1), download.cell(5)), ("Downloading", "1 MiB/s"));
    let storing =
        Active { via: "Preservation".into(), preservation: Some((1_300, 9)), ..Default::default() }.row(2, false);
    assert_eq!((storing.cell(5), storing.cell(7), storing.cell(8)), ("", "1,300", "9"));
    screen.arrange(&c.node, vec![storing]).unwrap();
    let extra = |s: &Screen| s.columns[5..].iter().map(|h| h.title.clone()).collect::<Vec<_>>();
    assert_eq!(extra(&screen), ["Speed", "ETA", "Metadata entries", "File chunks"]);
    screen.arrange(&c.node, vec![download]).unwrap();
    assert_eq!(extra(&screen), ["Speed", "ETA"]);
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
    assert_eq!(detail.borrow().tree().unwrap().bar(2).unwrap().label(), "100.0%");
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

#[test]
fn follow_mode_graph_and_public_permissions_work_without_leaving_index_details() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _events, _queue) = setup(&dir.path().join("node"));
    let ui = TestUi::default();
    let owner = c.node.generate_key("Owner", None).unwrap();
    let id = c.node.create_index("Sounds").unwrap().id;
    let file = dir.path().join("Ensemble.txt");
    std::fs::write(&file, "a recording").unwrap();
    c.node.add_files(&id, &[file], &Default::default()).unwrap();
    let v = c.node.publish(&id, "Owner", None).unwrap();
    c.node.fetch_light(&v.id, Some(&owner.public_key)).unwrap();
    let followed = v.index_id.clone();
    c.present(&ui, Box::new(Screen::load(&c.node, Location::default(), None).unwrap()));
    let node = c.node.clone();
    visit(&ui, move |ui, s| {
        assert!(!s.saves());
        assert_eq!(s.names(), ["Overview", "History", "Vocabulary", "Query graph", "Publishing keys"]);
        for before in [true, false] {
            let toggle = s.fields(0)[3].clone();
            assert!(matches!(toggle,Field::Toggle("Lightweight follow",active) if active==before));
            assert_eq!(toggle.pressed(&before.to_string()), None);
            let action = toggle.pressed(&(!before).to_string()).unwrap();
            s.press(ui, 0, &action);
            assert!(!s.done());
            assert_eq!(node.followed().unwrap()[0].light, !before);
            assert_eq!(values(s, 0)[3], (!before).to_string());
            if before {
                assert!(s.hint(0).contains("Complete metadata fetched"));
                s.press(ui, 3, "Run query");
                assert!(s.fields(3).iter().any(|f| matches!(f,Field::Read(text) if text.contains("Ensemble.txt"))));
                s.press(ui, 3, "Copy results");
                assert!(serde_json::from_str::<serde_json::Value>(&ui.copied.borrow()).unwrap()["results"]["bindings"]
                    .is_array());
                change(s, 3, 0, "ASK { ?s ?p ?o }");
                assert!(!s.fields(3).iter().any(|f| matches!(f, Field::Read(_))));
                s.press(ui, 3, "Run query");
                s.press(ui, 3, "Copy results");
                assert_eq!(serde_json::from_str::<serde_json::Value>(&ui.copied.borrow()).unwrap()["boolean"], true);
            }
        }
        assert!(s.hint(0).contains("Lightweight follow is on"));
        let fields = s.fields(4);
        assert!(!fields.iter().any(|f| matches!(f, Field::Choice(..) | Field::Row(..))));
        press(ui, s, 4, "0", "Copy public key", &[]);
        assert_eq!(*ui.copied.borrow(), owner.public_key);
        false
    });
    c.handle(Event::OnPage(Page::Index(followed), Action::Manage), &ui);
    assert_eq!(ui.alerts.get(), 0);
    assert!(ui.visits.borrow().is_empty());
}

#[test]
fn draft_permissions_are_editable_in_place_and_validate_thresholds() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _events, _queue) = setup(&dir.path().join("node"));
    let ui = TestUi::default();
    let owner = c.node.generate_key("Owner", None).unwrap();
    let external = Nova::open(dir.path().join("example")).unwrap().generate_key("Writer", None).unwrap();
    let id = c.node.create_index("Sounds").unwrap().id;
    c.present(&ui, Box::new(Screen::load(&c.node, Location::default(), None).unwrap()));
    let writer = external.public_key.clone();
    visit(&ui, move |ui, s| {
        let slot = s.names().iter().position(|&n| n == "Publishing keys").unwrap();
        assert!(!s.fields(slot).iter().any(|f| matches!(f, Field::Choice(..))));
        press(ui, s, slot, "0", "Grant all roles", &[]);
        press(ui, s, slot, "0", "Add public key…", &[&[&writer]]);
        let Field::List(_, g, _, _) = s.fields(slot)[0] else { panic!() };
        assert_eq!(&g.rows[1][1..5], ["Yes", "—", "—", "—"]);
        change(s, slot, 4, "3");
        assert_eq!(s.check(ui), Err(slot));
        change(s, slot, 4, "2");
        s.press(ui, slot, "Save publishing keys");
        assert!(!s.done());
        assert!(s.hint(slot).contains("saved"));
        false
    });
    c.handle(Event::OnPage(Page::Index(id.clone()), Action::Manage), &ui);
    let policy = c.node.publishing_policy(&id).unwrap().unwrap();
    assert_eq!(policy.publish.required, 2);
    assert!(policy.publish.keys.contains(&external.public_key));
    assert_eq!(policy.root.keys, [owner.public_key]);
    assert_eq!(ui.alerts.get(), 1);
    assert!(ui.visits.borrow().is_empty() && ui.answers.borrow().is_empty());
}

#[test]
fn shared_publish_and_threshold_approval_from_index_page() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(&dir.path().join("node"));
    let ui = TestUi::default();
    let owner = c.node.generate_key("owner", None).unwrap();
    c.node.generate_key("writer", None).unwrap();
    let id = c.node.create_index("Team").unwrap().id;
    let run = |c: &mut Controller| {
        let location = Location { page: Page::Index(id.clone()), ..Default::default() };
        c.target = location.clone();
        c.present(&ui, Box::new(Screen::load(&c.node, location, None).unwrap()));
        c.handle(Event::Run(Action::Publish, None), &ui);
        while !c.active.is_empty() {
            c.handle(events.recv_timeout(Duration::from_secs(15)).unwrap(), &ui);
        }
        assert!(ui.answers.borrow().is_empty());
        assert_eq!(ui.alerts.get(), 0);
    };
    visit(&ui, |ui, s| {
        assert_eq!(s.names(), ["Publishing keys"]);
        assert_eq!(s.ok(), "Review and publish");
        let Field::List(_, grid, ..) = s.fields(0)[0] else { panic!() };
        assert_eq!(grid.rows[1][0], "writer");
        press(ui, s, 0, "1", "Publish files", &[]);
        change(s, 0, 4, "2");
        true
    });
    ui.answers.borrow_mut().extend([form(&["owner", "true"]), form(&["0", "11"]), form(&[])]);
    run(&mut c);
    let p = c.node.publishing_policy(&id).unwrap().unwrap();
    assert_eq!(p.root.keys, vec![owner.public_key]);
    assert_eq!(p.publish.required, 2);
    assert_eq!(p.publish.keys.len(), 2);
    let permanent = ui.copied.borrow().clone();
    c.node.rename_index(&id, "Updated").unwrap();
    ui.answers.borrow_mut().push_back(form(&["11"]));
    run(&mut c);
    let head = c.node.indexes().unwrap().pop().unwrap().published.unwrap();
    assert_eq!(head.index_id, permanent);
    assert_eq!(head.seq, 1);

    // Upgrade the policy again from Index details without touching content.
    visit(&ui, |ui, pages| {
        let section = pages.names().iter().position(|&v| v == "Publishing keys").unwrap();
        let Field::List(_, grid, ..) = pages.fields(section)[0] else { panic!() };
        let writer = grid.rows.iter().position(|r| r[0] == "writer").unwrap().to_string();
        press(ui, pages, section, &writer, "Publish files", &[]);
        change(pages, section, 4, "1");
        assert!(!pages.done());
        ui.answers.borrow_mut().push_front(None);
        pages.press(ui, section, "Review and publish…");
        assert!(!pages.done(), "Cancelling the review keeps the editor open");
        assert_eq!(values(pages, section)[4], "1");
        pages.press(ui, section, "Review and publish…");
        assert!(pages.done());
        false
    });
    ui.answers.borrow_mut().push_back(form(&["0", "1"]));
    let page = Location { page: Page::Index(id.clone()), ..Default::default() };
    c.target = page.clone();
    c.present(&ui, Box::new(Screen::load(&c.node, page, None).unwrap()));
    c.handle(Event::Run(Action::Manage, None), &ui);
    while !c.active.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(15)).unwrap(), &ui);
    }
    assert_eq!(ui.alerts.get(), 0);
    assert!(ui.answers.borrow().is_empty());
    assert_eq!(c.node.publishing_policy(&id).unwrap().unwrap().publish.keys, p.root.keys);
    let changed = c.node.indexes().unwrap().pop().unwrap().published.unwrap();
    assert_eq!(changed.prev, Some(head.id));
    assert_eq!(changed.directory, head.directory);
}

#[test]
fn create_roles_accept_generated_and_external_keys_without_granting_shared_root() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut c, _events, _queue) = setup(&tmp.path().join("local"));
    c.target.page = Page::Create;
    let external = Nova::open(tmp.path().join("other")).unwrap().generate_key("External", None).unwrap();
    let ui = TestUi::default();
    ui.answers.borrow_mut().push_back(form(&["", ""]));
    c.handle(Event::AddSigner(create::Input::Generate, "Owner".into()), &ui);
    let local = ui.added_signer.take().unwrap();
    let mut draft = create::Draft::default();
    assert!(draft.resolve(&c.node).unwrap().1.is_none());
    draft.add(local.clone());
    draft.add(local);
    assert_eq!(draft.rows.len(), 1);
    let single = draft.resolve(&c.node).unwrap().1.unwrap();
    assert_eq!(single.root.keys, single.publish.keys);
    c.handle(Event::AddSigner(create::Input::External, external.public_key.clone()), &ui);
    let collaborator = ui.added_signer.take().unwrap();
    let mut external_first = create::Draft::default();
    external_first.add(collaborator.clone());
    assert!(external_first.resolve(&c.node).is_err(), "Pasting a key must not grant root");
    draft.add(collaborator);
    let shared = draft.resolve(&c.node).unwrap().1.unwrap();
    assert_eq!(shared.root, single.root);
    assert!(shared.publish.keys.contains(&external.public_key));
    draft.selected = Some(0);
    draft.toggle(3);
    assert!(draft.resolve(&c.node).is_err(), "Do not promote a collaborator to root");
    c.handle(Event::AddSigner(create::Input::External, "unknown".into()), &ui);
    assert_eq!(ui.alerts.get(), 1);
    assert!(ui.added_signer.take().is_none());
}

#[test]
fn create_page_saves_shared_keys_before_first_publish() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(dir.path());
    let ui = TestUi::default();
    let a = c.node.generate_key("Alice", None).unwrap();
    let b = c.node.generate_key("Bob", None).unwrap();
    let screen = Screen::load(&c.node, Location { page: Page::Create, ..Default::default() }, None).unwrap();
    let options = create::options(&screen.catalog);
    c.target = screen.location.clone();
    c.present(&ui, Box::new(screen));
    let submit = |both| {
        let mut draft = create::Draft::default();
        draft.choose(&options[1][0].1);
        draft.choose(&options[2][0].1);
        draft.add(create::Key::signer("Alice", &a.public_key));
        draft.toggle(2);
        if both {
            draft.add(create::Key::signer("Bob", &b.public_key));
            draft.toggle(1);
        }
        draft.required[0] = 2;
        Event::Submit(Page::Create, form(&["Team", &draft.encode()]).unwrap().into())
    };
    let wait = |c: &mut Controller| {
        while !c.active.is_empty() {
            c.handle(events.recv_timeout(Duration::from_secs(15)).unwrap(), &ui);
        }
    };
    c.handle(submit(false), &ui);
    assert_eq!(ui.alerts.take(), 1);
    assert!(c.node.indexes().unwrap().is_empty());
    c.handle(submit(true), &ui);
    wait(&mut c);
    assert_eq!(ui.alerts.get(), 0);
    let draft = c.node.indexes().unwrap().pop().unwrap();
    assert!(draft.published.is_none() && draft.peered && draft.encrypted);
    let reopened = Nova::open(dir.path()).unwrap();
    let policy = reopened.publishing_policy(&draft.id).unwrap().unwrap();
    assert_eq!(policy.mint.keys, vec![b.public_key.clone()]);
    assert_eq!(policy.revoke.keys, vec![a.public_key.clone()]);
    assert_eq!(policy.root.keys, vec![a.public_key]);
    assert!(policy.publish.keys.contains(&b.public_key));
    assert_eq!(policy.publish.required, 2);
    assert!(reopened.publish(&draft.id, "Alice", None).is_err());
    assert!(reopened.indexes().unwrap()[0].published.is_none());
    let page = Location { page: Page::Index(draft.id.clone()), ..Default::default() };
    c.target = page.clone();
    c.present(&ui, Box::new(Screen::load(&c.node, page, None).unwrap()));
    ui.answers.borrow_mut().extend([form(&["11"]), form(&[])]);
    c.handle(Event::Run(Action::Publish, None), &ui);
    wait(&mut c);
    assert_eq!(ui.alerts.get(), 0);
    assert!(ui.answers.borrow().is_empty());
    let published = c.node.indexes().unwrap().pop().unwrap().published.unwrap();
    assert_eq!(published.seq, 0);
    assert_eq!(published.index_id.len(), 64);
    assert_eq!(c.node.publishing_policy(&draft.id).unwrap().unwrap(), policy);
}

#[test]
fn files_pane_previews_the_selected_entry_without_starting_a_download() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(dir.path());
    let ui = TestUi::default();
    let index = c.node.create_index("Preview").unwrap();
    let path = dir.path().join("note.txt");
    std::fs::write(&path, b"hello").unwrap();
    c.node.add_files(&index.id, &[path], &Default::default()).unwrap();
    c.present(&ui, Box::new(Screen::load(&c.node, Location::default(), None).unwrap()));
    c.handle(Event::Select(Some(0)), &ui);
    let detail = c.detail.clone().unwrap();
    let id = detail.borrow().id;
    assert_eq!(detail.borrow().tree().unwrap().actions(0), [Action::Download, Action::Preview]);
    c.handle(Event::Node(id, 0, Action::Preview), &ui);
    while !c.active.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(10)).unwrap(), &ui);
    }
    assert_eq!(ui.preview_title.borrow().as_str(), "note.txt");
    assert!(c.downloads.is_empty());
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn about_shows_the_license_credit_and_homepage() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _events, _queue) = setup(dir.path());
    let ui = TestUi::default();
    ui.answers.borrow_mut().push_back(None);
    c.present(&ui, Box::new(Screen::load(&c.node, Location::default(), None).unwrap()));
    c.handle(Event::Run(Action::About, None), &ui);
    let shown = ui.record.borrow();
    assert!(shown.contains("https://tensorworks.net/labs/nova"));
    assert!(shown.contains("MIT License"));
    assert!(shown.contains("Tensorworks and the Nova contributors"));
    assert!(shown.contains("Visit homepage"));
    assert!(shown.contains(&*dir.path().to_string_lossy()));
}

#[test]
fn metadata_menu_copies_the_selected_relationship_or_full_entry() {
    use serde_json::{json, Value};
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _events, _queue) = setup(&dir.path().join("profile"));
    let ui = TestUi::default();
    let index = c.node.create_index("Library").unwrap().id;
    let mut config = c.node.index_config(&index).unwrap();
    config.schema = serde_json::from_value(json!({"writers": "reference"})).unwrap();
    config.semantics = serde_json::from_value(json!({
        "properties": {"writers": {"iri":"dct:creator"}}
    }))
    .unwrap();
    c.node.configure(&index, &config).unwrap();
    let path = dir.path().join("song.data");
    std::fs::write(&path, b"song").unwrap();
    let targets = [nova_core::url(&"ab".repeat(32), Some(1)), nova_core::url(&"cd".repeat(32), Some(2))];
    let fields = json!({"writers": targets, "record title": "New song", "cover":{"artist":"Jane"}});
    c.node.add_files(&index, &[path], fields.as_object().unwrap()).unwrap();
    c.present(&ui, Box::new(Screen::load(&c.node, Location::default(), None).unwrap()));
    c.handle(Event::Select(Some(0)), &ui);
    let id = c.detail.as_ref().unwrap().borrow().id;
    let read = || serde_json::from_str::<Value>(&ui.copied.borrow()).unwrap();
    c.handle(Event::CopyMetadata(id, metadata::Export::Key("writers".into())), &ui);
    let relation = read();
    let creator = "http://purl.org/dc/terms/creator";
    assert_eq!(relation[0]["@id"], nova_core::url(&index, Some(1)));
    assert_eq!(relation[0][creator], json!([{"@id":targets[0]},{"@id":targets[1]}]));
    assert_eq!(relation[0].as_object().unwrap().len(), 2);
    c.handle(Event::CopyMetadata(id, metadata::Export::Full), &ui);
    let full = read();
    assert_eq!(full[0][creator], relation[0][creator]);
    assert_eq!(full[0][nova_core::semantic::expand("rdf:type")], json!([{"@id":"nova:Entry"},{"@id":"nova:File"}]));
    assert!(full.to_string().contains("New song"));
    assert!(full.to_string().contains("Jane"));
    c.handle(Event::CopyMetadata(id + 1, metadata::Export::Key("writers".into())), &ui);
    assert_eq!(read(), full, "a stale menu must not replace the clipboard");
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn opening_a_torrent_queues_it_once_without_an_index_or_an_add_dialog() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(&dir.path().join("node"));
    let ui = TestUi::default();
    let file = dir.path().join("a b.torrent");
    let mut bytes = b"d4:infod6:lengthi5e4:name5:a.txt12:piece lengthi16384e6:pieces20:".to_vec();
    bytes.extend([7; 20]);
    bytes.extend(b"ee");
    std::fs::write(&file, bytes).unwrap();
    let file = file.to_str().unwrap();
    let on = |c: &Controller| c.node.extensions().unwrap().iter().any(|e| e.id == nova_core::BITTORRENT && e.enabled);
    let finish = |c: &mut Controller| loop {
        let event = events.recv_timeout(Duration::from_secs(20)).unwrap();
        if matches!(event, Event::Finished(..)) {
            return event;
        }
        c.handle(event, &ui);
    };
    // It waits for the first page.
    c.handle(Event::Open(file.into()), &ui);
    assert_eq!(c.link.take().map(|(url, _)| url).as_deref(), Some(file));
    c.current = Some(Screen::load(&c.node, Location::default(), None).unwrap().into());

    // An explicit opt-out sticks, including when a website opens a link.
    assert!(on(&c));
    c.node.set_extension(nova_core::BITTORRENT, false).unwrap();
    for what in [file, "magnet:?xt=urn:btih:c12fe1c06bba254a9dc9f519b335aa7c1367a88a"] {
        ui.answers.borrow_mut().push_back(None);
        c.handle(Event::Open(what.into()), &ui);
        assert!(!on(&c) && c.active.is_empty() && ui.answers.borrow().is_empty());
    }
    let output = dir.path().join("out");
    c.node.set_downloads_dir(Some(&output)).unwrap();
    c.queue.pause_all(true);
    // Only enabling the disabled bridge requires consent. TestUi panics on any additional prompt.
    ui.answers.borrow_mut().push_back(form(&[]));
    c.handle(Event::Open(file.into()), &ui);
    let done = finish(&mut c);
    c.handle(done, &ui);
    assert!(on(&c) && c.node.indexes().unwrap().is_empty());
    assert_eq!(c.target.page, Page::Transfers);
    assert_eq!(c.downloads.len(), 1);
    let queue = c.node.queued().unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].folder.as_ref(), Some(&output));
    assert_eq!(queue[0].hit.file.name, "a.txt");
    assert!(queue[0].hit.is_standalone_torrent());
    c.handle(Event::Open(file.into()), &ui);
    let done = finish(&mut c);
    c.handle(done, &ui);
    assert_eq!(c.node.queued().unwrap().len(), 1);
    assert!(c.node.indexes().unwrap().is_empty() && ui.answers.borrow().is_empty());
    c.cancel(c.downloads.keys().copied().collect());
    let done = finish(&mut c);
    c.handle(done, &ui);
    assert!(c.node.queued().unwrap().is_empty());
    assert_eq!(ui.alerts.get(), 0);
    c.node.set_private_peers_only(true).unwrap();
    for bad in [file, "/none.torrent", "magnet:?xt=1"] {
        c.handle(Event::Open(bad.into()), &ui);
    }
    assert_eq!(ui.alerts.get(), 3);
}

#[test]
fn downloads_go_on_after_a_restart_as_they_were() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("node");
    let (mut c, _events, _queue) = setup(&profile);
    let ui = TestUi::default();
    let idx = c.node.create_index("Test").unwrap();
    let album = dir.path().join("album");
    std::fs::create_dir(&album).unwrap();
    for name in ["a", "b", "c"] {
        std::fs::write(album.join(name), name).unwrap();
    }
    let one = dir.path().join("one.txt");
    std::fs::write(&one, "one").unwrap();
    c.node.add_files(&idx.id, &[album, one], &Default::default()).unwrap();
    let out = dir.path().join("out");
    let hits: Vec<_> = (1..=2).map(|i| c.node.file(&idx.id, i).unwrap()).collect();
    let (folder, file) = if hits[0].file.is_folder() { (&hits[0], &hits[1]) } else { (&hits[1], &hits[0]) };
    c.present(&ui, Box::new(Screen::load(&c.node, Location::default(), None).unwrap()));

    c.handle(Event::Run(Action::PauseAll, None), &ui);
    c.download(&ui, folder.clone(), vec!["a".into(), "c".into()], Some(out.clone()));
    c.download(&ui, file.clone(), vec![], Some(out.clone()));
    let ids: Vec<_> = c.downloads.keys().copied().collect();
    let at = c.current.as_ref().unwrap().rows.iter().position(|r| r.job == Some(ids[1])).unwrap();
    c.handle(Event::Run(Action::Pause, Some(at)), &ui);
    c.handle(Event::Run(Action::Priority(Priority::High), Some(at)), &ui);
    c.queue.edit(ids[0], Some("c"), Action::Pause);
    let active = Active { via: "Nova".into(), percent: Some(Percent::whole(40)), ..Default::default() };
    c.handle(Event::Progress(ids[1], Arc::new(Mutex::new(Some(active)))), &ui);
    ui.answers.borrow_mut().extend([None, form(&[])]);
    for quits in 0..2 {
        c.handle(Event::Quit, &ui);
        assert_eq!(ui.quits.get(), quits);
    }
    // The threads of the first run stay paused for good.
    drop(c);

    let (mut c, events, _queue) = setup(&profile);
    c.go_on();
    assert_eq!((c.downloads.len(), c.queue.all_action()), (2, Action::ResumeAll));
    ui.transfers_paused.set(false);
    c.present(&ui, Box::new(Screen::load(&c.node, Location::default(), None).unwrap()));
    assert!(ui.transfers_paused.get(), "the menu offers to resume");
    let row =
        |c: &Controller, id: u64| c.current.as_ref().unwrap().rows.iter().find(|r| r.job == Some(id)).cloned().unwrap();
    let (first, second) = (*c.downloads.keys().next().unwrap(), *c.downloads.keys().last().unwrap());
    assert_eq!((row(&c, first).cells[0].as_str(), row(&c, second).cells[0].as_str()), ("album", "one.txt"));
    assert_eq!(row(&c, second).cells[PROGRESS], "40.0%");
    assert!(row(&c, second).actions.contains(&Action::Priority(Priority::High)));
    assert_eq!(c.downloads[&first].destination.get(), Some(&Ok(out.clone())));

    // The paused file stays paused, and so does the paused download.
    c.handle(Event::Run(Action::ResumeAll, None), &ui);
    while !matches!(
        events.recv_timeout(Duration::from_secs(10)).map(|e| (matches!(e, Event::Schedule), c.handle(e, &ui))),
        Ok((true, ()))
    ) {}
    let there = |name: &str| out.join(name).is_file();
    assert!(there("album/a") && !there("album/b") && !there("album/c") && !there("one.txt"));
    assert_eq!((row(&c, first).held, row(&c, second).held), (Some("Paused"), Some("Paused")));
    c.queue.edit(first, None, Action::Resume);
    c.queue.edit(second, None, Action::Resume);
    while !c.downloads.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(10)).unwrap(), &ui);
    }
    assert!(there("album/c") && there("one.txt") && !there("album/b"));
    assert_eq!(c.node.history_order().unwrap().len(), 2);
    assert!(c.node.queued().unwrap().is_empty());

    // One that was cancelled does not come back.
    c.queue.pause_all(true);
    c.download(&ui, file.clone(), vec![], None);
    assert_eq!(c.node.queued().unwrap().len(), 1);
    c.cancel(c.downloads.keys().copied().collect());
    while !c.downloads.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(10)).unwrap(), &ui);
    }
    assert!(c.node.queued().unwrap().is_empty());
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn seeding_ends_from_the_menu_and_frees_the_copy() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(&dir.path().join("node"));
    let ui = TestUi::default();
    let mut bytes = b"d4:infod5:filesld6:lengthi5e4:pathl5:a.txteee4:name1:t12:piece lengthi16384e6:pieces20:".to_vec();
    bytes.extend([0xaa, 0xf4, 0xc6, 0x1d, 0xdc, 0xc5, 0xe8, 0xa2, 0xda, 0xbe]);
    bytes.extend([0xde, 0x0f, 0x3b, 0x48, 0x2c, 0xd9, 0xae, 0xa9, 0x43, 0x4d]);
    bytes.extend(b"ee");
    let (torrent, folder) = (dir.path().join("a.torrent"), dir.path().join("t"));
    std::fs::write(&torrent, bytes).unwrap();
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("a.txt"), "hello").unwrap();
    c.node.set_extension(nova_core::BITTORRENT, true).unwrap();
    let idx = c.node.create_index("Test").unwrap();
    let (hit, _) = c.node.add_torrent(&idx.id, &c.node.read_torrent(&torrent).unwrap()).unwrap();
    // The files themselves are linked to the torrent.
    assert_eq!(c.node.add_files(&idx.id, &[folder], &Default::default()).unwrap().linked, 1);
    let hit = c.node.file(&idx.id, hit.file.id).unwrap();
    let show = |c: &mut Controller| {
        let page = Location { page: Page::Index(idx.id.clone()), ..Default::default() };
        c.present(&ui, Box::new(Screen::load(&c.node, page, None).unwrap()));
        c.current.as_ref().unwrap().rows[0].clone()
    };
    assert!(!show(&mut c).actions.contains(&Action::StopSeeding));
    c.download(&ui, hit, vec![], Some(dir.path().join("out")));
    while !c.downloads.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(10)).unwrap(), &ui);
    }
    let row = show(&mut c);
    assert_eq!(row.actions[..2], [Action::Reveal, Action::StopSeeding]);
    assert!(!row.actions.contains(&Action::Download));
    assert!(row.facts.contains(&["Seeding".into(), "Yes".into()]));
    ui.answers.borrow_mut().extend([None, form(&[])]);
    for runs in [false, true] {
        c.handle(Event::Run(Action::StopSeeding, Some(0)), &ui);
        assert_eq!(!c.active.is_empty(), runs);
    }
    while !c.active.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(10)).unwrap(), &ui);
    }
    assert_eq!(c.status, "Stopped seeding  ·  0 B freed", "your own index still needs the copy");
    let row = show(&mut c);
    assert!(!row.actions.contains(&Action::StopSeeding) && !row.facts.iter().any(|[name, _]| name == "Seeding"));
    assert!(dir.path().join("out/t/a.txt").is_file());
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn create_seed_and_inspect_torrent_in_the_desktop() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(&tmp.path().join("node"));
    let ui = TestUi::default();
    let id = c.node.create_index("Test").unwrap().id;
    let page = Location { page: Page::Index(id.clone()), ..Default::default() };
    let show = |c: &mut Controller| {
        let screen = Screen::load(&c.node, page.clone(), None).unwrap();
        assert!(screen.adding.contains(&Action::CreateTorrent));
        c.present(&ui, Box::new(screen));
    };
    let drain = |c: &mut Controller| {
        while !c.active.is_empty() || c.reading_activity.is_some() {
            c.handle(events.recv_timeout(Duration::from_secs(10)).unwrap(), &ui);
        }
    };
    show(&mut c);
    let data = tmp.path().join("file");
    let output = tmp.path().join("file.torrent");
    std::fs::write(&data, b"existing bytes").unwrap();
    ui.picked.replace(vec![data]);
    ui.save_as.replace(Some(output.clone()));
    ui.answers.borrow_mut().push_back(form(&["File", "https://tracker.invalid/announce?key=secret", "false", "false"]));
    c.handle(Event::Run(Action::CreateTorrent, None), &ui);
    drain(&mut c);
    assert!(output.is_file());
    assert!(c.node.extensions().unwrap()[0].enabled);
    c.node.import_torrents(&id, &[output], &Default::default()).unwrap();
    show(&mut c);
    assert!(c.current.as_ref().unwrap().rows[0].actions.contains(&Action::SeedExisting));
    ui.answers.borrow_mut().push_back(form(&[]));
    c.handle(Event::Run(Action::SeedExisting, Some(0)), &ui);
    drain(&mut c);
    assert_eq!(c.node.seeded().unwrap()[0].size, 14);
    show(&mut c);
    c.handle(Event::Select(Some(0)), &ui);
    drain(&mut c);
    let fields = c.detail.as_ref().unwrap().borrow().fields(Tab::Details);
    for name in ["Connected peers", "Trackers", "Ratio", "Time left", "Time seeded"] {
        assert!(fields.iter().any(|row| row.name == name), "{name}");
    }
    assert!(fields.iter().any(|row| row.name == "Tracker" && row.value == "https://tracker.invalid"));
    assert!(!fields.iter().any(|row| row.value.contains("secret")));
    visit(&ui, |ui, s| {
        let connection = s.names().iter().position(|&name| name == "Connection").unwrap();
        assert!(!s.names().contains(&"Torrent Queueing"));
        let seed = s.names().iter().position(|&name| name == "Seeding Limits").unwrap();
        let bt = s.names().iter().position(|&name| name == "BitTorrent").unwrap();
        assert_eq!(s.fields(seed).len(), 4);
        assert!(matches!(s.fields(seed)[0], Field::Row("When ratio reaches", ..)));
        assert!(matches!(s.fields(bt)[3], Field::Row("At a seeding limit", ..)));
        assert!(matches!(s.fields(bt)[10], Field::Heading("Trackers")));
        change(s, bt, 12, "unknown://invalid");
        assert_eq!(s.check(ui), Err(bt));
        change(s, bt, 12, "https://tracker.invalid/announce");
        change(s, bt, 3, "Remove torrent");
        ui.answers.borrow_mut().push_back(form(&["", "192.0.2.7", "true"]));
        s.press(ui, bt, "IP filtering…");
        for limit in ["65536", "7"] {
            ui.answers.borrow_mut().push_back(form(&["1", "true", limit, "2", "8", "false", "2", "2", "60"]));
            s.press(ui, bt, "Torrent Queueing…");
            if limit == "65536" {
                assert_eq!(s.check(ui), Err(bt));
            }
        }
        ui.answers.borrow_mut().push_back(None);
        s.press(ui, bt, "Torrent Queueing…");
        change(s, connection, 1, "SOCKS5");
        for (section, i, bad, good) in
            [(connection, 2, "bad host", "127.0.0.1"), (seed, 0, "NaN", "2.5"), (seed, 1, "-1", "90")]
        {
            change(s, section, i, bad);
            assert_eq!(s.check(ui), Err(section));
            change(s, section, i, good);
        }
        true
    });
    c.handle(Event::Run(Action::Settings, None), &ui);
    drain(&mut c);
    assert_eq!(ui.alerts.get(), 5);
    let options = c.node.torrent_settings().unwrap();
    assert_eq!(options.seed_action, nova_core::SeedAction::Remove);
    assert!(options.filter_trackers);
    assert_eq!(options.banned[0].to_string(), "192.0.2.7");
    assert_eq!(options.trackers, ["https://tracker.invalid/announce"]);
    assert_eq!(options.max_downloads, 7);
    assert_eq!((options.seed_ratio, options.seed_minutes), (2.5, 90));
    assert_eq!(options.connection.endpoint().unwrap().unwrap().1, 1080);
    c.handle(Event::Tick, &ui);
    drain(&mut c);
    let rows = c.detail.as_ref().unwrap().borrow().fields(Tab::Details);
    assert!(rows.iter().any(|r| r.name == "Time left" && r.value == "1 h 30 min"));
}

#[test]
fn search_value_from_transfers_searches_all_files_in_one_read() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _events, reads) = setup(&dir.path().join("profile"));
    let ui = TestUi::default();
    for (name, artist) in [("One", "Ella May"), ("Two", "Ella May"), ("Three", "Ella")] {
        let index = c.node.create_index(name).unwrap().id;
        let path = dir.path().join(name);
        std::fs::write(&path, name).unwrap();
        let fields = serde_json::json!({"artist":artist});
        c.node.add_files(&index, &[path], fields.as_object().unwrap()).unwrap();
    }
    let transfers = Location { page: Page::Transfers, ..Default::default() };
    c.present(&ui, Box::new(Screen::load(&c.node, transfers, None).unwrap()));
    let file = c.node.search(None, "One", 1, 0).unwrap().hits.remove(0).file;
    let query = metadata::shown(&file).into_iter().find(|m| m.name == "artist").unwrap().query.unwrap();
    c.handle(Event::SearchValue(query.clone()), &ui);
    let (generation, loc, cache, _, _) = reads.try_recv().unwrap();
    assert_eq!(loc.page, Page::Library);
    assert_eq!(loc.query, query);
    assert_eq!(loc.remote, None);
    let screen = Screen::load(&c.node, loc, cache).unwrap();
    c.handle(Event::Loaded(generation, Ok(Box::new(screen))), &ui);
    let screen = c.current.as_ref().unwrap();
    assert_eq!(screen.location.page, Page::Library);
    assert_eq!(screen.rows.len(), 2);
    assert!(reads.try_recv().is_err());
}

#[test]
fn related_menu_copies_one_exact_link_in_either_direction_and_full_metadata() {
    use serde_json::{json, Value};
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(&dir.path().join("profile"));
    let ui = TestUi::default();
    c.relationships = metadata::reader(c.node.clone(), c.bus.clone());
    c.node.generate_key("demo", None).unwrap();
    let add = |index: &str, name: &str, fields: Value| {
        let path = dir.path().join(name);
        std::fs::write(&path, name).unwrap();
        c.node.add_files(index, &[path], fields.as_object().unwrap()).unwrap();
    };
    let source = c.node.create_index("Recordings").unwrap().id;
    let people = c.node.create_index("People").unwrap().id;
    add(&people, "Mara", json!({}));
    add(&people, "Sam", json!({}));
    let root = c.node.publish(&people, "demo", None).unwrap().index_id;
    let mara = nova_core::url(&root, Some(1));
    let sam = nova_core::url(&root, Some(2));
    let mut cfg = c.node.index_config(&source).unwrap();
    cfg.schema = serde_json::from_value(json!({"by":"reference"})).unwrap();
    cfg.semantics =
        serde_json::from_value(json!({"properties":{"by":{"iri":"dct:creator","label":"Artist"}}})).unwrap();
    c.node.configure(&source, &cfg).unwrap();
    add(&source, "Seaside", json!({"by":[mara,sam]}));
    let album = c.node.publish(&source, "demo", None).unwrap().index_id;
    let recording = nova_core::url(&album, Some(1));
    let read = || serde_json::from_str::<Value>(&ui.copied.borrow()).unwrap();
    for (query, property, displayed) in [("Seaside", "Artist", "Mara"), ("Mara", "Referenced by", "Seaside  ·  Artist")]
    {
        let screen =
            Screen::load(&c.node, Location { page: Page::Library, query: query.into(), ..Default::default() }, None)
                .unwrap();
        c.present(&ui, Box::new(screen));
        c.handle(Event::Select(Some(0)), &ui);
        let id = c.detail.as_ref().unwrap().borrow().id;
        loop {
            let event = events.recv_timeout(Duration::from_secs(6)).unwrap();
            let done = matches!(&event, Event::Relationships(i, Some(_), _) if *i == id);
            c.handle(event, &ui);
            if done {
                break;
            }
        }
        let rows = c.detail.as_ref().unwrap().borrow().fields(crate::detail::Tab::Related);
        let row = rows.iter().find(|r| r.name == property && r.value == displayed).expect("human-readable link");
        assert_eq!(row.property, "http://purl.org/dc/terms/creator");
        assert!(row.acts(false, id).contains(&metadata::Act::Relationship(id)));
        c.handle(row.relationship(id), &ui);
        assert_eq!(read(), json!([{"@id":recording,"http://purl.org/dc/terms/creator":[{"@id":mara}]}]));
        c.handle(Event::CopyMetadata(id, metadata::Export::Full), &ui);
        let full = read();
        assert_eq!(full[0]["@id"], if query == "Mara" { mara.as_str() } else { recording.as_str() });
        c.handle(row.relationship(id + 1), &ui);
        assert_eq!(read(), full);
    }
}

#[test]
fn cli_progress_tracks_bytes_in_index_transfers_and_folder_tree() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, queue) = setup(dir.path());
    let ui = TestUi::default();
    let folder = dir.path().join("Weights");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("card"), [0]).unwrap();
    std::fs::write(folder.join("weights"), [0; 9999]).unwrap();
    let index = c.node.create_index("Sample").unwrap();
    c.node.add_files(&index.id, &[folder], &Default::default()).unwrap();
    let loc = Location { page: Page::Index(index.id), ..Default::default() };
    let screen = Screen::load(&c.node, loc.clone(), None).unwrap();
    let hit = screen.rows[0].file.clone().unwrap();
    c.present(&ui, Box::new(screen));
    // Opening Transfers for the first time can create its history database.
    c.node.history_order().unwrap();
    let mut writer = nova_core::live::Reporter::start(c.node.directory(), &hit).unwrap();
    let mut progress = Progress {
        name: "weights".into(),
        via: "Nova pieces",
        done: 2499,
        total: 9999,
        position: 2,
        count: 2,
        blocks: None,
        folder: Some(nova_core::FolderProgress {
            id: 16,
            name: "Weights".into(),
            file: "weights".into(),
            done: 2500,
            total: 10000,
            beside: vec![],
        }),
    };
    writer.report(&progress);
    c.handle(Event::Tick, &ui);
    while queue.try_recv().is_err() {
        c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
    }
    for page in [loc.page.clone(), Page::Transfers, Page::Library] {
        let s = Screen::load(&c.node, Location { page, ..Default::default() }, None).unwrap();
        let row = &s.rows[0];
        assert_eq!(row.cells[PROGRESS], "25.0%");
        let mut tree = list_files(&c.node, &hit, None).unwrap();
        tree.set_root(row);
        assert_eq!(tree.bar(0).unwrap().label(), "25.0%");
    }
    let screen = Screen::load(&c.node, loc.clone(), None).unwrap();
    c.handle(Event::Loaded(c.generation, Ok(Box::new(screen))), &ui);
    progress.done = progress.total;
    progress.folder.as_mut().unwrap().done = 10000;
    writer.report(&progress);
    c.handle(Event::Tick, &ui);
    while c.current.as_ref().unwrap().rows[0].cells[PROGRESS] != "100.0%" {
        c.handle(events.recv_timeout(Duration::from_secs(5)).unwrap(), &ui);
    }
    assert!(queue.try_recv().is_err(), "a byte update should not repeat the search");
    drop(writer);
    assert!(nova_core::live::downloads(c.node.directory()).is_empty());
    assert_eq!(Screen::load(&c.node, loc, None).unwrap().rows[0].cells[PROGRESS], "");
}

#[test]
fn fork_index_from_followed_details_opens_a_new_draft() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(dir.path());
    let ui = TestUi::default();
    c.node.generate_key("main", None).unwrap();
    let own = c.node.create_index("Mine").unwrap().id;
    let version = c.node.publish(&own, "main", None).unwrap();
    c.node.follow_for_replication(&version.id, Some(&version.signer)).unwrap();
    let screen = Screen::load(&c.node, Location { page: Page::Library, ..Default::default() }, None).unwrap();
    c.target = screen.location.clone();
    c.present(&ui, Box::new(screen));
    visit(&ui, |_, s| {
        assert!(!s.fields(0).iter().any(|f| matches!(f, Field::Buttons(b) if b.contains(&"Fork index"))));
        false
    });
    c.index_details(&ui, own);
    visit(&ui, |ui, s| {
        assert!(s
            .fields(0)
            .iter()
            .any(|f| matches!(f, Field::Buttons(b) if b.ends_with(&["Fork index",Action::Unfollow.label()]))));
        s.press(ui, 0, "Fork index");
        assert!(!s.done());
        s.press(ui, 0, "Fork index");
        assert!(s.done());
        false
    });
    ui.answers.borrow_mut().extend([None, form(&["Independent"]), form(&["", ""])]);
    c.index_details(&ui, version.index_id.clone());
    while !c.active.is_empty() {
        c.handle(events.recv_timeout(Duration::from_secs(20)).unwrap(), &ui);
    }
    assert_eq!(ui.alerts.get(), 0);
    let draft = c.node.indexes().unwrap().into_iter().find(|i| i.name == "Independent").unwrap();
    assert!(draft.published.is_none());
    assert_eq!(c.target.page, Page::Index(draft.id));
    assert_eq!(c.node.followed().unwrap()[0].index_id, version.index_id);
}

#[test]
fn peer_tab_follows_the_selected_file_and_rejects_stale_updates() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(&dir.path().join("owner"));
    let ui = TestUi::default();
    let id = c.node.create_index("Files").unwrap().id;
    let files = ["first.txt", "second.txt"].map(|name| {
        let path = dir.path().join(name);
        std::fs::write(&path, name).unwrap();
        path
    });
    c.node.add_files(&id, &files, &Default::default()).unwrap();
    let loc = Location { page: Page::Index(id), ..Default::default() };
    c.present(&ui, Box::new(Screen::load(&c.node, loc, None).unwrap()));
    let hit = c.current.as_ref().unwrap().rows[0].file.clone().unwrap();
    let server = c.node.serve_direct().unwrap();
    let mut reader = Nova::open(dir.path().join("reader")).unwrap();
    reader.set_peers(vec![(std::net::Ipv4Addr::LOCALHOST, server.port).into()]);
    reader.download(&hit, &[], Some(&dir.path().join("out")), |_| {}).unwrap();
    let read = || loop {
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        if matches!(event, Event::ItemActivity(..)) {
            break event;
        }
    };
    c.handle(Event::Select(Some(0)), &ui);
    c.handle(read(), &ui);
    {
        let detail = c.detail.as_ref().unwrap().borrow();
        let [peer] = &detail.peers[..] else { panic!("{:?}", detail.peers) };
        assert_eq!(peer.cells[1..4], ["Nova".to_owned(), format!("{}…", &peer.copy[..16]), "0 B/s".into()]);
        assert_ne!(peer.cells[4], "0 B/s");
    }
    c.refresh_activity();
    let stale = read();
    c.handle(Event::Select(Some(1)), &ui);
    c.handle(stale, &ui);
    assert!(c.detail.as_ref().unwrap().borrow().peers.is_empty());
    c.handle(read(), &ui);
    let detail = c.detail.as_ref().unwrap().borrow();
    assert!(detail.has(Tab::Peers) && detail.peers.is_empty());
    assert_eq!(detail.note(crate::detail::Chosen::default().choose(&detail, Tab::Peers)), "");
}

#[test]
fn interrupted_folder_tracks_files_finished_by_later_downloads() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, events, _queue) = setup(&dir.path().join("profile"));
    let ui = TestUi::default();
    let index = c.node.create_index("Music").unwrap();
    let album = dir.path().join("Album");
    std::fs::create_dir_all(album.join("Disc")).unwrap();
    for (name, size) in [("Disc/a", 34), ("Disc/b", 66)] {
        std::fs::write(album.join(name), vec![1; size]).unwrap();
    }
    c.node.add_files(&index.id, &[album], &Default::default()).unwrap();
    let hit = c.node.file(&index.id, 1).unwrap();
    let out = dir.path().join("out");
    let item = Queued::new(&hit, &[], Some(&out));
    let cancel = DownloadCancel::new();
    let stopped = c.node.download_queued(
        &item,
        &cancel,
        |_, pending| {
            if pending.len() == 1 {
                return Err("Stopped".into());
            }
            Ok(nova_core::Turn::new(0, cancel.clone()))
        },
        |_| {},
        |_, _| {},
    );
    assert_eq!(stopped.unwrap_err(), "Stopped");
    let select = |c: &mut Controller| {
        let page = Location { page: Page::Transfers, ..Default::default() };
        let screen = Screen::load(&c.node, page, None).unwrap();
        let at = screen.rows.iter().position(|r| r.folder_id == Some(item.id)).unwrap();
        c.present(&ui, Box::new(screen));
        c.handle(Event::Select(Some(at)), &ui);
        while c.detail.as_ref().unwrap().borrow().loading() {
            c.handle(events.recv_timeout(Duration::from_secs(10)).unwrap(), &ui);
        }
        let row = &c.current.as_ref().unwrap().rows[at];
        let detail = c.detail.as_ref().unwrap().borrow();
        let tree = detail.tree().unwrap();
        (row.cell(1).to_owned(), row.progress_bar().unwrap().label(), tree.bar(0).unwrap().label())
    };
    let check = |(status, top, files): (String, String, String), expected, percent| {
        assert_eq!((status.as_str(), top.as_str(), files.as_str()), (expected, percent, percent));
    };
    check(select(&mut c), "Interrupted", "34.0%");
    // Downloading the missing member elsewhere must not complete this folder.
    let other = dir.path().join("other");
    c.node.download(&hit, &["Disc/b".into()], Some(&other), |_| {}).unwrap();
    c.folders.clear();
    c.detail = None;
    check(select(&mut c), "Interrupted", "34.0%");
    c.node.download(&hit, &["Disc/b".into()], Some(&out), |_| {}).unwrap();
    c.folders.clear();
    c.detail = None;
    check(select(&mut c), "Complete", "100.0%");
    // A later copy must not hide the earlier one.
    c.node.download(&hit, &["Disc/a".into()], Some(&other), |_| {}).unwrap();
    c.folders.clear();
    c.detail = None;
    check(select(&mut c), "Complete", "100.0%");
}

#[test]
fn empty_library_highlights_follow_and_keeps_create_in_the_sidebar() {
    let dir = tempfile::tempdir().unwrap();
    let (c, _, _) = setup(dir.path());
    let screen = Screen::load(&c.node, Location::default(), None).unwrap();
    assert!(screen.show_empty_state());
    assert_eq!(screen.primary(), Some(Action::Follow));
    assert!(!screen.buttons.contains(&Action::Create));
    assert!(screen.catalog.navigation().iter().any(|(item, _)| item.page() == Some(&Page::Create)));
}

#[test]
fn follow_validates_the_format_without_contacting_peers() {
    let id = "aB09".repeat(16);
    assert_eq!(follow_warning(""), "");
    assert_eq!(follow_warning(&format!(" \t{id}\r\n")), "");
    assert_eq!(follow_warning(&nova_core::url(&id, None)), "");
    assert_eq!(follow_warning(&nova_core::version_url(&id, 1)), "");
    assert!(follow_warning(&id[..63]).contains("64"));
    assert!(follow_warning(&"z".repeat(64)).contains("hexadecimal"));
    assert!(follow_warning("nova:index:123").contains("link"));
    assert!(follow_warning("nova-invite-abc").contains("invite"));
}

#[test]
fn edit_columns_keeps_query_order_and_layout_separate_across_pages() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, _events, reads) = setup(&dir.path().join("profile"));
    let ui = TestUi::default();
    let id = c.node.create_index("Recordings").unwrap().id;
    let other = c.node.create_index("Elsewhere").unwrap().id;
    let file = dir.path().join("summer.txt");
    std::fs::write(&file, "abcd").unwrap();
    let fields = serde_json::json!({"year": 2024, "genre": "Blues"});
    c.node.add_files(&id, std::slice::from_ref(&file), fields.as_object().unwrap()).unwrap();
    c.node.add_files(&other, &[file], serde_json::json!({"other_field": true}).as_object().unwrap()).unwrap();
    let page = Page::Index(id.clone());
    let location = Location { page: page.clone(), query: "summer".into(), ..Default::default() };
    let answer = |c: &mut Controller| {
        let (generation, location, cache, _, _) = reads.try_iter().last().unwrap();
        assert_eq!(location.query, "summer");
        let screen = Screen::load(&c.node, location, cache).unwrap();
        c.handle(Event::Loaded(generation, Ok(Box::new(screen))), &ui);
    };
    let show = |c: &mut Controller, loc| {
        c.present(&ui, Box::new(Screen::load(&c.node, loc, None).unwrap()));
    };
    let titles =
        |c: &Controller| c.current.as_ref().unwrap().columns.iter().map(|h| h.title.clone()).collect::<Vec<_>>();
    show(&mut c, location.clone());
    crate::layout::save(c.node.directory(), 269);
    crate::layout::save_preview(c.node.directory(), 500);
    ui.columns.replace(Some(Box::new(|mut picker| {
        assert_eq!(picker.rows().len(), 7, "only this index's metadata");
        assert_eq!(picker.headings[2], "Local field");
        picker.check(1, false);
        picker.check(2, false);
        picker.check(3, false);
        picker.check(5, true);
        picker.check(6, true);
        let at = picker.action(0, Some(6));
        picker.action(0, at);
        Some(picker.selected())
    })));
    c.handle(Event::Run(Action::EditColumns, Some(0)), &ui);
    answer(&mut c);
    assert_eq!(titles(&c), ["Name", "year", "Progress", "genre"]);
    assert_eq!(c.current.as_ref().unwrap().rows[0].metrics, ["2024", "Blues"]);
    c.handle(Event::Sort(2), &ui);
    assert_eq!(c.target.sort.unwrap().column, PROGRESS);
    answer(&mut c);
    c.handle(Event::Sort(3), &ui);
    answer(&mut c);
    assert_eq!(c.target.sort.unwrap().column, 6);
    ui.columns.replace(Some(Box::new(|mut picker| {
        let at = picker.action(0, Some(3));
        picker.action(0, at);
        Some(picker.selected())
    })));
    c.handle(Event::Run(Action::EditColumns, None), &ui);
    answer(&mut c);
    assert_eq!(titles(&c), ["Name", "genre", "year", "Progress"]);
    assert_eq!(c.target.sort.unwrap().column, 5, "genre remains sorted");
    ui.columns.replace(Some(Box::new(|mut picker| {
        picker.check(1, false);
        Some(picker.selected())
    })));
    c.handle(Event::Run(Action::EditColumns, None), &ui);
    answer(&mut c);
    assert!(c.target.sort.is_none());
    let saved = titles(&c);
    ui.columns.replace(Some(Box::new(|mut picker| {
        picker.action(2, None);
        None
    })));
    c.handle(Event::Run(Action::EditColumns, None), &ui);
    assert!(reads.try_recv().is_err(), "cancel leaves the list alone");
    show(&mut c, Location::default());
    assert_eq!(titles(&c), ["Name", "Index", "Size", "Source", "Progress"]);
    let all = Picker::read(&c.node, &c.current.as_ref().unwrap().catalog, &Page::Library).unwrap();
    assert!(all.rows().any(|r| r.cells[0] == "other_field"));
    for other in [Page::Index(other), Page::Peers, Page::Transfers, Page::Follow, Page::Create] {
        show(&mut c, Location { page: other, ..Default::default() });
        if !c.target.page.files() {
            c.handle(Event::Run(Action::EditColumns, None), &ui);
        }
        assert!(!titles(&c).contains(&"year".to_string()));
    }
    crate::layout::save(c.node.directory(), 270);
    show(&mut c, location);
    assert_eq!(titles(&c), saved);
    assert_eq!(crate::layout::load_preview(c.node.directory()), 500);
    ui.columns.replace(Some(Box::new(|mut picker| {
        picker.action(2, None);
        Some(picker.selected())
    })));
    c.handle(Event::Run(Action::EditColumns, None), &ui);
    answer(&mut c);
    assert_eq!(titles(&c), ["Name", "Added", "Size", "Source", "Progress"]);
    assert!(crate::layout::columns(c.node.directory()).is_empty());
    assert_eq!(crate::layout::load(c.node.directory()), 270);
    assert_eq!(ui.alerts.get(), 0);
}

#[test]
fn metadata_columns_cover_later_pages_and_fields_outside_a_filter() {
    let dir = tempfile::tempdir().unwrap();
    let (c, _events, _reads) = setup(&dir.path().join("profile"));
    let count = crate::rows::WHOLE + 20;
    let id = many(&c.node, dir.path(), count);
    let values = serde_json::json!({"last_only": "Here"});
    c.node.set_fields(&id, count as u64, values.as_object().unwrap().clone()).unwrap();
    let page = Page::Index(id.clone());
    let filtered = Location { page: page.clone(), query: "id=1".into(), ..Default::default() };
    let first = Screen::load(&c.node, filtered, None).unwrap();
    assert_eq!(first.rows.len(), 1);
    let mut picker = Picker::read(&c.node, &first.catalog, &page).unwrap();
    picker.filter("last_only");
    assert_eq!(picker.rows().len(), 1);
    picker.check(0, true);
    crate::layout::save_columns(c.node.directory(), Some(&id), picker.selected()).unwrap();
    let location = Location { page, ..Default::default() };
    let first = Screen::load(&c.node, location.clone(), None).unwrap();
    assert!(first.more);
    assert_eq!(first.rows[0].cell(5), "");
    let whole = Screen::list(&c.node, &location, &first.catalog, 0, &|| false, &Default::default()).unwrap().unwrap();
    assert!(whole.rows.is_long());
    assert_eq!(whole.rows.selected_rows(&[count - 1]).unwrap()[0].cell(5), "Here");
    let sorted = Location { sort: Some(Sort { column: 5, descending: true }), ..location };
    let list = Screen::load(&c.node, sorted, None).unwrap();
    assert_eq!(list.rows[0].cell(5), "Here");
    assert_eq!(list.rows[0].file.as_ref().unwrap().file.id, count as u64);
}
