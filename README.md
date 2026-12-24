# Nova

Nova is a peer-to-peer system for sharing, searching, and preserving file
collections. Publishers sign each version of an index. Peers can store the
whole collection or selected parts. A folder is one entry with its own
metadata and file list. A torrent of the same files can share that entry.

Optional peering and encryption keys control who can receive the index and
who can read file names, metadata fields, and contents. Nova can run on a
dedicated network.

Nova includes a desktop app for Windows, Linux and macOS, a command-line client,
and a Rust library.

[Protocol specification](PROTOCOL.md) · [Write a preview](PREVIEWS.md) · [MIT license](LICENSE)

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

## Sharing an index

The first time you publish, choose **Copy index ID**. This ID stays the same
for the life of the index. Later publishes show **Published successfully**
in the status bar. In the JSON from `nova-cli publish`, share `index_id`.
The `id` field identifies the individual version.

Paste the ID or the URL of the index into **Follow index**, or run
`nova-cli follow INDEX_ID`. Nova checks the publisher's signature and chain of
versions before downloading metadata for the newest verified version it finds. Followers keep checking for updates.
For a private or encrypted index, use **Index details** to share an invite
with the required keys. Copying the ID alone grants no access.

You can copy the permanent ID again on the page of the index or in
**Index details**.

Right-click a file, a folder or a published index and choose **Copy URL** to
copy its address:

```text
nova:index:INDEX_ID                 an index
nova:index:INDEX_ID/entry/12        the entry across publications
nova:version:VERSION_HASH/entry/12  the entry in one signed publication
```

**Copy URL** follows the entry through edits. Nova selects the current row.
If the publisher removed the entry, Nova checks signed history and shows its
last published metadata and the version that removed it. Adding the same file
again gives it a new entry ID.

Choose **Copy version URL** to cite the last published state. Open that link
to read exactly that publication, including after edits or removal. You can
also right-click a change in **Index details > History** to copy its version
URL. A removal links to the preceding version, when the entry still existed.

Both kinds of entry link work in **Follow index** and in reference fields.
Nova asks before following an unfamiliar index. A URL grants no access to a
private or encrypted index. Historical reads require the signed records to
be available locally or from peers. They do not restore files or change the
version you follow.

Use `nova-cli resolve URL` to read a published record from your library as JSON.
The result includes the version URL and, for removed entries, `removed_in`.

There is no installer. Nova registers itself for `nova:` links when it starts, for
your user only: on Windows under `HKEY_CURRENT_USER\Software\Classes\nova`, on
Linux with a desktop entry in `~/.local/share/applications`, and on macOS with
Launch Services, which needs `Nova.app`. So start it once
before you use links, and again after you move it. It leaves `nova:` links alone if
another program has them, and does not register when `NOVA_DATA_DIR` is set.

To have Nova running from the start, turn on **Launch when Windows starts** in
**Settings > General**, or **Launch when you log in** on Linux and macOS. It is off at first.
Nova then starts in the tray, or minimized if a Linux desktop has none. On macOS it starts
in the menu bar. Task Manager, the startup settings of your desktop and **Login Items** in
System Settings can turn it off too.

## Verified file bridges

Nova searches your indexes. Bridges only retrieve a specific file identified
by the publisher. They have no keyword search, directory browser, crawler or
general client command interface. A client may locate peers for the exact hash.

Every bridge starts disabled. Enable only the sources you want in **Settings >
Network** or with `nova-cli bridge ID on`. Run `nova-cli settings` for IDs and
`nova-cli bridge ID off` to disable one. **Private peers only** disables all
bridges. External sources can be added only to public indexes you own.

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

## Indexes in indexes

An index can list other indexes next to files and folders. Choose
**Add > Add index** and check the ones to include. You can list public
indexes that you published or follow. Readers select or right-click the
entry and choose **Follow**. Entries for indexes in their library are green,
and a double click opens them.

