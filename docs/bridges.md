# Bridges

Bridges let you bring files from other networks into a Nova index. Search
works on the catalog you publish. During a transfer, a bridge can locate
peers for an exact hash or fetch a specific file from another source.
Bridges have no external keyword search, directory browser, crawler or
general client command interface.

Every bridge starts disabled. Enable only the sources you want in **Settings >
Network** or with `nova-cli bridge ID on`. Run `nova-cli settings` for IDs and
`nova-cli bridge ID off` to disable one. **Private peers only** disables all
bridges. External sources can be added only to public indexes you own.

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

### Seeding

Nova seeds every torrent that you download for as long as it runs, and starts
again when you open it the next time. This includes v2 torrents. It seeds from
the copy that it keeps for other Nova peers, so seeding takes no space of its
own. The files in your downloads folder are a separate copy that you can move,
change or delete.

Select a torrent and choose **Stop seeding** to end it and delete Nova's copy.
`nova-cli seeding` lists what is seeded, and `nova-cli seeding --stop INFOHASH`
ends one. Clear **Keep seeding** in **Settings > Network** to seed nothing.
Volunteer copies are never seeded to BitTorrent.

### Connections

Peers connect over TCP and uTP, with IPv4 and IPv6. Nova chooses a port the
first time and keeps it. Downloads use the port after it. **Open ports on the
router** asks your router over UPnP to let peers in at both. The router closes
them again up to 30 minutes after Nova quits. If your router does not support
UPnP, forward both ports to this computer yourself. You can change the port in
**Settings > Network** or with `nova-cli bittorrent --port 28000`.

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

When you open a torrent, Nova shows what it is and asks which of your public
indexes to add it to. The first choice is an index named **Torrents**, which
Nova creates if you have none. **Download now** also starts the download. The
index stays on your computer until you publish it. A torrent that the index
already has is not added twice.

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
| `http` | `https://host/path/file` or `http://host/path/file` | Direct public URL only. No login, query, fragment, proxy or redirect. Prefer HTTPS. |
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
