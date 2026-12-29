# Discovery, keys and profiles

## Peers and bridges

**Settings > General > Estimate active peers** starts checked. Nova exchanges
summaries to estimate network size. **Settings > Peers > Private peers only**
restricts connections to peers with your peering keys. It also pauses these
exchanges and all external bridges while preserving your selections.
The same **Peers** tab lets you manage your peer ID. Configure
[BitTorrent peer discovery](bridges.md#connections-and-queueing)
under **Settings > BitTorrent**.

Choose external sources in **Settings > Bridges**. BitTorrent starts enabled
and automatically seeds verified downloads. All other bridges start disabled.
Use **Stop seeding** to remove a seed or **Settings > Seeding Limits** to
set ratio and time limits.

In **Settings > BitTorrent**, enter a **BitTorrent port** or select **Random**,
then save. Configure UPnP separately in **Settings > Connection**. See
[Connections and queueing](bridges.md#connections-and-queueing).

## Seeding Limits

**Settings > Seeding Limits** applies to Nova uploads and the BitTorrent
bridge. The desktop and CLI share the limits for this profile. A value of
zero disables that limit. All limits start disabled.

* **When ratio reaches** compares uploaded data with the size of the
  shared content. A ratio of 1 means one copy uploaded.
* **Total seeding time** counts minutes available for seeding.
* **Inactive seeding time** counts minutes since the last upload, starting
  when the content becomes available.
* **When reached** lets you require any one or all enabled conditions.

Nova tracks each file separately within its public or private network.
Copies with the same content share a counter in that network. Preserved
file ranges count toward the file and provider blocks have their own
counters. BitTorrent tracks each torrent separately. Counts survive a
restart and time offline does not count.

At a limit Nova stops sending the affected data. Your files stay in place
and peers can still search metadata. Raise or clear the limit to let eligible
uploads resume. Choose the [action for torrents](bridges.md#monitor-transfers-and-set-limits)
under **Settings > BitTorrent > At a seeding limit**.

```sh
nova-cli seeding-limits
nova-cli seeding-limits --ratio 1.5 --minutes 120 --inactive-minutes 30 --require-all off
nova-cli seeding-limits --ratio 0 --minutes 0 --inactive-minutes 0
```

Nova keeps existing limits when you upgrade. The older `nova-cli bittorrent`
flags `--seed-ratio`, `--seed-minutes`, `--inactive-minutes` and
`--require-all` update the same shared limits.

## Connection

Use **Settings > Connection** to set a proxy or bind Nova to a VPN
interface. The desktop and CLI share these settings. See
[Connection](bridges.md#connection) for name lookup, authentication and
the features available while a proxy or binding is active.

**Use UPnP port forwarding from my router** asks a compatible router to
forward Nova’s public TCP and QUIC (UDP) ports and the listening ports of
enabled bridges. This works even when BitTorrent is off. Nova keeps the
previous BitTorrent UPnP preference and defaults to on for new profiles.
To change it from the CLI, use `nova-cli connection --upnp on` or
`nova-cli connection --upnp off`.

Nova skips UPnP with a proxy, a network interface or IP binding, or
**Private peers only**. It never forwards LAN discovery. Outbound-only
bridges need no forwarding, and separate clients manage their own ports.
A successful router mapping cannot bypass a firewall or an upstream NAT.

## Helping other peers connect

Nova automatically tries hole punching for its own public libp2p connections.
Two independent options under **Settings > Peers** let you help other public
libp2p users, including users of other apps. Both start off.

- **Test whether peers can receive connections (AutoNAT)** lets Nova dial
  a peer back to check reachability. It forwards no traffic between peers.
- **Relay traffic** lets two peers use a short circuit through this device
  while they try to establish a direct connection. Nova offers this service
  when it has a confirmed direct external address. A circuit can carry
  application data, including when hole punching fails. Once a direct
  connection succeeds, Nova peers close their relay circuit.

Each circuit lasts up to 30 seconds. The defaults are four simultaneous
circuits and 128 KiB of data per circuit, counting both directions together.
Choose 1–16 circuits and 64–4096 KiB per circuit. These are libp2p circuit
limits, separate from file transfer speeds. New circuits have fresh budgets.

Private mode, a proxy, an interface or IP binding, or disabling public
discovery pauses both services. Changing assistance settings reconnects
public discovery. The CLI saves the same options in the current profile.

```sh
nova-cli peers --autonat on --relay off
nova-cli peers --relay on --relay-connections 4 --relay-kib 128
```

## Peer discovery

The **Peers** table stays visible while Nova looks for peers. Above the
table, Nova counts connected libp2p peers that don’t advertise the Nova
protocol, such as public relays. These peers can help with discovery or
connectivity. They don’t count toward the Nova network estimate.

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
discovery. These controls apply to Nova peer discovery. Manage external
sources under **Settings > Bridges** and routing under **Settings > Connection**.
To allow more time for a cold start, use `nova-cli --wait 15 peers`.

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

Select a key and open **Details** to see its name, type, algorithm, protection,
key ID and the indexes that use it. Use **Copy** beside the key ID or a signing
key’s public key. Peering and encryption keys use a shared secret and have
no public key. **Copy secret key** puts that secret on your clipboard. Treat it
like a password. Use **Export** to back up signing keys.

Signing keys can also use a passphrase, or ask before each publish with Windows
Hello on Windows, and with Touch ID or your password on macOS. On macOS the
login keychain holds the secret for this and Nova asks before it reads it. That is
weaker than Windows Hello, where the key never leaves the hardware.

Run `nova-cli keys` to see key IDs, algorithms, signing public keys, protection
and the indexes that use each key. Without a keystore,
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

### Where file contents live

The profile holds settings, keys, catalogs, history, file locations and
verification proofs. Nova serves ordinary downloads from their saved paths.
At seeding startup Nova can reclaim an older profile copy after checking
the saved file against its recorded hash. Missing or changed files do not
qualify for cleanup.

Published files already in a download location can be served in place.
Nova uses `.nova-published` under the download location for stable snapshots
of other imports, mirror data and encrypted seeds. An encrypted download
needs both the readable output and encrypted bytes for sharing. Keep the
managed folder if you want those files to stay available.

A custom profile without a configured download folder keeps managed imports
and the default preservation pool inside that profile. Set download and
preservation locations to put them on other drives.

[All guides](README.md)