An entry holds the index ID and a version, never a key. Private and
encrypted indexes therefore cannot be listed, but they can list public ones.
Publishing updates each entry to the newest version Nova knows. Followers
then receive later versions as usual. The CLI has `nova-cli add-index`.

To add something you found to an index of your own, right-click the file,
folder or index and choose **Add to index**. It works in file lists, in the
files of a folder and on indexes in the sidebar. Nothing is downloaded:
the entry points to the same contents. Download the file too if you want
readers to be able to get it from you. Entries of private and encrypted
indexes cannot be added elsewhere, and files can only be added this way to
public indexes. The CLI has `nova-cli add-from`.

## Semantic metadata

Select an entry to see **Property** and **Value** in the Metadata tab.
A reference to an entry Nova has in its library shows the name of that entry,
such as an artist. **Copy URL** in its menu copies the full `nova:` address.
Hover over a property to see its full identifier. Right-click to copy the
value or find matching entries, including ones in other indexes that use
a different display name for the same property. Double-click a Nova URL in
the Metadata tab or choose **Open Nova link** from its menu.

In your own index, choose **Edit metadata** or add a file or folder. Pick
a property such as **Title** or **Genre** and enter a value. Nova suggests
the type and creates the field when you save a value. You can also enter
a property IRI or a plain local field. A folder has one record. A listed
index has a record in its parent, separate from the publisher's description.

In **Index details** you can do the following.

- **Vocabulary** lets you add or edit properties. Leave **Display name**
  blank to derive it automatically. For example, `dct:isPartOf` appears
  as *Is Part Of*. You can call `dct:creator` *Artist* in a music collection
  and *Author* in a library. Both respond to the same `dct:creator` query.
  Changing a display name keeps the stored field and search key intact.
  When adding a property, you can explicitly bind an existing local field.
  Choose **Import** to copy the vocabulary of a public index in your library.
  Later edits to the source do not change the copy.
- **Metadata** sets the field types. A **Reference** is an absolute
  identifier such as `https://example.org/people/Ada`. Copy a Nova identifier
  from **Related** to link to a published entry.
- **Index properties** describes the index itself. Try `dct:description`
  with Text or `dct:license` with Reference.
- **Overview** can export the last published graph to JSON-LD or run a
  SPARQL query. Both use local signed records. Use complete metadata for
  graph queries. An export is readable plaintext even for an encrypted index.

The **Related** tab shows outgoing references and up to 100 backlinks
from complete local indexes. Nova resolves labels locally, including version
labels and removal notices when it has the relevant history. It never
retrieves an external context or automatically follows a reference.

### Search across publishers

**Advanced search**, next to the search box, lists the fields of your library
or of the open index, with the values they hold. Pick a field, a condition
and a value, and add as many filters as you need. An entry has to match all
of them. Nova writes the query into the search box, where you can edit it.

You can also type a query. In **All files**, try `schema:genre=ambient`, `rdf:type=schema:Book` or
`dct:issued>=2025-01-01`. A full property IRI goes in angle brackets, as in
`<http://purl.org/dc/terms/title>="Blue Sky"`. Local names still work.
`title:blue` finds values that start with the text, `title:*blue` those that
contain it. Quote text with spaces, as in `title:*"blue sky"`. A day such as
`added_at=2025-01-01` covers the whole day.
Reference equality is exact, including case. Text searches ignore case.
Peer searches use each index's local field names.

### Command line

Use your own local ID for `INDEX`. Direct property keys such as
`--fields '{"dct:title":"Blue Sky","schema:genre":"Novel"}'` create or
reuse mappings. A property in `--semantics` can include an optional
`"label":"Author"` alongside `"iri":"dct:creator"`.

An inline JSON-LD context can provide the
field definitions. Nova accepts absolute prefix definitions, aliases and
term definitions with `@id` and optional `@type`. The built-in prefixes are
`dct`, `schema`, `rdf`, `rdfs`, `xsd`, `skos` and `sh`.

