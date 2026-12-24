use super::*;
use crate::menu::{Command, BAR, TRAY};
use glib::translate::{from_glib_full, ToGlibPtr};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

fn popup(
    window: &gtk::Window,
    bus: &Bus,
    commands: &[Command],
    accel: Option<&gtk::AccelGroup>,
    hide: &gtk::MenuItem,
    checks: &Rc<Checks>,
) -> gtk::Menu {
    let menu = gtk::Menu::new();
    for &cmd in commands {
        if cmd == Command::Separator {
            menu.append(&gtk::SeparatorMenuItem::new());
            continue;
        }
        if cmd == Command::Hide {
            menu.append(hide);
            continue;
        }
        let label = cmd.label().replace('&', "_");
        let page = cmd.page().filter(|_| accel.is_some());
        let item = if let Some(page) = &page {
            let item = gtk::CheckMenuItem::with_mnemonic(&label);
            checks.items.borrow_mut().push((page.clone(), item.clone()));
            item.upcast()
        } else {
            gtk::MenuItem::with_mnemonic(&label)
        };
        if let Some((group, shortcut)) = accel.zip(cmd.shortcut()) {
            let key = shortcut.replace("Ctrl+", "<Control>").replace(',', "comma");
            let (key, mods) = gtk::accelerator_parse(&key);
            item.add_accelerator("activate", group, key, mods, gtk::AccelFlags::VISIBLE);
        }
        let weak = window.downgrade();
        let channel = bus.clone();
        let from_tray = accel.is_none();
        let marks = checks.clone();
        item.connect_activate(move |_| {
            if page.is_some() {
                if marks.busy.get() {
                    return;
                }
                // GTK has switched the check mark. Only another page moves it.
                marks.update();
            }
            let Some(window) = weak.upgrade() else { return };
            if from_tray && cmd != Command::Quit {
                window.present();
            }
            if let Some(event) = cmd.event() {
                channel.send(event);
            }
        });
        menu.append(&item);
    }
    menu.show_all();
    menu
}

/// The check mark beside the current page.
#[derive(Default)]
pub(super) struct Checks {
    items: RefCell<Vec<(Page, gtk::CheckMenuItem)>>,
    page: RefCell<Page>,
    /// Changing a check mark counts as a press of its item.
    busy: Cell<bool>,
}

impl Checks {
    fn update(&self) {
        self.busy.set(true);
        for (page, item) in &*self.items.borrow() {
            item.set_active(*page == *self.page.borrow());
        }
        self.busy.set(false);
    }

    pub fn show(&self, page: &Page) {
        self.page.replace(page.clone());
        self.update();
    }
}

pub(super) fn install(
    window: &gtk::Window,
    bus: &Bus,
    icon: &gtk::gdk_pixbuf::Pixbuf,
) -> (gtk::MenuBar, Rc<Checks>, Option<glib::Object>) {
    let checks = Rc::<Checks>::default();
    let hide = gtk::MenuItem::with_mnemonic(&Command::Hide.label().replace('&', "_"));
    hide.set_sensitive(false);
    let weak = window.downgrade();
    hide.connect_activate(move |item| {
        if let Some(window) = weak.upgrade().filter(|_| item.is_sensitive()) {
            window.hide();
        }
    });
    let bar = gtk::MenuBar::new();
    let group = gtk::AccelGroup::new();
    window.add_accel_group(&group);
    for &(label, commands) in BAR {
        let heading = gtk::MenuItem::with_mnemonic(&label.replace('&', "_"));
        let menu = popup(window, bus, commands, Some(&group), &hide, &checks);
        heading.set_submenu(Some(&menu));
        bar.append(&heading);
    }
    // GtkStatusIcon is outside gtk-rs. Adopt its initial reference.
    let tray = gdk::Display::default().filter(|display| display.type_().name() == "GdkX11Display").map(|_| {
        let icon: glib::Object =
            unsafe { from_glib_full(gtk::ffi::gtk_status_icon_new_from_pixbuf(icon.to_glib_none().0).cast()) };
        icon.set_property("tooltip-text", "Nova");
        icon.set_property("title", "Nova");
        let weak = window.downgrade();
        icon.connect_local("activate", false, move |_| {
            if let Some(window) = weak.upgrade() {
                window.present();
            }
            None
        });
        let menu = popup(window, bus, TRAY, None, &hide, &checks);
        icon.connect_local("popup-menu", false, move |args| {
            menu.popup_easy(args[1].get::<u32>().unwrap_or_default(), args[2].get::<u32>().unwrap_or_default());
            None
        });
        let item = hide.clone();
        let weak = window.downgrade();
        let update = move |icon: &glib::Object| {
            let present = icon.property::<bool>("embedded");
            let lost = item.is_sensitive() && !present;
            item.set_sensitive(present);
            if lost {
                if let Some(w) = weak.upgrade().filter(|w| !WidgetExt::is_visible(w)) {
                    w.present();
                }
            }
        };
        update(&icon);
        icon.connect_notify_local(Some("embedded"), move |icon, _| update(icon));
        icon
    });
    let channel = bus.clone();
    let shown = tray.is_some();
    window.connect_delete_event(move |window, _| {
        if shown && hide.is_sensitive() {
            window.hide();
        } else {
            channel.send(Event::Quit);
        }
        glib::Propagation::Stop
    });
    (bar, checks, tray)
}

/// The first Nova of a profile. Starting it again brings its window back.
pub(super) struct Running(Option<UnixListener>);

impl Running {
    /// None when another one runs. The message is a link for it to open, or empty to only show itself.
    pub fn find(profile: &Path, message: &str) -> Option<Self> {
        let mut hash = DefaultHasher::new();
        std::path::absolute(profile).as_deref().unwrap_or(profile).hash(&mut hash);
        let path = glib::user_runtime_dir().join(format!("nova-{:016x}.sock", hash.finish()));
        if let Ok(mut other) = UnixStream::connect(&path) {
            let _ = other.write_all(message.as_bytes());
            return None;
        }
        // Left behind by a Nova that did not exit normally.
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).ok().filter(|l| l.set_nonblocking(true).is_ok());
        Some(Self(listener))
    }

    pub fn listen(self, window: &gtk::Window, bus: Bus) {
        let Some(listener) = self.0 else { return };
        let window = window.downgrade();
        glib::unix_fd_add_local(listener.as_raw_fd(), glib::IOCondition::IN, move |_, _| {
            while let Ok((other, _)) = listener.accept() {
                let mut message = String::new();
                let _ = other.set_read_timeout(Some(std::time::Duration::from_millis(500)));
                let read = other.take(crate::system::LONGEST as u64).read_to_string(&mut message);
                if message == crate::system::BACKGROUND {
                    continue;
                }
                if let Some(window) = window.upgrade() {
                    window.present();
                }
                if read.is_ok_and(|n| n > 0) {
                    bus.send(Event::Open(message));
                }
            }
            glib::ControlFlow::Continue
        });
    }
}
