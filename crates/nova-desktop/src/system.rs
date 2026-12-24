//! What the system does with Nova: it opens `nova:` links with it and can launch it at login. Nova has no installer, so
//! it registers itself for the user.
use std::path::{Path, PathBuf};

/// Links are shorter. Anything can be in one, since any website can have it opened.
pub const LONGEST: usize = 1000;
pub const BACKGROUND: &str = "--background";

pub const LAUNCH: &str = if cfg!(windows) { "Launch when Windows starts" } else { "Launch when you log in" };

fn argument() -> Option<String> {
    std::env::args_os().nth(1)?.into_string().ok()
}

/// The link that the system started Nova with.
pub fn link() -> Option<String> {
    argument().filter(|text| text.starts_with("nova:") && text.len() <= LONGEST)
}

/// Whether Nova was launched at login, which does not bring up its window.
pub fn in_background() -> bool {
    argument().as_deref() == Some(BACKGROUND)
}

fn exe() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| e.to_string())
}

/// Have the system open links with this copy of Nova, unless another program does. If one launches at login, it is
/// this one from now on.
pub fn register() {
    // A profile elsewhere is not the one that a link should open.
    if std::env::var_os("NOVA_DATA_DIR").is_some() {
        return;
    }
    std::thread::spawn(|| {
        let register = |exe: PathBuf| {
            platform::open_links(&exe)?;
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

    pub fn open_links(exe: &Path) -> Result<(), String> {
        let id = format!("{}.url.desktop", nova_core::APP_ID);
        let current = gio::AppInfo::default_for_uri_scheme("nova").and_then(|app| app.id());
        if current.as_ref().is_some_and(|other| *other != id) {
            return Ok(());
        }
        let folder = glib::user_data_dir().join("applications");
        let file = folder.join(id);
        let changed = write(&file, &entry(exe, "%u", "NoDisplay=true\nMimeType=x-scheme-handler/nova;")?)?;
        if current.is_some() && !changed {
            return Ok(());
        }
        let app = gio::DesktopAppInfo::from_filename(&file).ok_or("The desktop entry was refused")?;
        app.set_as_default_for_type("x-scheme-handler/nova").map_err(|e| e.to_string())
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
    use objc2_foundation::{NSBundle, NSURL};
    use objc2_service_management::{SMAppService, SMAppServiceStatus};

    #[link(name = "CoreServices", kind = "framework")]
    extern "C" {
        /// Takes a CFURL, which is the same as an NSURL.
        fn LSRegisterURL(url: *const NSURL, update: u8) -> i32;
    }

    /// Nova outside of its app bundle, as after `cargo run`, has no place in the system.
    fn is_bundled() -> bool {
        NSBundle::mainBundle().bundleIdentifier().is_some()
    }

    /// The bundle says that it opens `nova:` links. This tells the system about this copy.
    pub fn open_links(_: &Path) -> Result<(), String> {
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
    use std::ptr::null_mut;
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
        System::Registry::{
            RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, REG_SZ,
            RRF_RT_REG_BINARY, RRF_RT_REG_SZ,
        },
    };

    /// Tells the entry of Nova from that of another program.
    const NAME: &str = "URL:Nova index";
    const PROTOCOL: &str = "URL Protocol";

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn read(root: HKEY, key: &str, value: &str) -> Option<String> {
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
            state[0] % 2 == 0 && read(HKEY_CURRENT_USER, &self.run, nova_core::APP_ID).is_some()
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

    pub fn open_links(exe: &Path) -> Result<(), String> {
        open_scheme("nova", exe)
    }

    fn open_scheme(scheme: &str, exe: &Path) -> Result<(), String> {
        let key = format!("Software\\Classes\\{scheme}");
        // Windows prefers the entry of the user to that of the computer.
        let roots = [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE];
        let taken = roots.into_iter().find(|root| read(*root, &key, PROTOCOL).is_some());
        if taken.is_some_and(|root| read(root, &key, "").as_deref() != Some(NAME)) {
            return Ok(());
        }
        let open = format!("{key}\\shell\\open\\command");
        let (exe, command) = (exe.display(), format!("\"{}\" \"%1\"", exe.display()));
        if taken.is_some() && read(HKEY_CURRENT_USER, &open, "").as_ref() == Some(&command) {
            return Ok(());
        }
        write(&key, "", NAME)?;
        write(&key, PROTOCOL, "")?;
        write(&format!("{key}\\DefaultIcon"), "", &format!("\"{exe}\",0"))?;
        write(&open, "", &command)
    }

    #[cfg(test)]
    struct Remove(String);

    #[cfg(test)]
    impl Drop for Remove {
        fn drop(&mut self) {
            // SAFETY: the name ends with a zero.
            unsafe {
                windows_sys::Win32::System::Registry::RegDeleteTreeW(HKEY_CURRENT_USER, wide(&self.0).as_ptr());
            }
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
        let command = read(HKEY_CURRENT_USER, &login.run, nova_core::APP_ID).unwrap();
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

    #[test]
    fn links_open_the_copy_that_ran_last_and_leave_other_programs_alone() {
        let scheme = format!("nova-test-{}", std::process::id());
        let key = format!("Software\\Classes\\{scheme}");
        let _remove = Remove(key.clone());
        let command = || read(HKEY_CURRENT_USER, &format!("{key}\\shell\\open\\command"), "");
        for exe in ["C:\\Program Files\\Nova\\nova.exe", "D:\\Müsik\\nova.exe"] {
            open_scheme(&scheme, Path::new(exe)).unwrap();
            assert_eq!(command(), Some(format!("\"{exe}\" \"%1\"")));
            assert_eq!(read(HKEY_CURRENT_USER, &key, PROTOCOL).as_deref(), Some(""));
        }
        let before = command();
        write(&key, "", "URL:Another program").unwrap();
        open_scheme(&scheme, Path::new("C:\\nova.exe")).unwrap();
        assert_eq!(command(), before);
    }
}