```sh
nova-cli configure INDEX --semantics '{"class":"schema:Book","about":{"dct:description":"My library"}}' --context '{"title":"dct:title","author":{"@id":"dct:creator","@type":"@id"}}'
nova-cli add INDEX book.pdf --fields '{"title":"Blue Sky","author":"https://example.org/people/Ada"}'
nova-cli publish INDEX main
nova-cli search 'dct:creator=https://example.org/people/Ada'
nova-cli related INDEX 1
nova-cli context INDEX
nova-cli shapes INDEX
nova-cli jsonld INDEX > books.jsonld
nova-cli sparql 'SELECT ?g ?book WHERE { GRAPH ?g { ?book a schema:Book } }'
```

`configure INDEX --vocabulary SOURCE` imports a published vocabulary.
For explicit constraints use `--schema '{"writer":"reference"}'` with
`--semantics '{"properties":{"writer":{"iri":"dct:creator","required":true,"single":true}}}'`.
The optional `allowed` array contains permitted strings or identifiers.
`shapes` expresses these constraints as SHACL Core in JSON-LD.

SPARQL builds an in-memory dataset on demand from the latest available
signed snapshots. Each version is a named graph, and the default graph
combines them. Use `--index INDEX` to scope the data and memory used.
A query without a scope includes readable private indexes. For a taxonomy
try `SELECT ?child ?ancestor WHERE { ?child skos:broader+ ?ancestor }`.

## History

Items in your index that are new or changed since its last version have an amber
background until you publish. **Publish** is gray while nothing has changed, and
`nova-cli publish` then returns an error.

**Index details > History** lists every published version, for your own indexes
and those you follow. Select one to see which entries it added, changed and
removed. **Copy version ID** copies the full hash of the selected publication.
A double click or **Details** shows a change in full. Your own indexes
also list the changes that are not published yet.

Versions from before you followed an index are fetched from peers. Dates are
when this device published or received a version, as versions have no date.

```
nova-cli versions INDEX                # all versions
nova-cli versions INDEX 3              # what version 3 changed
nova-cli versions INDEX unpublished
```

## Transfers and peers

Select a download in **Transfers** or **All files** to see its **Files** tab.
Each file has a progress bar. Green blocks are downloaded, blue blocks are
downloading and gray blocks are still waiting. **Details** shows the transfer
status, date and location when available. Files that you never downloaded have
no bar.

An index that you help preserve has a shield in the left sidebar. It fills up
as data arrives, and its surface moves while Nova is working on it. A full
shield means that Nova holds everything you chose to preserve, or as much as fits
in the storage allocation. If peers with missing data are offline, the shield
stays partly filled and Nova tries again later. Preserved data is kept apart
from your downloads, so the files of that index still have no bar.

Right-click **Transfers** in the left sidebar and choose **Pause all transfers**,
or use the same button in the Transfers toolbar.
**Resume all transfers** leaves individually paused items paused. To pause or
resume just one download, right-click it in either list. You can also pause a
single file in **Files** while the rest of the folder continues.

Right-click a running download and choose **Download priority**. High runs
before Normal, then Low. Downloads at the same priority can run together.
Within a folder, **File priority** sets the order of its files. You can change
it before starting a download or while it runs.

**Peers** shows the current download and upload speed of each peer.

Everything peers send each other is encrypted with temporary keys, on the local
network too, and both sides prove their peer IDs. Announcements on the local
network are not encrypted. Public indexes stay public: anyone who knows one can
download it.

## Previews

Right-click a file and choose **Preview**, or use the button above **Files**. It
opens in a section at the right of the window, before the file is downloaded:
Nova fetches the parts that the preview asks for, checks them, and drops them
when you close it. Text, images, audio, video and SQLite databases have a
preview. A song or video starts with its first few MB and gets more while it
plays, up to the whole file if you play it to the end. A database of 64 MB shows
its tables after 128 KB, and you can run queries on it.

If a peer takes too long to send a part, Nova asks another one as well and takes
the first answer. If no peer has the file at the moment, the preview says so and
starts by itself once one is back.

