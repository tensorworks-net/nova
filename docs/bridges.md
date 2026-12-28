# Bridges

Bridges let you bring files from other networks into a Nova index. Search
works on the catalog you publish. During a transfer, a bridge can locate
peers for an exact hash or fetch a specific file from another source.
Bridges have no external keyword search, directory browser, crawler or
general client command interface.

Every bridge starts disabled. Enable only the sources you want in
**Settings > Bridges** or with `nova-cli bridge ID on`. Run `nova-cli settings`
for IDs and `nova-cli bridge ID off` to disable one. **Settings > Peers >
Private peers only** pauses all bridges without clearing your selections.
External sources can be added only to public indexes you own.

## Connection

**Settings > Connection** applies to the entire Nova profile. The desktop
and CLI use it for Nova peer traffic and public discovery, web mirrors,
Gnutella2, Usenet, BitTorrent peers, magnet links and trackers.

Choose **SOCKS4**, **SOCKS5** or **HTTP**, then enter the host and port.
SOCKS5 can look up destination names through the proxy. HTTP proxies
resolve names themselves and must support CONNECT for TCP tunnels.
SOCKS4 requires IPv4 and local name resolution. Use a trusted proxy that
blocks private destinations. Nova cannot inspect the address a proxy
chooses when it resolves a hostname.

For SOCKS5 or HTTP authentication, enter a username and password.
**The password is stored unencrypted in the local profile.** The CLI
accepts one line on standard input and omits the password from its output.
Changing the proxy server, type or username requires reentering the
password. Disabling authentication clears it.

```sh
nova-cli connection --list-interfaces
nova-cli connection --proxy-type socks5 --proxy 127.0.0.1:1080 --proxy-lookup on
nova-cli connection --proxy-username example --proxy-password-stdin
nova-cli connection --proxy off
```

To use a VPN, connect it first and select its **Network interface**.
Optionally bind to one of its IP addresses. Enter a DNS server reachable
over that interface for hostnames, including proxy hostnames. Without a
DNS server, use numeric addresses or a numeric proxy with remote lookup.
Nova blocks new connections if the chosen interface or address disappears.
It does not start the VPN or change routing for other applications.

```sh
nova-cli connection --interface wg0 --dns-server 10.0.0.1
nova-cli connection --bind-ip 10.0.0.2
nova-cli connection --interface off --bind-ip off --dns-server off
```

With an interface or IP binding alone, BitTorrent can use incoming and
outgoing TCP and µTP, UDP trackers and the public DHT on that connection.
Set a DNS server for DHT bootstrap names and tracker hostnames. Private
torrents skip DHT. Nova does not request router port forwarding on a VPN.

With a proxy, BitTorrent uses outbound TCP and HTTP or HTTPS trackers.
This also applies when the proxy itself is bound to an interface.
For Nova’s own peer network, both settings disable LAN announcements,
UDP discovery, incoming connections, QUIC and router forwarding. Nova
blocks requests to external clients such as Kubo, aMule, AirDC++ and
slskd because they manage their own network connections.
Pause active transfers before changing routes and retry interrupted jobs.
Restart Nova to restore LAN discovery and incoming connections after
removing a binding or proxy.

## BitTorrent

Enable the BitTorrent bridge and choose **Import torrents** to add a
torrent's file list to an index. You can also import from the command line.

```sh
nova-cli bridge bittorrent on
nova-cli import INDEX survey.torrent
```

Nova supports v1, hybrid and v2 torrents. You can search the file list
before downloading any pieces. Nova checks incoming pieces against the
torrent's hashes. A folder and a matching torrent can share one index entry.
The enabled bridge may contact trackers, the DHT and BitTorrent peers
during downloads and preservation. Use `nova-cli bridge bittorrent off`
to stop contact with BitTorrent peers.

### Create a torrent

Open one of your public indexes and choose **Add > Create torrent**. Choose
a file or folder, enter any tracker URLs separated by spaces, then choose a
new output file. Creation works with the bridge off. Nova writes a v1
`.torrent` file and leaves the original data in place. A folder can include
empty files but needs some data. Leave out symbolic links and special files.

Select **Add to this index and seed in place** to start sharing. The
index stays local until you publish it. A **Private torrent** requires a
tracker, disables DHT discovery for that torrent and prevents publishing
an index containing it. Anyone with the `.torrent` file can see all its
tracker URLs, including any personal keys.

```sh
nova-cli create-torrent ./survey survey.torrent
nova-cli create-torrent ./report.pdf report.torrent --tracker https://tracker.example/announce --seed INDEX
```

