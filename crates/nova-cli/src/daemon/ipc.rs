//! Local-only, length-delimited requests. The profile lease serializes bind and cleanup.
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub async fn read(s: &mut (impl AsyncRead + Unpin), max: usize) -> io::Result<Vec<u8>> {
    let len = s.read_u32().await? as usize;
    if len > max {
        return Err(io::Error::other("Service message too large"));
    }
    let mut buf = vec![0; len];
    s.read_exact(&mut buf).await?;
    Ok(buf)
}

pub async fn write(s: &mut (impl AsyncWrite + Unpin), data: &[u8]) -> io::Result<()> {
    s.write_u32(data.len().try_into().map_err(io::Error::other)?).await?;
    s.write_all(data).await?;
    s.flush().await
}

pub struct Listener {
    path: PathBuf,
    #[cfg(unix)]
    inner: tokio::net::UnixListener,
    #[cfg(windows)]
    inner: tokio::net::windows::named_pipe::NamedPipeServer,
    #[cfg(windows)]
    name: String,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(unix)]
impl Listener {
    pub fn bind(dir: &Path) -> io::Result<Self> {
        use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
        let private = dir.join("control");
        match fs::DirBuilder::new().mode(0o700).create(&private) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let meta = private.symlink_metadata()?;
                if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
                    return Err(io::Error::other("Expected a private control directory"));
                }
            }
            r => r?,
        }
        let path = private.join("socket");
        if path.symlink_metadata().is_ok_and(|m| m.file_type().is_socket()) {
            fs::remove_file(&path)?;
        }
        let inner = tokio::net::UnixListener::bind(&path)?;
        Ok(Self { inner, path })
    }
    pub async fn accept(&mut self) -> io::Result<tokio::net::UnixStream> {
        self.inner.accept().await.map(|(stream, _)| stream)
    }
    pub async fn connect(dir: &Path) -> io::Result<tokio::net::UnixStream> {
        tokio::net::UnixStream::connect(dir.join("control/socket")).await
    }
}

#[cfg(windows)]
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};

#[cfg(windows)]
impl Listener {
    fn pipe(name: &str, first: bool) -> io::Result<NamedPipeServer> {
        use windows_sys::Win32::{
            Foundation::LocalFree,
            Security::{Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, SECURITY_ATTRIBUTES},
        };
        // Owner, administrators and LocalSystem only. Reject SMB pipe connections.
        let acl: Vec<u16> = "D:P(A;;GA;;;OW)(A;;GA;;;BA)(A;;GA;;;SY)".encode_utf16().chain([0]).collect();
        let mut attrs = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: 0,
        };
        // SAFETY: ACL is NUL terminated. The descriptor is owned until CreateNamedPipe returns.
        unsafe {
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                acl.as_ptr(),
                1,
                &mut attrs.lpSecurityDescriptor,
                std::ptr::null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let result = ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(name, (&mut attrs as *mut SECURITY_ATTRIBUTES).cast());
            LocalFree(attrs.lpSecurityDescriptor);
            result
        }
    }
    pub fn bind(dir: &Path) -> io::Result<Self> {
        let path = dir.join("control.pipe");
        let id = format!("{:032x}", rand::random::<u128>());
        let name = format!(r"\\.\pipe\nova-{id}");
        let inner = Self::pipe(&name, true)?;
        fs::write(&path, id)?;
        Ok(Self { inner, path, name })
    }
    pub async fn accept(&mut self) -> io::Result<NamedPipeServer> {
        self.inner.connect().await?;
        let next = Self::pipe(&self.name, false)?;
        Ok(std::mem::replace(&mut self.inner, next))
    }
    pub async fn connect(dir: &Path) -> io::Result<NamedPipeClient> {
        let id = fs::read_to_string(dir.join("control.pipe"))?;
        if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::other("Invalid pipe ID"));
        }
        loop {
            match ClientOptions::new().open(format!(r"\\.\pipe\nova-{id}")) {
                Err(e) if e.raw_os_error() == Some(231) => {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await
                }
                result => return result,
            }
        }
    }
}