The media type decides which preview opens: `dcat:mediaType`,
`schema:encodingFormat` or a format of Dublin Core in the metadata, else the
extension of the name. Files available only through whole-file bridges or Usenet must be downloaded first.

A preview is a web page in a web view of its own. It sees one file or folder and
nothing else, and has no access to any network. The menu at the top of the
section can give it a gamepad, the microphone, the camera, MIDI devices, mouse
capture or full screen. This lasts until you close the preview. What a page
reads could tell peers something, so while it can use the microphone or camera,
Nova fetches the whole file from front to back and ignores the order that the
page asks for. A page that does not respond for 10 seconds or that uses more
than 2 GB of memory is closed.

You can add previews for other types in **Settings > Previews**.
[Write a preview](PREVIEWS.md) explains how to make one.

Previews use WebView2 on Windows, which is part of Windows 11 and comes with
Microsoft Edge, and WebKitGTK 4.1 on Linux (`libwebkit2gtk-4.1-0`). Nova
runs without them. The WebView2 runtime is a program of Microsoft and may
contact its maker by itself, for example to look for updates. Pages cannot use
that. On Windows and Linux Nova prepares an empty web view when you select a file
that has a preview, so that it opens at once. It goes again after 10 minutes
without previews, or when you hide the window. On Linux, WebKit's own sandbox needs `bubblewrap` and user namespaces.
Without them pages have the same limits, but one that breaks out of WebKit
would have the rights of your account. On macOS previews use the WebKit of the
system and need macOS 14 or newer.

## Windows builds

From the Nova workspace root, run `cargo build --release --locked -p nova -p nova-cli`
on Windows with the MSVC toolchain. The [Cargo configuration](.cargo/config.toml)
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
[rustup](https://rustup.rs/), run:

```
mac/package.sh
```

This runs the tests, builds for both architectures and makes `Nova.app`,
`nova-cli` and a disk image in `target/mac`, signed for this Mac only. To give
it to others, sign it with your Developer ID and have Apple notarize it:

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

The [release workflow](.github/workflows/sign.yml) starts manually from
main. It rebuilds the chosen platforms and tests them before requesting
approval to sign on fresh runners. Windows signs each executable before
packaging, then signs the MSI. macOS signs the app, CLI and DMG with
Developer ID, waits for Apple's notarization and staples the ticket.
Only `windows-signed` and `macos-signed` are distribution artifacts.
Publishing a GitHub Release is a separate step.

[Azure Pipelines definitions](.azure/) are available for maintainers who
use Azure DevOps.

## Limits

Speed and storage limits are sliders with a text box. Drag a slider all the
way right for **Max**, which removes the limit, or type an exact amount such
as `750 KB` or `50 GB`. Storage sliders end at the size of the drive.

Lists have no pages and no limit for files in your library. Searches of peers
and of lightweight indexes list up to 100,000 matches. Transfers keeps the last
100,000 finished entries.

## Keys

**Settings > Keys** lists every signing, peering and encryption key. Nova
encrypts them, and the peer identity, with a master key that the system
keeps for your account: Credential Manager on Windows, Secret Service
(GNOME Keyring or KWallet) on Linux, the login keychain on macOS. A copied profile folder does not
reveal them. Programs that run under your account still can.

Signing keys can also use a passphrase, or ask before each publish with Windows
Hello on Windows, and with Touch ID or your password on macOS. On macOS the
login keychain holds the secret for this and Nova asks before it reads it. That is
weaker than Windows Hello, where the key never leaves the hardware. Without a keystore, such as on a server, keys
without a passphrase are stored unencrypted. `nova-cli keys` shows which
protection applies. `NOVA_KEYSTORE=0` stores new keys without the keystore.

To move keys to another device, or to back them up:

```
nova-cli keys export keys.json
nova-cli keys import keys.json
```

A passphrase encrypts the whole file, including names. Signing keys that
have their own passphrase keep it. The file holds no indexes and no peer
identity, since each device needs its own. Keep a backup: reinstalling the
system or losing the account also loses the master key.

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
