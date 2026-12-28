# Sharing an index

The first time you publish, choose **Copy index ID**. This ID stays the same
for the life of the index. Later publishes show **Published successfully**
in the status bar. In the JSON from `nova-cli publish`, share `index_id`.
The `id` field identifies the individual version.

Paste the ID or the URL of the index into **Follow index**, or run
`nova-cli follow INDEX_ID`. Nova checks the publisher's signature and chain of
versions before downloading metadata for the newest verified version it finds.
Followers keep checking for updates. For a new signer, [verify the public
key](README.md#follow-a-collection) before approving it.
For a private or encrypted index, use **Index details** to share an invite
with the required keys. Copying the ID alone grants no access.

You can use **Copy index ID** again from the index's context menu or
**Index details**.

For an index you follow, open **Index details > Overview** and toggle
**Lightweight follow**. With it on, Nova fetches metadata as needed.
Turn it off to fetch the complete metadata and keep it current. The window
stays open and shows the resulting mode. If a fetch fails, the previous
mode stays selected. Storage-only invites need a reading key to fetch
complete metadata.

## Shared publishing

For a personal index, choose one key and publish as usual. You can add
people later without changing the 64-character index ID. Everyone needs a
version of Nova that understands shared publishing to read shared updates.

1. Ask collaborators to generate their own keys in **Settings > Keys**.
   Have them send you their **public** keys and verify them independently.
2. On **Create index**, enter an index name. Choose **+ Signing key** and
   select your existing key or **Generate new key**. Generating a signing key
   saves it immediately. If your local key is the first signer, it can publish
   files and manage permissions by default.
3. Choose **+ Signing key > Paste public key** for each collaborator. Select a
   signing key in the table to change its permissions. When several keys have
   the same permission, choose how many signatures it requires. Leave the add
   and remove roles empty to reserve those changes for root.
4. Choose **Create index** to save the draft. Nothing is published yet.
   You can also skip adding signing keys and choose one at first publication.
5. Open **Index details > Publishing keys**. Each row shows the roles
   granted to a key. Select a row and click a role to grant or remove it.
   Use **Add public key** for a collaborator, **Generate key** for a new
   local key or **Copy public key** for the selected row. Set the number
   of signatures required for each role below the table.
6. For a draft, choose **Save publishing keys**. First publication signs
   content and permissions together. For a published index, choose
   **Review and publish**, check the changes and select the signing keys
   before choosing **Publish**. Pending file edits stay local. Canceling
   the review takes you back to the editor with your choices intact.

On an index you follow, **Publishing keys** shows the current roles and
signature requirements. You can copy a public key here. To change permissions,
use an authorized working copy.

| Role | What it allows |
| --- | --- |
| Publish files | Publish files, folders, names and metadata |
| Add publishers (mint) | Authorize additional public keys to publish |
| Remove publishers (revoke) | Remove publishing permission from a key |
| Root administrators | Change any role or threshold and replace lost keys |

The first owner starts with all four roles. Remove the same key from every
role it should lose. A root can grant itself publishing access and a mint
key can authorize a new key its holder controls. Keep backups of enough
root keys to meet the threshold. Losing that many approvals can lock you
out of administration. Each approval threshold must be achievable on one
device. Nova does not gather signatures over the network.

Revocation applies to later versions. Previously signed versions remain
valid. Peering and encryption keys control separate access. Public keys
and roles are visible to peers storing the index, even for encrypted data.
The founding key shown in **Index details** identifies the original trust
relationship. Check **Publishing keys** for current permissions.

### Publishing from another device

Follow the index with complete metadata and open **Index details > Create
working copy**. You need a listed key and, for encrypted content, its
reader key. Open the editable copy under **My indexes**. Use **Update
working copy** before editing and whenever another publisher has published.
Updates preserve disjoint entry edits. Conflicting edits stop the update
and leave the local copy intact. Coordinate with other writers before
publishing, especially when offline. Reachable peers can report newer
versions, but two disconnected devices can still sign competing histories.
Nova stops when it detects a fork. It cannot merge published branches.

### Command line

Use `nova-cli publishing-keys INDEX` to inspect the policy and current
version. Save just the `policy` object as JSON. For first publication you
can create the file directly. Replace the placeholders with full public
keys from `nova-cli keys`.

```json
{
  "publish": {"keys": ["OWNER", "WRITER"], "required": 1},
  "mint": {"keys": ["ISSUER"], "required": 1},
  "revoke": {"keys": ["REVOKER"], "required": 1},
  "root": {"keys": ["OWNER"], "required": 1}
}
```

```sh
nova-cli publish LOCAL_ID owner --policy policy.json
nova-cli publishing-keys LOCAL_ID
nova-cli publish LOCAL_ID issuer --policy edited.json --parent REVIEWED_VERSION_HASH
nova-cli checkout FOLLOWED_INDEX_ID
nova-cli checkout LOCAL_ID
nova-cli publish LOCAL_ID writer
```

Use `--also KEY_NAME` once for each additional signature. With
`--passphrase-stdin`, supply one line per protected key in argument order.
Use `nova-cli versions INDEX` to see which keys approved each version.

## Link to an entry

Right-click a file, a folder or a published index and choose **Copy URL** to
copy its address.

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

## Open Nova links

Start Nova once before opening links, and again if you move it. The app
registers the `nova:` scheme for your account. On Windows it uses
`HKEY_CURRENT_USER\Software\Classes\nova`, on Linux a desktop entry in
`~/.local/share/applications`, and on macOS Launch Services with `Nova.app`.
Nova skips registration if another program owns the scheme or you set
`NOVA_DATA_DIR`. To turn it off, or to take the scheme from another program,
use **Open nova: links** in **Settings > General**. Nova can also
[open magnet links and torrent files](bridges.md#open-torrents-with-nova).

To have Nova running from the start, turn on **Launch when Windows starts** in
**Settings > General**, or **Launch when you log in** on Linux and macOS. It is off at first.
Nova then starts in the tray, or minimized if a Linux desktop has none. On macOS it starts
in the menu bar. Task Manager, the startup settings of your desktop and **Login Items** in
System Settings can turn it off too.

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
files of a folder and on indexes in the sidebar. The new entry points to
the same contents. Download the file separately to serve it to readers.
Entries of private and encrypted indexes cannot be added elsewhere, and
files can only be added this way to public indexes. The CLI has
`nova-cli add-from`.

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

[All guides](README.md)
