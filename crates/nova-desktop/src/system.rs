//! What the system does with Nova: it opens links and torrents with it and can launch it at login. Nova has no
//! installer, so it registers itself for the user.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Links are shorter. Anything can be in one, since any website can have it opened. A magnet link can name many
/// trackers.
pub const LONGEST: usize = 16 * 1024;
const LONGEST_URL: usize = 1000;
pub const BACKGROUND: &str = "--background";

pub const LAUNCH: &str = if cfg!(windows) { "Launch when Windows starts" } else { "Launch when you log in" };

pub const HOMEPAGE: &str = "https://tensorworks.net/labs/nova";

pub fn open_homepage() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        gtk::show_uri_on_window(None::<&gtk::Window>, HOMEPAGE, 0).map_err(|e| e.to_string())
    }
    #[cfg(target_os = "macos")]
    {
        if std::process::Command::new("/usr/bin/open").arg(HOMEPAGE).status().map_err(|e| e.to_string())?.success() {
            Ok(())
        } else {
            Err("Could not open the default browser.".into())
        }
    }
    #[cfg(windows)]
    {
        use std::ptr::{null, null_mut};
        use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
        let url: Vec<u16> = HOMEPAGE.encode_utf16().chain([0]).collect();
        // SAFETY: the URL is a fixed, NUL-terminated string valid throughout the call.
        let result = unsafe { ShellExecuteW(null_mut(), null(), url.as_ptr(), null(), null(), SW_SHOWNORMAL) };
        if result as isize > 32 {
            Ok(())
        } else {
            Err("Could not open the default browser.".into())
        }
    }
}

fn argument() -> Option<String> {
    std::env::args_os().nth(1)?.into_string().ok()
}

fn has_scheme(text: &str, scheme: &str) -> bool {
    text.get(..scheme.len()).is_some_and(|start| start.eq_ignore_ascii_case(scheme))
}

pub fn is_magnet(text: &str) -> bool {
    has_scheme(text, "magnet:")
}

/// Whether this is a magnet link or the path of a torrent file.
pub fn is_torrent(text: &str) -> bool {
    is_magnet(text) || (!has_scheme(text, "nova:") && is_torrent_file(Path::new(text)))
}

fn is_torrent_file(path: &Path) -> bool {
    path.extension().is_some_and(|kind| kind.eq_ignore_ascii_case("torrent"))
}

/// What Nova is asked to open: one of its links, a magnet link or the full path of a torrent file. None if it is
/// something else.
pub fn opened(text: &str) -> Option<String> {
    if text.starts_with("nova:") {
        return Some(text.to_owned()).filter(|text| text.len() <= LONGEST_URL);
    }
    if is_magnet(text) {
        return Some(text.to_owned()).filter(|text| text.len() <= LONGEST);
    }
    #[cfg(target_os = "linux")]
    let path = if has_scheme(text, "file:") {
        gtk::prelude::FileExt::path(&gtk::gio::File::for_uri(text))?
    } else {
        text.into()
    };
    #[cfg(not(target_os = "linux"))]
    let path = PathBuf::from(text);
    let path = Some(path).filter(|path| is_torrent_file(path))?;
    // Another Nova that is running can be in another folder.
    let path = std::path::absolute(path).ok()?.into_os_string().into_string().ok()?;
    Some(path).filter(|path| path.len() <= LONGEST)
}

/// What the system started Nova to open.
pub fn link() -> Option<String> {
    argument().and_then(|text| opened(&text))
}

/// Whether Nova was launched at login, which does not bring up its window.
pub fn in_background() -> bool {
    argument().as_deref() == Some(BACKGROUND)
}

fn exe() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| e.to_string())
}

/// What the system can open with Nova.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Nova,
    Magnet,
    Torrent,
}

impl Kind {
    pub const ALL: [Self; 3] = [Self::Nova, Self::Magnet, Self::Torrent];

    pub fn label(self) -> &'static str {
        match self {
            Self::Nova => "Open nova: links",
            Self::Magnet => "Open magnet links",
            Self::Torrent => "Open .torrent files",
        }
    }
}

const FILE: &str = "system.json";

/// What Nova remembers, as the system does not.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Choices {
    /// What Nova was told not to open.
    declined: BTreeSet<Kind>,
    /// What opened these before Nova did.
    before: BTreeMap<Kind, String>,
}

impl Choices {
    fn read(profile: &Path) -> Self {
        let bytes = std::fs::read(profile.join(FILE)).ok();
        bytes.and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
    }

    fn write(&self, profile: &Path) -> Result<(), String> {
        let text = serde_json::to_string(self).map_err(|e| e.to_string())?;
        std::fs::write(profile.join(FILE), text).map_err(|e| format!("{FILE}: {e}"))
    }
}

