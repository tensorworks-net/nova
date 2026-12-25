# <img src="docs/nova.png" width="36" height="36" align="top" alt=""> Nova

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
open Nova. [Install Nova](docs/install.md) shows how to continue and how to
check your download.

## Documentation

| Guide | What you can do |
| --- | --- |
| [Install Nova](docs/install.md) | Install, update or remove Nova on Windows, macOS, or Linux. |
| [Get started](docs/README.md) | Follow a collection or publish your own files and folders. |
| [Indexes and links](docs/indexes.md) | Share an index, browse its history, and link to an entry or a specific version. |
| [Semantic search](docs/semantics.md) | Search across collections to find which reports used a scan or which plans cite them. |
| [Transfers and previews](docs/transfers.md) | Preview files, pause transfers, and prioritize downloads or individual files. |
| [Preservation](docs/preservation.md) | Offer disk space and check which parts of a collection still need copies. |
| [Bridges](docs/bridges.md) | Bring in files from BitTorrent, Usenet, eMule, and other sources. |
| [Discovery, keys, and profiles](docs/settings.md) | Set up a private network, manage keys, and locate your data. |
| [Build Nova](docs/building.md) | Build the desktop app and command-line client on Windows, macOS, or Linux. |
| [Write a preview](PREVIEWS.md) | Create a custom viewer for a file type. |
| [Protocol specification](PROTOCOL.md) | Learn how peers discover each other, verify indexes, and exchange files. |
| [Scale tests](scale/README.md) | Run benchmarks and simulations or explore the recorded results. |

[Tensorworks Labs](https://tensorworks.net/labs/nova) · [MIT license](LICENSE)
