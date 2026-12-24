//! Keys that open only after the user confirms with Windows Hello, or with Touch ID or the password on a Mac.
use zeroize::Zeroizing;

type Key = Zeroizing<[u8; 32]>;

/// What asks the user.
pub const NAME: &str = if cfg!(target_os = "macos") { "Touch ID or password" } else { "Windows Hello" };

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    use super::Key;
    const NONE: &str = "Windows Hello is not available on this computer.";
    pub fn available() -> bool {
        false
    }
    pub fn create(_: &str, _: &[u8]) -> Result<Key, String> {
        Err(NONE.into())
    }
    pub fn unlock(_: &str, _: &[u8]) -> Result<Key, String> {
        Err(NONE.into())
    }
    pub fn exists(_: &str) -> bool {
        false
    }
    pub fn remove(_: &str) {}
}

#[cfg(target_os = "macos")]
mod platform {
    use super::Key;
    use crate::APP_ID;
    use block2::RcBlock;
    use objc2::{rc::autoreleasepool, runtime::Bool};
    use objc2_foundation::{NSError, NSString};
    use objc2_local_authentication::{LAContext, LAPolicy};
    use rand::{rngs::OsRng, RngCore};
    use security_framework::item::{ItemClass, ItemSearchOptions, Limit};
    use std::sync::mpsc;
    use zeroize::Zeroizing;

    /// Touch ID, an Apple Watch, or the password of the account.
    const POLICY: LAPolicy = LAPolicy::DeviceOwnerAuthentication;
    const LOST: &str = "The keychain no longer has the lock for this key. Import a backup of your keys.";

    fn account(public: &str) -> String {
        format!("signing-lock {public}")
    }

    /// The keychain has the lock, and only Nova may read it without the password.
    fn entry(public: &str) -> Result<keyring::Entry, String> {
        keyring::Entry::new(APP_ID, &account(public)).map_err(|e| e.to_string())
    }

    pub fn available() -> bool {
        // SAFETY: a new context has no other users.
        autoreleasepool(|_| unsafe { LAContext::new().canEvaluatePolicy_error(POLICY).is_ok() })
    }

    /// The answer comes on a thread of the system, so any thread can wait here.
    fn confirm(reason: &str) -> Result<(), String> {
        autoreleasepool(|_| {
            let (tx, rx) = mpsc::channel();
            let reply = RcBlock::new(move |yes: Bool, error: *mut NSError| {
                // SAFETY: the system passes an error or null, valid during the call.
                let error = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
                let _ = tx.send(if yes.as_bool() { Ok(()) } else { Err(error.unwrap_or_default()) });
            });
            // SAFETY: the context lives until the answer is there, and the block can run on any thread.
            let context = unsafe { LAContext::new() };
            unsafe { context.evaluatePolicy_localizedReason_reply(POLICY, &NSString::from_str(reason), &reply) };
            let answer = rx.recv().unwrap_or_else(|_| Err("No answer.".into()));
            answer.map_err(|e| format!("Not confirmed. {e}"))
        })
    }

    fn derive(secret: &[u8], challenge: &[u8]) -> Key {
        let all = Zeroizing::new([secret, challenge].concat());
        Zeroizing::new(blake3::derive_key("nova macos confirmation lock v1", &all))
    }

    pub fn create(public: &str, challenge: &[u8]) -> Result<Key, String> {
        confirm("protect your signing key")?;
        let mut secret = Zeroizing::new([0; 32]);
        OsRng.fill_bytes(&mut *secret);
        let entry = entry(public)?;
        entry.set_secret(&*secret).map_err(|e| e.to_string())?;
        // Lock nothing until the keychain has returned the same secret.
        let kept = Zeroizing::new(entry.get_secret().map_err(|e| e.to_string())?);
        if kept[..] != secret[..] {
            return Err("The keychain did not keep the lock.".into());
        }
        Ok(derive(&*secret, challenge))
    }