/// Whether the system opens these with Nova.
pub fn opens(kind: Kind, profile: &Path) -> bool {
    !Choices::read(profile).declined.contains(&kind) && platform::opens(kind)
}

/// Have the system open these with Nova, or with what it used before.
pub fn set_opens(kind: Kind, on: bool, profile: &Path) -> Result<(), String> {
    let mut choices = Choices::read(profile);
    if on {
        choices.declined.remove(&kind);
        if let Some(other) = platform::current(kind).filter(|_| !platform::opens(kind)) {
            choices.before.insert(kind, other);
        }
        choices.write(profile)?;
        platform::claim(kind, &exe()?)
    } else {
        choices.declined.insert(kind);
        let before = choices.before.remove(&kind);
        choices.write(profile)?;
        platform::release(kind, before.as_deref())
    }
}

/// Have the system open links with this copy of Nova, unless another program does or the user turned it off. If one
/// launches at login or opens torrents, it is this one from now on.
pub fn register() {
    // A profile elsewhere is not the one that a link should open.
    if std::env::var_os("NOVA_DATA_DIR").is_some() {
        return;
    }
    let Ok(profile) = nova_core::data_dir() else { return };
    std::thread::spawn(move || {
        let register = |exe: PathBuf| {
            platform::announce()?;
            for kind in Kind::ALL {
                let free = kind == Kind::Nova && platform::current(kind).is_none();
                if (free || platform::opens(kind)) && !Choices::read(&profile).declined.contains(&kind) {
                    platform::claim(kind, &exe)?;
                }
            }
            if launches() {
                platform::Login::new()?.set(Some(&exe))?;
            }
            Ok(())
        };
        if let Err(error) = exe().and_then(register) {
            eprintln!("Could not register Nova: {error}");
        }
    });
}

/// Whether the system opened something with Nova that the user turned off. There can be no other app for it.
#[cfg(target_os = "macos")]
pub fn is_declined(text: &str) -> bool {
    let kind = match text {
        _ if is_magnet(text) => Kind::Magnet,
        _ if is_torrent(text) => Kind::Torrent,
        _ => Kind::Nova,
    };
    nova_core::data_dir().is_ok_and(|profile| Choices::read(&profile).declined.contains(&kind))
}

/// Whether Nova launches at login. The system knows, as it has settings for this too.
pub fn launches() -> bool {
    platform::Login::new().is_ok_and(|login| login.on())
}

