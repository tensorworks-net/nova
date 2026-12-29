# Get started with Nova

An **index** is a searchable catalog of files and folders. You can follow an
index without downloading the files it describes. A publisher signs each
update, and readers keep using the same index ID.

Nova includes a desktop app for Windows, macOS and Linux, a command-line
client and a Rust library. [Install Nova](install.md) or [build it](building.md)
to start.

## Follow a collection

1. Get the index ID or a Nova URL from the publisher. For a private collection,
   ask for an invite with the keys you need.
2. Choose **Follow index** and paste the ID, URL or invite. Nova opens the
   index directly. In **Index details**, you can copy the **Index ID** and
   **Founding key** to verify them with the publisher through a trusted channel.
3. Search for a file. Use **All files** to search across
   indexes. Select a result to see its metadata and related records.
4. Right-click a file and choose **Preview** to inspect it, or choose
   **Download** to keep a copy.

On the command line, replace the placeholders with the permanent index ID
and the public signing key you verified.

```sh
nova-cli follow INDEX_ID --trust PUBLIC_KEY
nova-cli search 'dct:creator=urn:team:delta'
```

The example query finds records that name the Delta survey team as creator.
Use a creator ID from your own collection to try it.

## Choose file columns

Right-click a file, a column heading or empty space in the list and choose
**Edit columns**. Check the columns you want to see. Select a checked row
and use **Move up** or **Move down** to change its position from left to
right. Choose **Apply** to save, or **Restore defaults** and then **Apply**
to return to the original columns.

Each index has its own layout. Its list includes the properties in its
[vocabulary](semantics.md) and local metadata fields. **All files** has a
separate layout that draws from all your indexes. Search by label, property
or index name. If one index calls `dct:creator` “Artist” and another calls
it “Author”, both appear in the **Creator** column. Files without a value
have a blank cell. These choices stay in your profile and leave the
published indexes unchanged.

## Publish a collection

1. Choose **Create index** and give it a name. Nova uses the local network and
   public internet by default. Use **+ Peering key** or **+ Encryption key**
   for [restricted access](settings.md#access-to-an-index). These choices
   are permanent. To [set up shared publishing](indexes.md#shared-publishing),
   add signing keys and select each row to edit its permissions. Select
   **Create index**.
2. Choose **Add > Add files** or **Add > Add folder**. A folder gets one
   entry with its own file list. Use **Edit metadata** to describe an entry.
3. Choose **Publish**. If you need a signing key, choose **Generate key**,
   protect it and return to **Publish**. [Back up your key](settings.md#keys)
   so you can sign future updates. For a team, check **Set up shared
   publishing first** to [choose roles](indexes.md#shared-publishing).
4. Choose **Copy index ID** to share a public index. Keep Nova running so
   peers can fetch it. To share a restricted index, use an invite from
   **Index details**.

## Guides

| Guide | What you can do |
| --- | --- |
| [Install Nova](install.md) | Install, update or remove Nova, and check a download. |
| [Indexes and links](indexes.md) | Share an index, link to a particular entry or publication, and inspect history. |
| [Semantic search](semantics.md) | Map fields to shared properties, trace references and query signed records with SPARQL. |
| [Preservation](preservation.md) | Offer storage, coordinate copies and check coverage. |
| [Transfers and previews](transfers.md) | Inspect files, manage downloads and set limits. |
| [Bridges](bridges.md) | Import torrents and verified files from Usenet, IPFS and other sources. |
| [Discovery, keys and profiles](settings.md) | Set up a private network, manage keys and find your local data. |
| [Build Nova](building.md) | Build the app and CLI, package installers and test releases. |

For developers, see the [protocol](../PROTOCOL.md), [preview API](../PREVIEWS.md)
and [scale tests](../scale/README.md).