Repeat `--tracker` to include more trackers. Add `--private` to mark the
torrent private. Choose a fresh output path. Nova never replaces an existing
file when creating a torrent.

### Seed data you have

Import the torrent, select its entry and choose **Seed existing data**.
For a single file, choose that file. For a folder, choose the directory
that contains the listed files, with their relative paths intact. Other
files in that directory are left alone. Nova checks all pieces, including
ones that cross files. If verification fails, the entry stays in the index
and Nova adds nothing to the seed list.

```sh
nova-cli bittorrent on
nova-cli seed-torrent INDEX survey.torrent ./survey
nova-cli serve
```

`seed-torrent` adds the torrent if needed. It also works with v2 and hybrid
torrents. Leave the desktop app or `nova-cli serve` running to seed. They
share the same seed list when using the same profile.

### Monitor transfers and set limits

Select a torrent in an index or an active download in **Transfers** and
open **Details**. Nova shows connected peer addresses, tracker hosts,
uploaded bytes, ratio, time seeded and time left. Tracker URLs omit paths
and query strings here. Download estimates need a transfer rate. A seed
with a time limit shows the remaining active time.

During a download, **Peers found** counts candidate addresses. **Connecting**
shows pending attempts and **Connected peers** counts established connections.
**DHT** shows the number of routing nodes, which may have no pieces of this
torrent. **Tracker endpoints** counts eligible tracker destinations. A tracker
can still time out or return an empty list. The CLI exposes these diagnostics
in the `discovery` object of `torrent-status`.

When downloading through a proxy, Nova reports the bytes transferred in
that session to the tracker. Finishing a selection in a folder counts
as completing the torrent only when Nova holds all its verified files.
Tracker updates are best effort. Turning off BitTorrent or changing the
connection can prevent a final update.

```sh
nova-cli torrent-status INDEX FILE_ID
nova-cli seeding
nova-cli seeding-limits --ratio 1.5 --minutes 120
```

The CLI reads live activity from this profile, including another running
client. Run `torrent-status` again to refresh it. A null
`time_left_seconds` means the estimate is unavailable or no timer is set.

