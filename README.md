# <img src="https://raw.githubusercontent.com/tensorworks-net/nova/main/docs/nova.png" width="36" height="36" align="top" alt=""> Nova

Nova lets you share, search, and preserve files on a peer-to-peer network.
Each collection has a signed catalog called an *index* that you can search
before downloading any files. You can help keep a collection available by
storing as much of it as you have room for.

## Download

Get Nova from the [latest release](https://github.com/tensorworks-net/nova/releases/latest).

| System | Installer | Without installation |
| --- | --- | --- |
| Windows 10 or 11, x64 | `windows-x64.msi` | `windows-x64.zip` |
| macOS 13 or newer, Apple silicon and Intel | `macos-universal.dmg` | |
| Ubuntu 22.04, Debian 12 or newer, x64 | `linux-x64.deb` | `linux-x64.tar.gz` |

The builds are not signed yet, so Windows and macOS warn you when you first
open Nova. [Install Nova](https://github.com/tensorworks-net/nova/blob/main/docs/install.md)
shows how to continue and how to check your download.

## Rust library and command line

Add the [Rust library](https://crates.io/crates/tensorworks-nova) to a project
with `cargo add tensorworks-nova`. To install the [CLI](https://crates.io/crates/tensorworks-nova-cli)
on its own, run

```sh
cargo install tensorworks-nova-cli --locked
nova --version
```

Starting with 0.5.0, the executable is called `nova`. If you used 0.4.0 or
earlier, replace `nova-cli` with `nova` in your scripts.

## Documentation

| Guide | What you can do |
| --- | --- |
| [Install Nova](https://github.com/tensorworks-net/nova/blob/main/docs/install.md) | Install, update or remove Nova on Windows, macOS, or Linux. |
| [Run unattended](https://github.com/tensorworks-net/nova/blob/main/docs/service.md) | Install a boot service and manage subscriptions, replicas and queued downloads. |
| [Get started](https://github.com/tensorworks-net/nova/blob/main/docs/README.md) | Follow a collection or publish your own files and folders. |
| [Indexes and links](https://github.com/tensorworks-net/nova/blob/main/docs/indexes.md) | Share an index, browse its history, and link to an entry or a specific version. |
| [Semantic search](https://github.com/tensorworks-net/nova/blob/main/docs/semantics.md) | Search across collections to find which reports used a scan or which plans cite them. |
| [Transfers and previews](https://github.com/tensorworks-net/nova/blob/main/docs/transfers.md) | Preview files, pause transfers, and prioritize downloads or individual files. |
| [Preservation](https://github.com/tensorworks-net/nova/blob/main/docs/preservation.md) | Offer disk space and check which parts of a collection still need copies. |
| [Bridges](https://github.com/tensorworks-net/nova/blob/main/docs/bridges.md) | Bring in files from BitTorrent, Usenet, eMule, and other sources. |
| [Discovery, keys, and profiles](https://github.com/tensorworks-net/nova/blob/main/docs/settings.md) | Set up a private network, manage keys, and locate your data. |
| [Build Nova](https://github.com/tensorworks-net/nova/blob/main/docs/building.md) | Build the desktop app and command-line client on Windows, macOS, or Linux. |
| [Write a preview](https://github.com/tensorworks-net/nova/blob/main/PREVIEWS.md) | Create a custom viewer for a file type. |
| [Protocol specification](https://github.com/tensorworks-net/nova/blob/main/PROTOCOL.md) | Learn how peers discover each other, verify indexes, and exchange files. |
| [Scale tests](https://github.com/tensorworks-net/nova/blob/main/scale/README.md) | Run benchmarks and simulations or explore the recorded results. |

[Tensorworks Labs](https://tensorworks.net/labs/nova) · [MIT license](https://github.com/tensorworks-net/nova/blob/main/LICENSE)
