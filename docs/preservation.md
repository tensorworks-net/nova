# Preserve a collection

A catalog can still answer searches after the last copy of a file goes
offline. Preservation lets you contribute disk space to keep the metadata,
the files or both available to other peers.

## Offer storage

1. [Follow an index](README.md#follow-a-collection), then select it and
   choose **Preservation**.
2. On the **Settings** tab, set **Storage allocation** for this index. Choose **Host searchable
   metadata**, **Host file contents** or both. You can set storage locations
   and limits for all indexes in **Settings > Preservation**.
3. **Prioritize under-replicated data** favors pieces with fewer known
   copies. **Automatically follow updates** keeps up with new publications.
4. Choose **Preserve**. Keep Nova running to receive and serve verified
   data.

New desktop profiles start with a managed folder inside Downloads unless
you choose another preservation location. Changing the download folder
later leaves existing replicas in place. Use **Settings > Preservation**
to move them. **Transfers** then shows **Preserved data** with a progress bar
until everything is in the new location. Right-click the row and choose
**Cancel move** to keep it where it was.
Both public and private indexes use these locations and
share their limits. Nova keeps the policy for each index in the profile.

Nova compresses what it preserves when that saves space, and sends it to other
peers in that form. Text, tables, databases and programs take between a
tenth and a half of their size, so an allocation holds two to ten times as much of
them. Photos, video, archives and encrypted indexes stay as they are. Sizes in
Nova count the space used on disk.

When you preview or download a file yourself, Nova reads what you preserve of it
from your disk and asks peers only for the rest.

For example, three peers could each preserve a different third of the
[Mill Bend scan](semantics.md#trace-a-scan-through-two-reports).
A reader can assemble the file when every piece is available.
If one peer goes offline and holds the only copy of a piece, the reader has
to wait for that piece.

## Check storage

Open **Settings > Preservation** to see how much space each index uses.
Match each colored segment to **Storage by index**. Pale gray shows the
remaining allocation. Shared chunks count once under **Shared or other
storage**, along with any stored data outside the listed indexes. If a drive
is offline, Nova may show an estimate based on saved usage.

The bar previews changes to the overall limit. If every location has a
limit, their combined capacity also caps the allocation. With neither cap,
Nova uses the combined index budgets when all are finite. Otherwise, the
bar shows the distribution of used space and reports no allocation limit.

## Check coverage

An index that you help preserve has a shield in the left sidebar. It fills up
as data arrives, and its surface moves while Nova is working on it. A full
shield means that Nova holds everything you chose to preserve, or as much as fits
in the storage allocation. If peers with missing data are offline, the shield
stays partly filled and Nova tries again later. Preserved data is kept apart
from your downloads, so it does not fill the [download progress bars](transfers.md).

Reopen **Preservation** to check both bars.

- **Status** shows how many metadata entries and file chunks you hold in
  each category you chose to host. **Metadata held** is blue, **Chunks held**
  is green and **Not held locally** is gray. A group assignment or storage
  limit can let you reach 100% of your goal while holding only part of the index.
- **Health** counts items checked against the copy target. Green means the
  target is met. Amber means other peers reported some copies but fewer
  than the target. Red means no other peer reported a copy. The **Below
  target** count includes both amber and red. Peer reports can be out of date.

During a preservation transfer, the **Metadata entries** and **File chunks**
columns in **Transfers** show how many of each you hold so far.

**Stop preserving** ends the work at any time, even during the first copy,
and releases the space it used. Your saved downloads and files you
published stay in place.

## Coordinate a group

A preservation group mirrors metadata and divides file storage among
members. On each machine, enable both hosting options and open the
**Advanced** tab. Leave **Partitions** blank.

- Use the same **Preservation group** name on every member, and the same
  **Target copies** on the **Settings** tab. The default target is four
  copies in a group and three otherwise.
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
