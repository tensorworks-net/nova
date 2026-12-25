# Preserve a collection

A catalog can still answer searches after the last copy of a file goes
offline. Preservation lets you contribute disk space to keep the records,
the files or both available to other peers.

## Offer storage

1. [Follow an index](README.md#follow-a-collection), then select it and
   choose **Preservation**.
2. Set **Storage allocation** for this index. Choose **Host searchable
   metadata**, **Host file contents** or both. You can set storage locations
   and limits for all indexes in **Settings > Preservation**.
3. **Prioritize under-replicated data** favors pieces with fewer known
   copies. **Automatically follow updates** keeps up with new publications.
4. Leave **Action** set to **Apply** and choose **Continue**. Keep Nova
   running to receive and serve verified data.

Nova compresses what it preserves when that saves space, and sends it to other
peers in that form. Text, tables, databases and programs take between a
tenth and a half of their size, so an allocation holds two to ten times as much of
them. Photos, video, archives and encrypted indexes stay as they are. Sizes in
Nova count the space used on disk.

For example, three peers could each preserve a different third of the
[Mill Bend scan](semantics.md#trace-a-scan-through-two-reports).
A reader can assemble the file when every piece is available.
If one peer goes offline and holds the only copy of a piece, the reader has
to wait for that piece.

## Check coverage

An index that you help preserve has a shield in the left sidebar. It fills up
as data arrives, and its surface moves while Nova is working on it. A full
shield means that Nova holds everything you chose to preserve, or as much as fits
in the storage allocation. If peers with missing data are offline, the shield
stays partly filled and Nova tries again later. Preserved data is kept apart
from your downloads, so it does not fill the [download progress bars](transfers.md).

Reopen **Preservation** and choose **View health** to check records,
chunks and replica counts. **Stop and reclaim storage** releases the space
used for preservation. Your saved downloads and files you published stay
in place.

## Coordinate a group

A preservation group mirrors metadata and divides file storage among
members. On each machine, enable both hosting options and choose
**Advanced settings**. Leave **Partitions** blank.

- Use the same **Preservation group** name and **Target replicas** on every
  member. The default target is four copies in a group and three otherwise.
- Give machines that could fail together the same failure domain, such as
  `building-a`. Nova tries to spread copies across failure domains.
- If you restrict membership, use the same list of allowed peer IDs on
  every machine, including each member's own ID.

Check health after the peers have connected. Meeting the target depends on
the available peers, their storage limits and which pieces they can reach.

## Command line

For an index you already follow, allocate 5 GB, check coverage and start
serving. You can run the status command again later to check progress.

```sh
nova-cli replicate INDEX_ID --budget 5GB
nova-cli replication status
nova-cli serve
```

Use `--metadata-only` or `--content-only` to choose what to keep outside a
group. Use `--full` in place of `--budget` to remove the per-index limit.
The global storage limit still applies. An enabled [BitTorrent bridge](bridges.md)
may contact external peers for missing pieces.

[All guides](README.md)
