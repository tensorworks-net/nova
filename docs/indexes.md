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
`NOVA_DATA_DIR`.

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
