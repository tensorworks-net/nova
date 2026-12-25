# Build Nova

## Linux builds

Install a current stable [Rust toolchain](https://rustup.rs/), a C compiler,
`pkg-config` and the GTK 3 development headers (`libgtk-3-dev` on Debian or
Ubuntu). From the repository root, build the desktop app and CLI.

```sh
cargo build --release --locked -p nova -p tensorworks-nova-cli
```

Run `target/release/nova` or `target/release/nova-cli --help`. For a
command-line installation without GTK, build just `-p tensorworks-nova-cli`.
[File previews](transfers.md#previews) use the optional WebKitGTK 4.1 runtime.

## Windows builds

From the Nova workspace root, run `cargo build --release --locked -p nova -p tensorworks-nova-cli`
on Windows with the MSVC toolchain. The [Cargo configuration](../.cargo/config.toml)
links the Visual C++ runtime into both executables. They use the Universal
CRT included with Windows and need no separate Visual C++ Redistributable.

The expected minimum for the x64 desktop app is Windows 10 version 1703
(build 15063). Nova imports Windows functions for [Per-Monitor V2 DPI awareness](https://learn.microsoft.com/en-us/windows/win32/hidpi/dpi-awareness-context)
introduced in that release.

After building, use PowerShell and the x64 .NET 8 runtime to package and test
the standalone executables and MSI. The script downloads a pinned WiX package
from NuGet and checks its SHA-256 hash.

```powershell
.\windows\package.ps1
.\windows\test-package.ps1
```

`target/windows` contains `nova.exe`, `nova-cli.exe`, the MSI, the license and
SHA-256 checksums. The local build is unsigned. The test extracts the MSI to a
temporary folder, compares the contents and runs the extracted CLI. The MSI
installs both programs under `Program Files\Tensorworks\Nova` and adds a Start
menu shortcut. It leaves profiles and startup preferences with each user.
Increase the three-part workspace version before distributing a new MSI.

## macOS builds

Nova needs macOS 13 or newer, on Apple silicon or Intel, and macOS 14
for previews. On a Mac with Xcode's command line tools and
[rustup](https://rustup.rs/), run the packaging script.

```
mac/package.sh
```

This runs the tests, builds for both architectures and makes `Nova.app`,
`nova-cli` and a disk image in `target/mac`, signed for this Mac only. To give
it to others, sign it with your Developer ID and have Apple notarize it.

```
xcrun notarytool store-credentials nova
mac/package.sh --identity "Developer ID Application: NAME (TEAM)" --notary nova
```

`mac/package.sh --help` lists the other options. `mac/film.sh` records the window
while it goes through the pages, and `mac/icon.py` makes the icon from the logo.

Closing the window keeps Nova in the menu bar, where it goes on sharing.
Shortcuts use Command where Windows and Linux use Control.

## Release builds

The [Desktop builds workflow](https://github.com/tensorworks-net/nova/actions/workflows/desktop.yml)
runs on demand. It runs Windows x64, Intel Mac and Apple silicon Mac
tests natively, exercises MSI installation and removal, and checks both
architectures inside the mounted universal DMG. When Apple silicon runners
are unavailable, a manual test build can cross-compile on Intel. This compiles
the ARM tests and runs the Intel tests. Signing always requires native tests
for both architectures. Test builds have no verified publisher.
On macOS, drag `Nova.app` to Applications and copy
`nova-cli` separately if you want the CLI.

The [release workflow](../.github/workflows/sign.yml) starts manually from
main. It rebuilds the chosen platforms and tests them before requesting
approval to sign on fresh runners. Windows signs each executable before
packaging, then signs the MSI. macOS signs the app, CLI and DMG with
Developer ID, waits for Apple's notarization and staples the ticket.
Only `windows-signed` and `macos-signed` are distribution artifacts.
Publishing a GitHub Release is a separate step.

[Azure Pipelines definitions](../.azure/) are available for maintainers who
use Azure DevOps.

[All guides](README.md)