pub fn launch_at_login(on: bool) -> Result<(), String> {
    let exe = exe()?;
    platform::Login::new()?.set(on.then_some(&exe))
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use gtk::{gio, glib, prelude::*};
    use std::fs;

    fn mime(kind: Kind) -> &'static str {
        match kind {
            Kind::Nova => "x-scheme-handler/nova",
            Kind::Magnet => "x-scheme-handler/magnet",
            Kind::Torrent => "application/x-bittorrent",
        }
    }

    fn id() -> String {
        format!("{}.url.desktop", nova_core::APP_ID)
    }

    pub fn announce() -> Result<(), String> {
        Ok(())
    }

    /// The desktop entry that opens these.
    pub fn current(kind: Kind) -> Option<String> {
        gio::AppInfo::default_for_type(mime(kind), false)?.id().map(Into::into)
    }

    pub fn opens(kind: Kind) -> bool {
        current(kind) == Some(id())
    }

    /// Write the entry of Nova. It only lists what it opens, as desktops can choose it for the rest otherwise.
    fn list(exe: &Path, kinds: impl Iterator<Item = Kind>) -> Result<(PathBuf, bool), String> {
        let types: String = kinds.map(|kind| format!("{};", mime(kind))).collect();
        let file = glib::user_data_dir().join("applications").join(id());
        let changed = write(&file, &entry(exe, "%u", &format!("NoDisplay=true\nMimeType={types}"))?)?;
        Ok((file, changed))
    }

    pub fn claim(kind: Kind, exe: &Path) -> Result<(), String> {
        let (file, changed) = list(exe, Kind::ALL.into_iter().filter(|other| *other == kind || opens(*other)))?;
        if opens(kind) && !changed {
            return Ok(());
        }
        let app = gio::DesktopAppInfo::from_filename(&file).ok_or("The desktop entry was refused")?;
        app.set_as_default_for_type(mime(kind)).map_err(|e| e.to_string())
    }

    pub fn release(kind: Kind, before: Option<&str>) -> Result<(), String> {
        if !opens(kind) {
            return Ok(());
        }
        list(&exe()?, Kind::ALL.into_iter().filter(|other| *other != kind && opens(*other)))?;
        match before.and_then(gio::DesktopAppInfo::new) {
            Some(app) => app.set_as_default_for_type(mime(kind)).map_err(|e| e.to_string())?,
            None => gio::AppInfo::reset_type_associations(mime(kind)),
        }
        Ok(())
    }

    /// The file in which desktops look for what to launch at login.
    pub struct Login(PathBuf);

    impl Login {
        pub fn new() -> Result<Self, String> {
            Ok(Self(glib::user_config_dir().join("autostart").join(format!("{}.desktop", nova_core::APP_ID))))
        }

        pub fn on(&self) -> bool {
            // Desktops can turn an entry off without removing it.
            let off = |line: &str| matches!(line.trim(), "Hidden=true" | "X-GNOME-Autostart-enabled=false");
            fs::read_to_string(&self.0).is_ok_and(|text| !text.lines().any(off))
        }

        pub fn set(&self, exe: Option<&Path>) -> Result<(), String> {
            match exe {
                Some(exe) => write(&self.0, &entry(exe, BACKGROUND, "Comment=Share and find files")?).map(|_| ()),
                None => match fs::remove_file(&self.0) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                    _ => Ok(()),
                },
            }
        }
    }

    /// Whether the file had to change.
    fn write(file: &Path, text: &str) -> Result<bool, String> {
        if fs::read_to_string(file).is_ok_and(|old| old == text) {
            return Ok(false);
        }
        let folder = file.parent().ok_or("No folder")?;
        fs::create_dir_all(folder).and_then(|()| fs::write(file, text)).map_err(|e| e.to_string())?;
        Ok(true)
    }

    fn entry(exe: &Path, argument: &str, rest: &str) -> Result<String, String> {
        let exe = exe.to_str().ok_or("The path of Nova is not UTF-8")?;
        let mut path = String::new();
        for c in exe.chars() {
            // Escaped once for the quotes and once more as a value.
            match c {
                '"' | '`' | '$' => path.extend(["\\\\", c.encode_utf8(&mut [0; 4])]),
                '\\' => path.push_str("\\\\\\\\"),
                '%' => path.push_str("%%"),
                c => path.push(c),
            }
        }
        // Without a desktop environment, xdg-open does not understand quotes.
        if !exe.chars().all(|c| c.is_alphanumeric() || "/._-+".contains(c)) {
            path = format!("\"{path}\"");
        }
        Ok(format!("[Desktop Entry]\nType=Application\nName=Nova\nExec={path} {argument}\n{rest}\n"))
    }

    #[test]
    fn a_desktop_entry_starts_nova_from_any_folder() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["nova", "my nova", "\"nova\"", "$HOME", "`x`", "back\\slash"] {
            let exe = dir.path().join(name);
            fs::copy("/bin/true", &exe).unwrap();
            let file = dir.path().join("nova.desktop");
            write(&file, &entry(&exe, "%u", "").unwrap()).unwrap();
            let app = gio::DesktopAppInfo::from_filename(&file).unwrap_or_else(|| panic!("{name} was not found"));
            assert_eq!(app.name(), "Nova");
        }
    }

    #[test]
    fn launching_at_login_can_also_be_turned_off_in_the_desktop() {
        let dir = tempfile::tempdir().unwrap();
        let login = Login(dir.path().join("autostart/nova.desktop"));
        assert!(!login.on());
        login.set(None).unwrap();
        login.set(Some(Path::new("/opt/nova"))).unwrap();
        assert!(login.on());
        let text = fs::read_to_string(&login.0).unwrap();
        assert!(text.contains("\nExec=/opt/nova --background\n"), "{text}");
        for off in ["Hidden=true", "X-GNOME-Autostart-enabled=false"] {
            fs::write(&login.0, format!("{text}{off}\n")).unwrap();
            assert!(!login.on());
            login.set(Some(Path::new("/opt/nova"))).unwrap();
            assert!(login.on());
        }
        login.set(None).unwrap();
        assert!(!login.on() && !login.0.exists());
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use objc2::rc::Retained;
    use objc2_foundation::{NSArray, NSBundle, NSString, NSURL};
    use objc2_service_management::{SMAppService, SMAppServiceStatus};

    #[link(name = "CoreServices", kind = "framework")]
    extern "C" {
        /// Takes a CFURL, which is the same as an NSURL.
        fn LSRegisterURL(url: *const NSURL, update: u8) -> i32;
        // These take and return Core Foundation strings and arrays, which are the same as those of Foundation. What a
        // function with Copy in its name returns belongs to the caller.
        fn LSCopyDefaultHandlerForURLScheme(scheme: *const NSString) -> *mut NSString;
        fn LSSetDefaultHandlerForURLScheme(scheme: *const NSString, bundle: *const NSString) -> i32;
        fn LSCopyAllHandlersForURLScheme(scheme: *const NSString) -> *mut NSArray<NSString>;
        fn LSCopyDefaultRoleHandlerForContentType(kind: *const NSString, role: u32) -> *mut NSString;
        fn LSSetDefaultRoleHandlerForContentType(kind: *const NSString, role: u32, bundle: *const NSString) -> i32;
        fn LSCopyAllRoleHandlersForContentType(kind: *const NSString, role: u32) -> *mut NSArray<NSString>;
    }

    const ALL_ROLES: u32 = u32::MAX;

    /// The scheme of these links, or the type of these files.
    fn names(kind: Kind) -> (Retained<NSString>, bool) {
        match kind {
            Kind::Nova => (NSString::from_str("nova"), true),
            Kind::Magnet => (NSString::from_str("magnet"), true),
            Kind::Torrent => (NSString::from_str("org.bittorrent.torrent"), false),
        }
    }

    fn ours() -> Option<String> {
        NSBundle::mainBundle().bundleIdentifier().map(|id| id.to_string())
    }

    /// Nova outside of its app bundle, as after `cargo run`, has no place in the system.
    fn is_bundled() -> bool {
        NSBundle::mainBundle().bundleIdentifier().is_some()
    }

    /// The app that opens these.
    pub fn current(kind: Kind) -> Option<String> {
        let (name, is_scheme) = names(kind);
        // SAFETY: the name lives until the call returns, and the result is owned here.
        let id = unsafe {
            Retained::from_raw(if is_scheme {
                LSCopyDefaultHandlerForURLScheme(&*name)
            } else {
                LSCopyDefaultRoleHandlerForContentType(&*name, ALL_ROLES)
            })
        };
        id.map(|id| id.to_string())
    }

    /// The system does not keep the case of what it returns.
    pub fn opens(kind: Kind) -> bool {
        ours().zip(current(kind)).is_some_and(|(ours, current)| ours.eq_ignore_ascii_case(&current))
    }

    fn choose(kind: Kind, app: &str) -> Result<(), String> {
        let ((name, is_scheme), app) = (names(kind), NSString::from_str(app));
        // SAFETY: the names live until the call returns.
        let error = unsafe {
            if is_scheme {
                LSSetDefaultHandlerForURLScheme(&*name, &*app)
            } else {
                LSSetDefaultRoleHandlerForContentType(&*name, ALL_ROLES, &*app)
            }
        };
        if error == 0 {
            Ok(())
        } else {
            Err(format!("Launch Services error {error}"))
        }
    }

    pub fn claim(kind: Kind, _: &Path) -> Result<(), String> {
        let Some(ours) = ours().filter(|_| !opens(kind)) else { return Ok(()) };
        choose(kind, &ours)
    }

    /// Without another app for these, the system still opens Nova, which then does nothing with them.
    pub fn release(kind: Kind, before: Option<&str>) -> Result<(), String> {
        let Some(ours) = ours().filter(|_| opens(kind)) else { return Ok(()) };
        let (name, is_scheme) = names(kind);
        // SAFETY: as in `current`.
        let apps = unsafe {
            Retained::from_raw(if is_scheme {
                LSCopyAllHandlersForURLScheme(&*name)
            } else {
                LSCopyAllRoleHandlersForContentType(&*name, ALL_ROLES)
            })
        };
        let apps: Vec<_> = apps.iter().flat_map(|apps| apps.iter()).map(|app| app.to_string()).collect();
        let other = |app: &&String| !app.eq_ignore_ascii_case(&ours);
        let before = apps.iter().find(|app| before.is_some_and(|before| before.eq_ignore_ascii_case(app)));
        match before.or(apps.iter().find(other)) {
            Some(app) => choose(kind, app),
            None => Ok(()),
        }
    }

    /// The bundle says what it can open. This tells the system about this copy.
    pub fn announce() -> Result<(), String> {
        if !is_bundled() {
            return Ok(());
        }
        let url = NSBundle::mainBundle().bundleURL();
        // SAFETY: the URL lives until the call returns.
        match unsafe { LSRegisterURL(&*url, 1) } {
            0 => Ok(()),
            error => Err(format!("Launch Services error {error}")),
        }
    }

    /// What System Settings lists under Login Items.
    pub struct Login(());

    impl Login {
        pub fn new() -> Result<Self, String> {
            is_bundled().then_some(Self(())).ok_or_else(|| "Move Nova.app to Applications and start it there.".into())
        }

        pub fn on(&self) -> bool {
            // SAFETY: the service of the app itself has no requirements.
            unsafe { SMAppService::mainAppService().status() == SMAppServiceStatus::Enabled }
        }

        pub fn set(&self, exe: Option<&Path>) -> Result<(), String> {
            if exe.is_some() == self.on() {
                return Ok(());
            }
            // SAFETY: as above.
            unsafe {
                let service = SMAppService::mainAppService();
                let result = match exe {
                    Some(_) => service.registerAndReturnError(),
                    None => service.unregisterAndReturnError(),
                };
                if exe.is_some() && service.status() == SMAppServiceStatus::RequiresApproval {
                    SMAppService::openSystemSettingsLoginItems();
                    return Err("Allow Nova in System Settings > General > Login Items.".into());
                }
                result.map_err(|e| e.localizedDescription().to_string())
            }
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
        System::Registry::{
            RegDeleteKeyValueW, RegDeleteTreeW, RegGetValueW, RegSetKeyValueW, HKEY, HKEY_CURRENT_USER, REG_SZ,
            RRF_RT_REG_BINARY, RRF_RT_REG_SZ,
        },
        UI::{
            Shell::{
                AssocQueryStringW, SHChangeNotify, ShellExecuteW, ASSOCF_INIT_IGNOREUNKNOWN, ASSOCF_IS_PROTOCOL,
                ASSOCSTR_COMMAND, SHCNE_ASSOCCHANGED, SHCNF_IDLIST,
            },
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    };

    const CLASSES: &str = "Software\\Classes";
    const PROTOCOL: &str = "URL Protocol";
    const NOVA: &str = "URL:Nova index";
    /// Programs that the settings of Windows offer as the default for something.
    const PROGRAMS: &str = "Software\\RegisteredApplications";

    /// What opens a scheme or a kind of file. Windows has the program in a class of its own, and the scheme or the
    /// ending of the files leads to it.
    struct Handler {
        /// A scheme, or an ending with its dot.
        name: String,
        /// The class of Nova.
        class: String,
        title: &'static str,
        /// The name of Nova in the settings of Windows.
        program: String,
    }

    impl Handler {
        fn of(kind: Kind) -> Self {
            let (name, class, title) = match kind {
                Kind::Nova => ("nova", "Nova.Link", NOVA),
                Kind::Magnet => ("magnet", "Nova.Magnet", "URL:Magnet link"),
                Kind::Torrent => (".torrent", "Nova.Torrent", "Torrent file"),
            };
            Self { name: name.into(), class: class.into(), title, program: "Nova".into() }
        }

        fn is_scheme(&self) -> bool {
            !self.name.starts_with('.')
        }

        fn key(&self) -> String {
            format!("{CLASSES}\\{}", self.name)
        }

        fn command_key(class: &str) -> String {
            format!("{CLASSES}\\{class}\\shell\\open\\command")
        }

        fn capabilities(&self) -> String {
            format!("Software\\{}\\Capabilities", self.program)
        }

        /// The command with which Nova opens these, if it was registered.
        fn ours(&self) -> Option<String> {
            read(&Self::command_key(&self.class), "")
        }

        /// The command that Windows runs for these. It knows what the user chose in its settings.
        fn now(&self) -> Option<String> {
            let (name, mut text) = (wide(&self.name), [0u16; 2048]);
            let mut length = text.len() as u32;
            let flags = ASSOCF_INIT_IGNOREUNKNOWN | if self.is_scheme() { ASSOCF_IS_PROTOCOL } else { 0 };
            // SAFETY: the name ends with a zero, and the length is that of the buffer.
            let result = unsafe {
                AssocQueryStringW(flags, ASSOCSTR_COMMAND, name.as_ptr(), null(), text.as_mut_ptr(), &mut length)
            };
            let text = String::from_utf16_lossy(&text[..(length as usize).saturating_sub(1).min(text.len())]);
            Some(text).filter(|text| result == 0 && !text.is_empty())
        }

        /// Whether an earlier Nova registered this, which had no class of its own.
        fn is_from_before(&self) -> bool {
            self.title == NOVA && self.ours().is_none() && read(&self.key(), "").as_deref() == Some(NOVA)
        }

        fn is_ours(&self) -> bool {
            self.ours().is_some_and(|ours| self.now() == Some(ours))
        }

        /// What the entry of the user leads to: a command for a scheme, or the class of the files.
        fn entry(&self) -> Option<String> {
            let key = if self.is_scheme() { Self::command_key(&self.name) } else { self.key() };
            read(&key, "")
                .filter(|entry| !entry.is_empty() && *entry != self.class && Some(entry) != self.ours().as_ref())
        }

        fn point(&self, to: &str) -> Result<(), String> {
            if self.is_scheme() {
                write(&self.key(), PROTOCOL, "")?;
                write(&Self::command_key(&self.name), "", to)
            } else {
                write(&self.key(), "", to)
            }
        }

        fn claim(&self, exe: &Path) -> Result<(), String> {
            let command = format!("\"{}\" \"%1\"", exe.display());
            if self.is_ours() && self.ours().as_ref() == Some(&command) {
                return Ok(());
            }
            let class = format!("{CLASSES}\\{}", self.class);
            write(&class, "", self.title)?;
            write(&format!("{class}\\DefaultIcon"), "", &format!("\"{}\",0", exe.display()))?;
            write(&Self::command_key(&self.class), "", &command)?;
            let capabilities = self.capabilities();
            write(&capabilities, "ApplicationName", "Nova")?;
            write(&capabilities, "ApplicationDescription", "Share and find files")?;
            write(PROGRAMS, &self.program, &capabilities)?;
            if self.is_scheme() {
                write(&class, PROTOCOL, "")?;
                write(&format!("{capabilities}\\URLAssociations"), &self.name, &self.class)?;
                if read(&self.key(), "").is_none() {
                    write(&self.key(), "", self.title)?;
                }
                self.point(&command)?;
            } else {
                write(&format!("{capabilities}\\FileAssociations"), &self.name, &self.class)?;
                write(&format!("{}\\OpenWithProgids", self.key()), &self.class, "")?;
                self.point(&self.class)?;
            }
            changed();
            Ok(())
        }

        fn release(&self, before: Option<&str>) -> Result<(), String> {
            let ours = self.ours();
            let entry = if self.is_scheme() { Self::command_key(&self.name) } else { self.key() };
            let leads_here = read(&entry, "").is_some_and(|to| to == self.class || Some(to) == ours);
            let leads_here = leads_here || self.is_from_before();
            if leads_here {
                match before {
                    Some(before) => self.point(before)?,
                    None if self.is_scheme() => remove_tree(&self.key())?,
                    None => remove(&self.key(), "")?,
                }
            }
            if !self.is_scheme() {
                remove(&format!("{}\\OpenWithProgids", self.key()), &self.class)?;
            }
            remove(&format!("{}\\URLAssociations", self.capabilities()), &self.name)?;
            remove(&format!("{}\\FileAssociations", self.capabilities()), &self.name)?;
            remove_tree(&format!("{CLASSES}\\{}", self.class))?;
            changed();
            Ok(())
        }
    }

    /// Tell the desktop that other programs open something now.
    fn changed() {
        // SAFETY: this notification takes no items.
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, null(), null()) };
    }

    pub fn announce() -> Result<(), String> {
        Ok(())
    }

    pub fn current(kind: Kind) -> Option<String> {
        let handler = Handler::of(kind);
        if handler.is_from_before() {
            return None;
        }
        handler.entry().or_else(|| handler.now().filter(|_| kind == Kind::Nova && !handler.is_ours()))
    }

    pub fn opens(kind: Kind) -> bool {
        let handler = Handler::of(kind);
        handler.is_ours() || handler.is_from_before()
    }

    /// Only the user can replace a program that was chosen in the settings of Windows.
    pub fn claim(kind: Kind, exe: &Path) -> Result<(), String> {
        let handler = Handler::of(kind);
        handler.claim(exe)?;
        if handler.is_ours() {
            return Ok(());
        }
        let page = wide(&format!("ms-settings:defaultapps?registeredAppUser={}", handler.program));
        // SAFETY: the address ends with a zero.
        unsafe { ShellExecuteW(null_mut(), null(), page.as_ptr(), null(), null(), SW_SHOWNORMAL) };
        let what = match kind {
            Kind::Nova => "nova: links",
            Kind::Magnet => "magnet links",
            Kind::Torrent => ".torrent files",
        };
        Err(format!("Windows opens {what} with another program, and only you can change that. Choose Nova in the settings of Windows that just opened, then save again."))
    }

    pub fn release(kind: Kind, before: Option<&str>) -> Result<(), String> {
        Handler::of(kind).release(before)
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn read(key: &str, value: &str) -> Option<String> {
        read_in(HKEY_CURRENT_USER, key, value)
    }

    fn read_in(root: HKEY, key: &str, value: &str) -> Option<String> {
        let (mut text, key, value) = ([0u16; 2048], wide(key), wide(value));
        let mut bytes = size_of_val(&text) as u32;
        // SAFETY: the names end with a zero, and the size is that of the buffer.
        let status = unsafe {
            let data = text.as_mut_ptr().cast();
            RegGetValueW(root, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, null_mut(), data, &mut bytes)
        };
        (status == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&text[..(bytes as usize / 2).saturating_sub(1)]))
    }

    fn write(key: &str, value: &str, text: &str) -> Result<(), String> {
        let (key, value, text) = (wide(key), wide(value), wide(text));
        // SAFETY: the names end with a zero, and the size is that of the text.
        let status = unsafe {
            let data = text.as_ptr().cast();
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                REG_SZ,
                data,
                size_of_val(&text[..]) as u32,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(std::io::Error::from_raw_os_error(status as i32).to_string());
        }
        Ok(())
    }

    /// What Windows launches at login.
    pub struct Login {
        run: String,
        /// Where Task Manager and the Settings of Windows keep what the user turned off.
        approved: String,
    }

    impl Login {
        pub fn new() -> Result<Self, String> {
            Ok(Self::under("Software\\Microsoft\\Windows\\CurrentVersion"))
        }

        fn under(key: &str) -> Self {
            Self { run: format!("{key}\\Run"), approved: format!("{key}\\Explorer\\StartupApproved\\Run") }
        }

        pub fn on(&self) -> bool {
            let (mut state, key, value) = ([0u8; 32], wide(&self.approved), wide(nova_core::APP_ID));
            let mut bytes = size_of_val(&state) as u32;
            // SAFETY: the names end with a zero, and the size is that of the buffer.
            unsafe {
                let data = state.as_mut_ptr().cast();
                let (key, value) = (key.as_ptr(), value.as_ptr());
                RegGetValueW(HKEY_CURRENT_USER, key, value, RRF_RT_REG_BINARY, null_mut(), data, &mut bytes);
            }
            // An odd number says that it is off.
            state[0] % 2 == 0 && read(&self.run, nova_core::APP_ID).is_some()
        }

        pub fn set(&self, exe: Option<&Path>) -> Result<(), String> {
            match exe {
                Some(exe) => {
                    let command = format!("\"{}\" {BACKGROUND}", exe.display());
                    write(&self.run, nova_core::APP_ID, &command)?;
                }
                None => remove(&self.run, nova_core::APP_ID)?,
            }
            remove(&self.approved, nova_core::APP_ID)
        }
    }

    fn remove(key: &str, value: &str) -> Result<(), String> {
        let (key, value) = (wide(key), wide(value));
        // SAFETY: the names end with a zero.
        let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr()) };
        if !matches!(status, ERROR_SUCCESS | ERROR_FILE_NOT_FOUND) {
            return Err(std::io::Error::from_raw_os_error(status as i32).to_string());
        }
        Ok(())
    }

    fn remove_tree(key: &str) -> Result<(), String> {
        // SAFETY: the name ends with a zero.
        let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(key).as_ptr()) };
        if !matches!(status, ERROR_SUCCESS | ERROR_FILE_NOT_FOUND) {
            return Err(std::io::Error::from_raw_os_error(status as i32).to_string());
        }
        Ok(())
    }

    #[cfg(test)]
    struct Remove(String);

    #[cfg(test)]
    impl Drop for Remove {
        fn drop(&mut self) {
            _ = remove_tree(&self.0);
        }
    }

    #[test]
    fn launching_at_login_can_also_be_turned_off_in_windows() {
        use windows_sys::Win32::System::Registry::REG_BINARY;
        let key = format!("Software\\nova-test-login-{}", std::process::id());
        let _remove = Remove(key.clone());
        let login = Login::under(&key);
        let decide = |state: u8| {
            let (key, value, data) =
                (wide(&login.approved), wide(nova_core::APP_ID), [state, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]);
            // SAFETY: the names end with a zero, and the size is that of the data.
            let status = unsafe {
                let (key, value) = (key.as_ptr(), value.as_ptr());
                RegSetKeyValueW(HKEY_CURRENT_USER, key, value, REG_BINARY, data.as_ptr().cast(), data.len() as u32)
            };
            assert_eq!(status, ERROR_SUCCESS);
        };
        assert!(!login.on());
        login.set(None).unwrap();
        let exe = Path::new("C:\\Program Files\\nova.exe");
        login.set(Some(exe)).unwrap();
        assert!(login.on());
        let command = read(&login.run, nova_core::APP_ID).unwrap();
        assert_eq!(command, "\"C:\\Program Files\\nova.exe\" --background");
        decide(2);
        assert!(login.on());
        decide(3);
        assert!(!login.on());
        login.set(Some(exe)).unwrap();
        assert!(login.on());
        login.set(None).unwrap();
        assert!(!login.on());
    }

    /// Names that no program uses, which are gone after the test.
    #[cfg(test)]
    fn sample(name: &str) -> (Handler, Vec<Remove>) {
        let id = std::process::id();
        let (dot, name) = (if name.starts_with('.') { "." } else { "" }, name.trim_start_matches('.'));
        let handler = Handler {
            name: format!("{dot}novatest{name}{id}"),
            class: format!("NovaTest.{name}.{id}"),
            title: "URL:Test",
            program: format!("NovaTest{name}{id}"),
        };
        let class = format!("{CLASSES}\\{}", handler.class);
        let keys = [handler.key(), class, format!("Software\\{}", handler.program)];
        (handler, keys.map(Remove).into())
    }

    #[test]
    fn links_and_files_open_the_copy_that_ran_last() {
        for name in ["link", ".file"] {
            let (handler, _remove) = sample(name);
            assert!(!handler.is_ours() && handler.now().is_none() && handler.entry().is_none());
            for exe in ["C:\\Program Files\\Nova\\nova.exe", "D:\\Müsik\\nova.exe"] {
                handler.claim(Path::new(exe)).unwrap();
                assert_eq!(handler.now(), Some(format!("\"{exe}\" \"%1\"")), "{name}");
                assert!(handler.is_ours() && handler.entry().is_none());
            }
            assert_eq!(read(PROGRAMS, &handler.program), Some(handler.capabilities()));
            handler.release(None).unwrap();
            assert!(!handler.is_ours() && handler.now().is_none(), "{name}: {:?}", handler.now());
            remove(PROGRAMS, &handler.program).unwrap();
        }
    }

    #[test]
    fn links_of_an_earlier_nova_are_taken_over() {
        let (mut handler, _remove) = sample("before");
        handler.title = NOVA;
        write(&handler.key(), "", NOVA).unwrap();
        handler.point("\"C:\\old\\nova.exe\" \"%1\"").unwrap();
        assert!(handler.is_from_before() && !handler.is_ours());
        handler.claim(Path::new("C:\\nova.exe")).unwrap();
        assert!(!handler.is_from_before() && handler.is_ours());
        handler.release(None).unwrap();
        // Neither is it left behind when it is turned off right away.
        write(&handler.key(), "", NOVA).unwrap();
        handler.point("\"C:\\old\\nova.exe\" \"%1\"").unwrap();
        handler.release(None).unwrap();
        assert!(handler.now().is_none());
        remove(PROGRAMS, &handler.program).unwrap();
    }

    #[test]
    fn another_program_gets_its_links_and_files_back() {
        let exe = Path::new("C:\\nova.exe");
        let other = "\"C:\\other.exe\" \"%1\"";
        let (link, _remove) = sample("back");
        link.point(other).unwrap();
        assert_eq!((link.now().as_deref(), link.entry().as_deref()), (Some(other), Some(other)));
        link.claim(exe).unwrap();
        assert!(link.is_ours());
        link.release(Some(other)).unwrap();
        assert_eq!(link.now().as_deref(), Some(other));

        let (file, _remove) = sample(".back");
        let class = format!("NovaTest.other.{}", std::process::id());
        let _class = Remove(format!("{CLASSES}\\{class}"));
        write(&Handler::command_key(&class), "", other).unwrap();
        file.point(&class).unwrap();
        assert_eq!((file.now().as_deref(), file.entry()), (Some(other), Some(class.clone())));
        file.claim(exe).unwrap();
        assert!(file.is_ours());
        file.release(Some(&class)).unwrap();
        assert_eq!(file.now().as_deref(), Some(other));
        for handler in [link, file] {
            remove(PROGRAMS, &handler.program).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_links_and_torrents_are_opened() {
        let absolute = |name: &str| std::path::absolute(name).unwrap().to_str().map(str::to_owned);
        assert_eq!(opened("nova:index:12").as_deref(), Some("nova:index:12"));
        assert_eq!(opened("Magnet:?xt=1").as_deref(), Some("Magnet:?xt=1"));
        assert_eq!(opened("some files.TORRENT"), absolute("some files.TORRENT"));
        for other in ["", "--background", "file.txt", "https://a.example/", "torrent", ".torrent", "ü"] {
            assert_eq!(opened(other), None, "{other}");
        }
        assert_eq!(opened(&format!("nova:{}", "a".repeat(LONGEST_URL))), None);
        assert!(opened(&format!("magnet:{}", "a".repeat(LONGEST_URL))).is_some());
        assert_eq!(opened(&format!("magnet:{}", "a".repeat(LONGEST))), None);
        #[cfg(target_os = "linux")]
        assert_eq!(opened("file:///tmp/a%20b.torrent").as_deref(), Some("/tmp/a b.torrent"));
        assert!(is_torrent("magnet:?x") && is_torrent("/a/b.torrent"));
        assert!(!is_torrent("nova:index:12") && !is_torrent("nova:x.torrent") && !is_torrent(""));
    }

    #[test]
    fn choices_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Choices::read(dir.path()).declined.is_empty());
        let choices = Choices { declined: [Kind::Nova].into(), before: [(Kind::Magnet, "other".to_owned())].into() };
        choices.write(dir.path()).unwrap();
        let read = Choices::read(dir.path());
        assert_eq!((read.declined, read.before), (choices.declined, choices.before));
        assert!(!opens(Kind::Nova, dir.path()));
        std::fs::write(dir.path().join(FILE), "nonsense").unwrap();
        assert!(Choices::read(dir.path()).before.is_empty());
    }
}