    pub fn unlock(public: &str, challenge: &[u8]) -> Result<Key, String> {
        confirm("sign with your key")?;
        match entry(public)?.get_secret() {
            Ok(secret) => Ok(derive(&Zeroizing::new(secret), challenge)),
            Err(keyring::Error::NoEntry) => Err(LOST.into()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Looks without reading the secret, which could bring up a prompt.
    pub fn exists(public: &str) -> bool {
        ItemSearchOptions::new()
            .class(ItemClass::generic_password())
            .service(APP_ID)
            .account(&account(public))
            .limit(Limit::Max(1))
            .load_attributes(true)
            .search()
            .is_ok_and(|found| !found.is_empty())
    }

    pub fn remove(public: &str) {
        let _ = entry(public).and_then(|e| e.delete_credential().map_err(|e| e.to_string()));
    }
}

#[cfg(windows)]
mod platform {
    use super::Key;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::OnceLock;
    use std::time::Duration;
    use windows::core::{Array, Result as Win, HSTRING};
    use windows::Security::Credentials::{
        KeyCredential, KeyCredentialCreationOption, KeyCredentialManager, KeyCredentialStatus,
    };
    use windows::Security::Cryptography::CryptographicBuffer;
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow};
    use zeroize::Zeroizing;

    /// Waiting for Windows Hello would stop a thread that has windows from finishing the call.
    fn apart<T: Send>(run: impl FnOnce() -> T + Send) -> T {
        std::thread::scope(|s| s.spawn(run).join().expect("Windows Hello thread"))
    }

    fn name(public: &str) -> HSTRING {
        format!("Nova signing key {public}").into()
    }

    fn check(status: KeyCredentialStatus) -> Result<(), String> {
        Err(match status {
            KeyCredentialStatus::Success => return Ok(()),
            KeyCredentialStatus::UserCanceled | KeyCredentialStatus::UserPrefersPassword => {
                "Windows Hello was cancelled."
            }
            KeyCredentialStatus::NotFound => {
                "Windows Hello no longer has the lock for this key. Import a backup of your keys."
            }
            KeyCredentialStatus::SecurityDeviceLocked => "Windows Hello is locked. Restart Windows and try again.",
            _ => "Windows Hello failed.",
        }
        .into())
    }

    fn failed(e: windows::core::Error) -> String {
        format!("Windows Hello failed. {e}")
    }

    /// Windows can open its prompt behind the window that asked for it.
    fn in_front<T>(run: impl FnOnce() -> T) -> T {
        let done = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                for _ in 0..100 {
                    if done.load(Ordering::Relaxed) {
                        return;
                    }
                    let prompt =
                        unsafe { FindWindowW(windows_sys::w!("Credential Dialog Xaml Host"), std::ptr::null()) };
                    if !prompt.is_null() {
                        unsafe { SetForegroundWindow(prompt) };
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
            let result = run();
            done.store(true, Ordering::Relaxed);
            result
        })
    }

    /// An RSA signature of the same challenge is always the same, so it can serve as a key.
    fn derive(credential: &KeyCredential, challenge: &[u8]) -> Result<Key, String> {
        let sign = || -> Win<_> {
            let result = credential.RequestSignAsync(&CryptographicBuffer::CreateFromByteArray(challenge)?)?.join()?;
            let status = result.Status()?;
            let mut bytes = Array::<u8>::new();
            if status == KeyCredentialStatus::Success {
                CryptographicBuffer::CopyToByteArray(&result.Result()?, &mut bytes)?;
            }
            Ok((status, Zeroizing::new(bytes.to_vec())))
        };
        let (status, signature) = in_front(sign).map_err(failed)?;
        check(status)?;
        if signature.len() < 64 {
            return Err("Windows Hello returned an unexpected signature.".into());
        }
        Ok(Zeroizing::new(blake3::derive_key("nova windows hello lock v1", &signature)))
    }

    fn open(public: &str) -> Result<KeyCredential, String> {
        let found = KeyCredentialManager::OpenAsync(&name(public)).and_then(|o| o.join()).map_err(failed)?;
        check(found.Status().map_err(failed)?)?;
        found.Credential().map_err(failed)
    }

    pub fn available() -> bool {
        static FOUND: OnceLock<bool> = OnceLock::new();
        *FOUND
            .get_or_init(|| apart(|| KeyCredentialManager::IsSupportedAsync().and_then(|o| o.join()).unwrap_or(false)))
    }

    pub fn create(public: &str, challenge: &[u8]) -> Result<Key, String> {
        apart(|| {
            let made = in_front(|| {
                KeyCredentialManager::RequestCreateAsync(&name(public), KeyCredentialCreationOption::ReplaceExisting)
                    .and_then(|o| o.join())
            })
            .map_err(failed)?;
            check(made.Status().map_err(failed)?)?;
            let credential = made.Credential().map_err(failed)?;
            let key = derive(&credential, challenge)?;
            // A device that signs differently each time would lock the key forever.
            if derive(&credential, challenge)? != key {
                return Err("This device's Windows Hello cannot protect keys.".into());
            }
            Ok(key)
        })
    }

    pub fn unlock(public: &str, challenge: &[u8]) -> Result<Key, String> {
        apart(|| derive(&open(public)?, challenge))
    }

    pub fn exists(public: &str) -> bool {
        apart(|| open(public).is_ok())
    }

    pub fn remove(public: &str) {
        apart(|| {
            let _ = KeyCredentialManager::DeleteAsync(&name(public)).and_then(|o| o.join());
        });
    }
}

pub(crate) use platform::*;
