# Install Nova

Download Nova from the [latest release](https://github.com/tensorworks-net/nova/releases/latest).
Every download contains the desktop app and the command-line client `nova`.
Releases through 0.4.0 used `nova-cli`. When upgrading, change that command
to `nova` in your scripts.

The builds have no verified publisher yet. Windows and macOS therefore warn you
the first time. Only continue with a file from the release page. You can
[check it](#check-a-download) first.

## Windows

You need Windows 10 version 1703 or newer on an x64 PC.

- **Installer:** open the `.msi` file. It installs Nova for all users, adds a
  Start menu shortcut and adds the `bin` folder to the system `PATH`.
  Close and reopen your terminal, then run `nova --help`. Removing Nova
  in **Settings > Apps** also removes the folder from `PATH`.
- **Without installation:** extract the `.zip` file and open `nova-desktop.exe`.
  To use the CLI, open PowerShell in the extracted folder and run
  `.\nova.exe --help`.

If another program already uses the command, run the installed CLI by its
full path in PowerShell.

```powershell
& "$env:ProgramFiles\Tensorworks\Nova\bin\nova.exe" --help
```

If Windows shows **Windows protected your PC**, choose **More info > Run anyway**.

## macOS

You need macOS 13 or newer. File previews need macOS 14. The app runs on Apple
silicon and Intel.

1. Open the `.dmg` file and drag **Nova** to **Applications**.
2. Open Nova. macOS says that it cannot check the app. Close the message.
3. Open **System Settings > Privacy & Security**, scroll down and choose **Open
   Anyway** next to Nova. You only do this once for each version.

To use the CLI, copy the file named `nova` from the disk image into a folder
on your `PATH`. In that folder, run `xattr -d com.apple.quarantine ./nova`,
then check `nova --help`. If you already use another `nova` command, keep the
file in a separate folder and run it by its full path.

## Linux

The packages are for x64.

- **Ubuntu 22.04, Debian 12 or newer:** install the `.deb` file. Nova then
  shows up in your applications. Remove it with `sudo apt remove tensorworks-nova`.

  ```sh
  sudo apt install ./Nova-*-linux-x64.deb
  nova --help
  ```

- **Other systems, or without installation:** extract the `.tar.gz` file and run
  `./nova-desktop` for the app or `./nova --help` for the CLI. The app needs
  GTK 3, OpenSSL 3 and glibc 2.34 or newer. Use this archive if another
  package such as OpenStack's `python3-novaclient` owns `/usr/bin/nova`.

File previews also need WebKitGTK 4.1 and `bubblewrap`. The `.deb` file
recommends both.

## Run at boot

[Run Nova unattended](service.md) explains how to install the optional
service and control it from the CLI. Unregister the service before updating
or removing the installed CLI.

## Update

Quit Nova, then install the new version over the old one. Your indexes, keys,
downloads and settings stay. Removing Nova leaves them too, in the folders
listed under [Profile location](settings.md#profile-location).

## Check a download

Each release has a `SHA256SUMS` file. Compare its line for your file with the
hash that your computer finds.

```sh
sha256sum Nova-*                              # Linux
shasum -a 256 Nova-*                          # macOS
Get-FileHash Nova-*                           # Windows PowerShell
```

[All guides](README.md)
