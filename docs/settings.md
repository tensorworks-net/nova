# Discovery, keys and profiles

## Network settings

**Settings > Network** lists each option with a description. **Estimate active
peers** starts checked. Nova exchanges summaries to estimate network size.
**Private peers only** suspends these exchanges and all external bridges.

**Keep seeding** also starts checked. It applies when you enable the BitTorrent
bridge. Every external bridge starts disabled. Saved preferences survive
restarts, including when you turn either default off.

**Open ports on the router** lets more BitTorrent peers connect, and **BitTorrent
port** is where they do. See [Connections](bridges.md#connections).

## Peer discovery

Nova runs LAN discovery and public [libp2p](https://libp2p.io/) discovery
by default. A fresh client uses the [public IPFS bootstrap nodes](https://docs.ipfs.tech/concepts/public-utilities/#bootstrap)
to find other Nova clients and providers of a public index or version.
You do not need to operate a seed, tracker or relay. Leave at least one
provider online. Discovery cannot recover an offline copy.

Nova tries direct TCP and QUIC connections. When a peer is behind NAT,
Nova can use a volunteer circuit relay and coordinate a direct connection
through [hole punching](https://libp2p.io/docs/hole-punching).
If the direct connection fails, the relay may limit traffic or disconnect.
Two restrictive networks can still prevent a transfer.

Public discovery exposes the peer identity, reachable addresses and
provider records for public index and version hashes. Others can look up
the associated signed manifests, including index names. Content encryption
alone leaves discovery public. Use a peering key to keep an index in a
private network. The **Private peers only** setting disables public libp2p
discovery for the entire profile. Earlier provider records expire in the DHT.

| To use | CLI | Environment for either app |
|---|---|---|
| LAN only | `--no-internet` | `NOVA_INTERNET=0` |
| Public libp2p only | `--no-lan` | `NOVA_NO_LAN=1` |
| Dedicated UDP seed only | `--no-lan --bootstrap 10.0.0.2:5000` | `NOVA_NO_LAN=1 NOVA_BOOTSTRAP=10.0.0.2:5000` |

Configuring a UDP bootstrap address or a seed port disables public libp2p
discovery. These controls apply to Nova peer discovery. External bridges
use their own network settings. To allow more time for a cold start, use
`nova-cli --wait 15 peers`.

With a dedicated seed, a client behind NAT can follow indexes and download from
peers that it can reach. It hears of an update within about two minutes, and
others cannot download from it.

## Access to an index

On **Create index**, use the key table to add either or both restrictions.
Each menu lets you choose an existing key or generate one when you create
the index. You can add one key of each type.

- **+ Peering key** limits sharing to peers with that peering key.
- **+ Encryption key** requires the encryption key to read file names,
  metadata and file contents. The index name stays visible.

To change a key, select its row and choose **Remove**, then add its
replacement. Peering and encryption settings are permanent once you create
the index.

After publishing, use **Index details > Copy invite** to give a reader
the keys they need. Treat the invite like a password. For an encrypted
index, **Copy storage invite** lets another machine preserve and serve
the encrypted data without giving it the decryption key.

## Keys

**Settings > Keys** lists every signing, peering and encryption key. Nova
encrypts them, and the peer identity, with a master key that the system
keeps for your account. Windows uses Credential Manager, Linux uses Secret
Service (GNOME Keyring or KWallet) and macOS uses the login keychain.
A copied profile folder does not reveal these protected keys. Programs
that run under your account still can.

Signing keys can also use a passphrase, or ask before each publish with Windows
Hello on Windows, and with Touch ID or your password on macOS. On macOS the
login keychain holds the secret for this and Nova asks before it reads it. That is
weaker than Windows Hello, where the key never leaves the hardware.

Run `nova-cli keys` to check which protection applies. Without a keystore,
keys that lack a passphrase are stored unencrypted. Reserve
`NOVA_KEYSTORE=0` for disposable test profiles.

Use an encrypted export to back up keys or move them to another device.

```
nova-cli keys export keys.json
nova-cli keys import keys.json
```

A passphrase encrypts the whole file, including names. Signing keys that
have their own passphrase keep it. The file holds no indexes and no peer
identity, since each device needs its own. Keep a backup in case you lose
the master key when you reinstall the system or lose access to the account.

## Profile location

The desktop app and CLI share a profile. Its folder name includes the wire
format and database schema versions, currently `v3-s9`.

- Windows uses `%LOCALAPPDATA%\Tensorworks\Nova\v3-s9`.
- Linux uses `$XDG_DATA_HOME/net.tensorworks.nova/v3-s9`. If `XDG_DATA_HOME`
  is unset, the base directory is `~/.local/share`.
- macOS uses `~/Library/Application Support/net.tensorworks.nova/v3-s9`.

Quit older Nova clients before the first launch. If the new profile is
absent, Nova moves the matching version from `com.evan.nova` under
`%APPDATA%` on Windows or the same data root on Linux. Other versions stay
in place. If both profiles exist, Nova uses the new one without merging them.

Set `NOVA_DATA_DIR` to use a specific profile folder. The CLI's `--data-dir`
option takes precedence. Both overrides use the exact path and skip migration.

[All guides](README.md)