By default Nova keeps seeding downloaded torrents whenever it runs.
[Seeding Limits](settings.md#seeding-limits) applies the same ratio and
time settings to Nova and BitTorrent. Each torrent's ratio divides uploaded
payload bytes by the size of the data held for seeding, including files you
supplied. Choose **Settings > BitTorrent > At a seeding limit** to set the
torrent action. The default stops that torrent at the first limit.

```sh
nova-cli seeding-limits --inactive-minutes 30 --require-all on
nova-cli bittorrent --seed-action stop
nova-cli seeding-limits --ratio 0 --minutes 0 --inactive-minutes 0
```

The stop action keeps your files. Remove retires the seed. Remove and
delete also frees unneeded seed data in Nova’s store. Super seeding
advertises individual pieces to peers. **Stop seeding** or
`nova-cli seeding --stop INFOHASH` stops sharing the torrent and leaves
your files in place. Deleting a transfer also stops BitTorrent seeding
for the files it saved, even when you keep the downloads. Clearing history
leaves seeds intact.

Nova reads downloads and verified local torrent files directly from disk.
Keep them connected and unchanged while seeding. Use **Set location…**
to move a download so Nova can follow it. If you move an original outside
Nova, use **Seed existing data** again to verify its new location.

Removing the last listing of a torrent from your own indexes also
stops seeding it and leaves your files intact. Turning off BitTorrent in
**Settings > Bridges** pauses all BitTorrent activity and preserves the seed
list. Volunteer copies are never seeded to BitTorrent.

### Connections and queueing

The earlier `nova-cli bittorrent --proxy` option updates the same
[app-wide connection](#connection). Existing SOCKS5 profiles migrate
automatically. Use **Settings > BitTorrent** for the peer protocol, connection
limits and upload slots. Open **IP filtering** to select a local filter file
and ban individual addresses. Separate
manual IP addresses with spaces. **Apply to trackers** filters tracker
addresses visible to Nova. **Reload filter** rereads the file.
**BitTorrent > Peer discovery** controls DHT, peer exchange, local discovery and anonymous mode.
Private torrents skip public discovery. Anonymous mode hides client identifiers
where possible. Peers can still see the address you connect from.

On a direct connection, public torrents can find peers through trackers and
the DHT at the same time. For direct downloads with the default discovery
settings, Nova saves the DHT routing table in the profile to speed up the
next start. Anonymous mode skips that cache. When you open a public magnet
link, Nova keeps eligible peer addresses in memory for up to five minutes
for the first download using the same settings. Importing a newer copy of
the same torrent can add local trackers without changing the published index.

**BitTorrent > Torrent Queueing** caps checking, downloads, uploads and the combined
number of active torrents. Downloads take priority over seeds. You can
exclude slow torrents using separate rate thresholds and a common timer.
Zero clears a limit. Additional trackers under **BitTorrent > Trackers** apply
only to public torrents. **Append trackers from list URL** reads up to
64 tracker addresses, one per line, when you save a new list URL. Nova
caches the list locally. Use `--tracker-list-url off` to remove it.

```sh
nova-cli bittorrent --protocol tcp --max-connections 300 --connections-per-torrent 60
nova-cli bittorrent --upload-slots 12 --slots-per-torrent 3 --filter-path blocklist.p2p
nova-cli bittorrent --dht off --pex off --local-discovery off --anonymous on
nova-cli bittorrent --queueing on --max-downloads 3 --max-uploads 3 --max-active 5
nova-cli bittorrent --ignore-slow on --slow-download-kib 2 --slow-upload-kib 2 --slow-seconds 60
nova-cli bittorrent --append-trackers on --tracker https://tracker.example.org/announce
nova-cli bittorrent --tracker-list-url https://example.org/trackers.txt
```

With direct connections, peers use TCP and uTP, with IPv4 and IPv6. Nova chooses a port the
first time and keeps it. Downloads use the port after it. **Settings > Connection >
Use UPnP port forwarding from my router** applies to Nova and enabled bridges.
Nova requests mappings for the listening protocols, renews them while active
and requests removal when forwarding stops. If your router does not support
UPnP, you can forward the BitTorrent ports to this computer yourself. You can change the port in
**Settings > BitTorrent** or with `nova-cli bittorrent --port 28000`.

### Private trackers

The links of many trackers contain a personal key. Nova keeps the trackers of
private torrents, and links that look personal, in a file on this computer and
out of the index. An index with a private torrent cannot be published. Peers of
a private torrent only come from its own tracker.

If you published such a torrent with an older version of Nova, others can have
its tracker links. Ask the tracker for a new key.

### Open torrents with Nova

Turn on **Open magnet links** or **Open .torrent files** in **Settings >
General** to make Nova the default program for them. Both are off at first.
If you turn one off again, the program that you used before gets it back.
When Windows already has a default for them, only you can change it. Nova
then opens the settings of Windows, where you choose Nova.

Opening a `.torrent` file or magnet link takes you to **Transfers** and starts
the download in your default folder. Nova saves the transfer in its queue
without creating or changing an index. Opening the same torrent again while
it is queued or its saved copy is present skips the duplicate. To include a
torrent in an index, import it explicitly from that index.

With the BitTorrent bridge enabled, the CLI can also download directly.

```sh
nova-cli download-torrent survey.torrent --output ./downloads
nova-cli download-torrent "$MAGNET_LINK"
```

A magnet link only holds a hash, so Nova asks BitTorrent peers for the list of
files, for up to three minutes. Links for v2 torrents do not work this way. Use
the .torrent file for those. If the BitTorrent bridge is off, Nova asks before
it turns it on. Nothing contacts a peer before you agree.

## Verified file bridges

Use the CLI to add an exact source. For example, with a local Kubo node on
API port 5001 and a known file CID, byte count and BLAKE3 hash, run

```sh
export NOVA_KUBO_PORT=5001
nova-cli bridge ipfs on
nova-cli import-source INDEX "ipfs://CID" dataset.bin BYTE_COUNT BLAKE3_HEX
```

To attach another source to an existing entry, choose the file or a single
folder member. Enable its bridge first.

```sh
nova-cli bridge http on
nova-cli attach-source INDEX FILE_ID "https://files.example/dataset.bin"
nova-cli attach-source INDEX FOLDER_ID "https://files.example/data.bin" --path subdir/data.bin
```

Replace the uppercase placeholders with your own values. Quote the locator,
especially ED2K links containing pipes. Nova retrieves the complete file before
adding a source. New imports require a nonempty file of known length and an
independent BLAKE3 hash. Attachments use the existing native root or verify
every byte against complete torrent pieces. A filename, URL, client-reported
success or legacy hash alone cannot authorize adoption.

Publishing shares the exact locators, including any usernames and paths.
Keep secrets out of them. The signed entry retains previous mirrors and its
torrent. Downloads try Nova first, then the torrent, then enabled exact
links in attachment order, then Usenet. A successful download becomes a
native Nova copy that other readers can use without the bridge. The six
adapters below fetch whole files on import or download. Preview and
background preservation do not start these external transfers.

### Exact locators and local configuration

Set these environment variables on the machine doing the retrieval. Local
API calls use HTTP on 127.0.0.1. Credentials, local ports, paths and client
settings are never part of the published locator.

| ID | Exact locator | Local configuration |
| --- | --- | --- |
| `http` | `https://host/path/file` or `http://host/path/file` | Public URL only. No login, query, fragment or redirect. Prefer HTTPS. |
| `ipfs` | `ipfs://CID` | Set `NOVA_KUBO_PORT` to the local Kubo API port. Nova calls only `cat` for a raw or UnixFS file CID. |
| `ed2k` | ED2K file link, shown below | Set `NOVA_AMULECMD` to the absolute amulecmd executable and `NOVA_AMULE_INCOMING` to the absolute incoming folder. Configure local aMule or aMuled with Kad or ED2K and noninteractive amulecmd access in remote.conf. |
| `dc` | `urn:tree:tiger:TTH` | Set `NOVA_AIRDC_PORT`, `NOVA_AIRDC_USER`, `NOVA_AIRDC_PASSWORD` and `NOVA_AIRDC_INBOX`. AirDC++ needs access to the same absolute inbox and connected hubs. To provide a known source, set both `NOVA_AIRDC_CID` and `NOVA_AIRDC_HUB`. |
| `soulseek` | `slsk://USER/SHARE/DIR/FILE` | Set `NOVA_SLSKD_PORT`, `NOVA_SLSKD_API_KEY` and `NOVA_SLSKD_DOWNLOADS` to the absolute completed download folder. Use a logged-in slskd with batch transfers and destination support. Use literal spaces and forward slashes in the quoted locator. |
| `gnutella2` | `urn:sha1:SHA1_BASE32` | Set `NOVA_G2_PEERS` to comma-separated public IP:port sources. Nova requests the exact URN from up to 16 peers. It does not query hubs. |

For ED2K, use a plain file link such as
`ed2k://|file|sample.bin|3|a448017aaf21d8525fc10ae87aa6729d|/`.
TTH and SHA-1 URNs use uppercase unpadded base32, 39 and 32 characters
respectively. IPFS uses a canonical CID. Use a bare file CID, without
an IPNS name or directory path.

**Client queues.** aMule, AirDC++ and slskd manage their own downloads.
Their bandwidth, storage and sharing policies apply, including to files
that Nova later rejects. Use dedicated inboxes outside shared directories
where supported. Nova waits up to two minutes for the exact output file.
Retry once the transfer has finished if it takes longer. Stopping Nova or
disabling a bridge does not cancel a job already submitted to another
client. Nova leaves those files in place. No other queue entries or shared
directories are enumerated.

## Verified Usenet mirrors

Use the CLI to import one yEnc file from an NZB or attach a posting to an
existing entry in a public index you own. Nova fetches the entire selected
posting once and checks it before changing the index. A new file requires
its exact decoded byte count and an independently obtained BLAKE3 digest.
An existing entry supplies its own native root or torrent piece hashes.
A torrent-only file that shares a piece with a neighbour needs a verified
native root first. You can link the complete matching folder with `add`.

Set `NOVA_NNTP_HOST` to the provider hostname. Nova uses TLS on port 563
unless you set `NOVA_NNTP_PORT`. If login is required, supply
`NOVA_NNTP_USER` and `NOVA_NNTP_PASSWORD` in the process environment.
These settings stay local. Enable **Usenet bridge** in Settings or run
`nova-cli usenet on`. Choose the command that fits the entry.

```sh
nova-cli import-nzb INDEX release.nzb dataset.bin BYTE_COUNT BLAKE3_HEX
nova-cli attach-nzb INDEX FILE_ID release.nzb
nova-cli attach-nzb INDEX FOLDER_ID release.nzb --path data/part.bin --number 2
```

`--number` counts files in the NZB from 1 and defaults to the first.
Repeat `attach-nzb` to add another verified posting. Publish the index
as usual. Publication shares the article IDs and their hashes with readers.
Nova stores the bytes as native files and preserves the article maps as
native content. Readers can download from Nova without a provider account.

With Usenet configured, Nova samples torrent peers for
a bounded time so an inactive swarm cannot block fallback. Nova needs
the article map locally or from a Nova peer for the first recovery.
It reuses complete matching articles from staged downloads, checks each
new article and verifies the final native root before sharing the file.

The Usenet bridge is off by default. Enabling it lets downloads contact
your provider and consume your allowance. Background preservation uses
Nova's verified ranges and does not initiate Usenet requests. Use
`nova-cli usenet off` to disable Usenet. Private indexes and **Private
peers only** exclude this bridge. The importer handles the posted bytes
directly, without archive extraction or PAR2 repair.

[All guides](README.md)
