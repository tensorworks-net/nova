use clap::Subcommand;
use serde_json::{json, Value};
use std::process::Command;

#[derive(Subcommand)]
pub enum Action {
    /// Install and start a machine-wide service with an isolated profile.
    Install {
        /// Existing non-root account for the launch daemon.
        #[cfg(target_os = "macos")]
        #[arg(long)]
        user: String,
    },
    /// Stop and unregister the service. Retain its data and credential.
    Uninstall,
}

pub fn manage(action: Action) -> Result<Value, String> {
    let verb = if matches!(action, Action::Uninstall) { "uninstall" } else { "install" };
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    #[cfg(unix)]
    let mut command = {
        #[cfg(target_os = "macos")]
        let script = include_str!("service/mac.sh");
        #[cfg(not(target_os = "macos"))]
        let script = include_str!("service/linux.sh");
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-eu", "-c", script, "nova-service", verb]).arg(exe);
        #[cfg(target_os = "macos")]
        if let Action::Install { user } = action {
            cmd.arg(user);
        }
        cmd
    };
    #[cfg(windows)]
    let mut command = {
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", include_str!("service/windows.ps1")])
            .env("NOVA_INSTALL_EXE", exe)
            .env("NOVA_INSTALL_ACTION", verb);
        cmd
    };
    let out = command.output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "Service {verb} failed. {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(json!({"service":verb,"ok":true}))
}

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{dispatch, ready, stopping};

#[cfg(target_os = "linux")]
fn notify(message: &[u8]) -> std::io::Result<()> {
    use std::os::{
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStrExt,
            net::{SocketAddr, UnixDatagram},
        },
    };
    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else { return Ok(()) };
    let socket = UnixDatagram::unbound()?;
    if let Some(name) = path.as_bytes().strip_prefix(b"@") {
        socket.send_to_addr(message, &SocketAddr::from_abstract_name(name)?)?;
    } else {
        socket.send_to(message, path)?;
    }
    Ok(())
}

#[cfg(unix)]
pub fn ready() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    notify(b"READY=1").map_err(|e| e.to_string())?;
    Ok(())
}
#[cfg(unix)]
pub fn stopping() {
    #[cfg(target_os = "linux")]
    let _ = notify(b"STOPPING=1");
}
