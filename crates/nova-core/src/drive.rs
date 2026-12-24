use std::path::Path;

/// Capacity of the drive that holds a path, which need not exist yet.
pub fn drive_size(path: &Path) -> Option<u64> {
    let path = path.ancestors().find(|p| p.exists())?;
    space(path).map(|[total, _]| total).filter(|n| *n > 0)
}

/// What the drive of an existing path has left for this user.
pub(crate) fn free_space(path: &Path) -> Option<u64> {
    space(path).map(|[_, free]| free)
}

#[cfg(all(unix, not(target_os = "macos")))]
#[allow(clippy::unnecessary_cast)] // The field types differ between systems.
fn space(path: &Path) -> Option<[u64; 2]> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the path is a C string and the call fills the structure when it returns 0.
    let info = unsafe {
        if libc::statvfs(path.as_ptr(), info.as_mut_ptr()) != 0 {
            return None;
        }
        info.assume_init()
    };
    let bytes = |blocks: u64| blocks.checked_mul(info.f_frsize as u64);
    Some([bytes(info.f_blocks as u64)?, bytes(info.f_bavail as u64)?])
}

/// Its `statvfs` counts blocks in 32 bits, which is too few for large drives.
#[cfg(target_os = "macos")]
fn space(path: &Path) -> Option<[u64; 2]> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the path is a C string and the call fills the structure when it returns 0.
    let info = unsafe {
        if libc::statfs(path.as_ptr(), info.as_mut_ptr()) != 0 {
            return None;
        }
        info.assume_init()
    };
    let bytes = |blocks: u64| blocks.checked_mul(info.f_bsize.into());
    Some([bytes(info.f_blocks)?, bytes(info.f_bavail)?])
}

#[cfg(windows)]
fn space(path: &Path) -> Option<[u64; 2]> {
    use std::os::windows::ffi::OsStrExt;
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let [mut total, mut free] = [0; 2];
    // SAFETY: the path ends in a zero and only the capacity is requested.
    let done = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut free,
            &mut total,
            std::ptr::null_mut(),
        )
    };
    (done != 0).then_some([total, free])
}

#[test]
fn a_new_folder_has_the_size_of_its_drive() {
    let dir = tempfile::tempdir().unwrap();
    let size = drive_size(dir.path()).unwrap();
    assert!(size > 1_000_000);
    assert_eq!(drive_size(&dir.path().join("not/yet/there")), Some(size));
    assert!(free_space(dir.path()).unwrap() <= size);
}
