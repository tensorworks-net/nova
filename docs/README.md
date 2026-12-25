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
2. Choose **Follow index** and paste the ID, URL or invite. Check a new
   publisher's signing key with them through a separate trusted channel.
3. Open the index and search for a file. Use **All files** to search across
   indexes. Select a result to see its metadata and related records.
4. Choose **Preview** to inspect a file or **Download** to keep a copy.

On the command line, replace the placeholders with the permanent index ID
and the public signing key you verified.

```sh
nova-cli follow INDEX_ID --trust PUBLIC_KEY
nova-cli search 'dct:creator=urn:team:delta'
```

The example query finds records that name the Delta survey team as creator.
Use a creator ID from your own collection to try it.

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
