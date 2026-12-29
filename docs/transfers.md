# Transfers and peers

In **All files**, **Transfers**, **Peers**, or an individual index, press a
column heading to sort in ascending order. Press it again for descending
order and a third time to restore the original order, including any sort
in your search. A different column always starts in ascending order.
Sorting keeps folders together and leaves download priority unchanged.

In **All files** and in each index, **Download** disappears while a transfer
is queued, running or paused, and while its saved copy is available.
Right-click the entry and choose **Open folder** to find the copy. If you
remove it outside Nova, reopen the list to check the saved location again.

Folder progress is based on bytes, including the verified portions of
unfinished files. Transfers, All files and individual indexes update as
data arrives. Downloads started by `nova-cli` appear in the desktop app
when both use the same profile. Control those downloads from the CLI.

## Incomplete downloads and video preview

Nova creates a file such as `movie.mkv.A1b2C3.nova-part` in the chosen
download folder for native, BitTorrent and Usenet transfers. The random
suffix keeps it separate from existing files.
The file can show its full length while some pieces are missing. Use the
progress bar to check how much has arrived. Leave the partial in place
until Nova verifies the download and saves the finished file.

Use **Set location…** to move partials as well as completed files. On a
move between drives, Nova keeps the original until it has copied the data
and saved the new location. When a transfer resumes, Nova moves old profile partials into
the download location and checks the contents before finishing. Nova can
serve the completed file from there. Leave it connected and unchanged to
keep sharing it.

Video preview can read verified pieces from the running BitTorrent download.
Seeking asks the same swarm for the pieces at that position. Playback may
wait if no connected peer has them. Playback also depends on the formats
and codecs supported by the system web view. On Windows, if WebView2
rejects an MKV or plays just its audio, the built-in player can use
`ffmpeg.exe` and `ffprobe.exe` installed together on the system PATH.
It converts the requested video locally to a preview up to 720p while
you watch. It leaves the downloaded video at its original quality.

## Move or delete a transfer

In **Transfers**, Ctrl-click to add or remove individual rows and Shift-click
to select a range. On macOS you can also Command-click. Right-click a selected
row to pause, resume, change priority, cancel, move or delete the selection.
Each action applies to the selected transfers that support it. For example,
**Resume** leaves running transfers alone. A group move uses one destination
and a group deletion asks for confirmation once.

Right-click a download in **Transfers** and choose **Set location…**. Choose
the destination directory. Nova moves the files it saved, keeps their names
and subfolders, and sends the rest of an unfinished download there. Paused
downloads stay paused. For a folder download, use the top-level row.

The row shows **Moving** and a violet progress bar until the move is done. It
counts the bytes Nova checks before the move and, between drives, the bytes it
copies. Moves run one at a time, and the others show **Waiting**.
Right-click it and choose **Cancel move** to keep the files where they were.
If you quit Nova during a move, it cancels the move first.

Choose **Delete…** to remove the transfer and stop any unfinished download.
The confirmation keeps downloaded files by default. Check **Also permanently
delete all files downloaded by this transfer** to remove those copies too.
Nova checks the files before moving or deleting them and leaves unrelated
files alone. Deleting a transfer also stops BitTorrent seeding for the files
that transfer saved and frees unneeded seed copies. A partial folder download
leaves the other members alone. Moving a transfer or clearing the history
does not change seeding. Index entries stay in place.

The CLI uses the file or folder path shown by `nova-cli history`. For example,
move a completed download to an existing directory with
`nova-cli history --move "/downloads/Album" --to "/archive"`. To remove its
history entry and keep the files, run `nova-cli history --delete "/archive/Album"`.
Add `--delete-files` to permanently delete the downloaded copies as well.

## Download details

Select a download in **Transfers** or **All files** to see its **Files** tab.
Each file has a progress bar. Green blocks are downloaded, blue blocks are
downloading and gray blocks are still waiting. Files that you never downloaded
have no bar.

**Details** lists the transfer status, date, destination and file properties
in separate rows when available. Right-click a row and choose **Copy value**
to copy just that value, such as a file hash or destination path.
In **Transfers**, right-click a searchable metadata value and choose
**Search for this value**. Nova opens **All files** with that field and
value in the search box. The results include matching entries across indexes.

The **Peers** tab lists the peers that send or get parts of the selected item
now, with the download and upload speed of each. It is blank when there are none.

Right-click **Transfers** in the left sidebar and choose **Pause all transfers**,
or use the same button in the Transfers toolbar.
**Resume all transfers** leaves individually paused items paused. To pause or
resume just one download, right-click it in either list. You can also pause a
single file in **Files** while the rest of the folder continues.

Downloads continue when you start Nova again, with the same files, priorities
and pauses. If nobody has a file at that moment, the download shows **Waiting
for peers** until somebody does.

Right-click a running download and choose **Download priority**. High runs
before Normal, then Low. Downloads at the same priority can run together.
Within a folder, **File priority** sets the order of its files. You can change
it before starting a download or while it runs. Files of a torrent with the same
priority download together.

**Peers** shows the current download and upload speed of each peer.
Sorting by **Speed** uses the sum of both rates. Live bridge connections use
the bridge name, such as **BitTorrent**, in the **Peer ID** column. In
`nova-cli peers` these rows include a `bridge` field. Connections to the same
BitTorrent endpoint across torrents share one row with combined speeds.
External clients that only hand Nova a file do not report their remote peers.

Nova peers encrypt their traffic with temporary keys, on the local
network too, and both sides prove their peer IDs. Announcements on the local
network are not encrypted. Anyone with a public index ID can download the
index. Each bridge uses its own protocol.

## Compression

Peers compress what they send when it gets there sooner that way. Nova decides
this for each piece of up to 1 MiB, from the speed of the line, the speed of both computers
and how much the last pieces of the file shrank. On a 50 Mbit/s line,
text and tables arrive two to six times as fast. Files that are compressed
already, such as photos and video, go out as they are, and so does everything on a line
that is faster than the compression.

Metadata entries and small files travel by the hundred, so opening an index with
thousands of entries takes seconds even when its peers are far away.

Speeds and limits count the bytes on the line, so a file can finish sooner than its
size and speed suggest. To turn compression off for transfers and for data you
preserve, run `nova-cli compression off`. What you already preserve
stays readable either way.

## Previews

Right-click a file in the main list or the **Files** pane and choose **Preview**.
You can preview an individual file inside a folder this way. The preview
opens on the right without starting a download.
Nova fetches the parts that the preview asks for, checks them, and drops them
when you close it. Text, images, audio, video and SQLite databases have a
preview. A song or video starts with its first few MB and gets more while it
plays, up to the whole file if you play it to the end. A database of 64 MB shows
its tables after 128 KB, and you can run queries on it.

If a peer takes too long to send a part, Nova asks another one as well and takes
the first answer. If no peer has the file at the moment, the preview says so and
starts by itself once one is back.

Nova chooses a preview using the media type in `dcat:mediaType`,
`schema:encodingFormat` or the Dublin Core format property. If none is
available, Nova uses the filename extension. Files available only through whole-file bridges or Usenet must be downloaded first.

A preview is a web page in a web view of its own. It sees one file or folder and
nothing else, and has no access to any network. The menu at the top of the
section can give it a gamepad, the microphone, the camera, MIDI devices, mouse
capture or full screen. This lasts until you close the preview. What a page
reads could tell peers something, so while it can use the microphone or camera,
Nova fetches the whole file from front to back and ignores the order that the
page asks for. A page that does not respond for 10 seconds or that uses more
than 2 GB of memory is closed.

You can add previews for other types in **Settings > Previews**.
[Write a preview](../PREVIEWS.md) explains how to make one.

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

## Limits

Speed and storage limits are sliders with a text box. Drag a slider all the
way right for **Max**, which removes the limit, or type an exact amount such
as `750 KB` or `50 GB`. Storage sliders end at the size of the drive.

Lists have no pages and no limit for files in your library. Searches of peers
and of lightweight indexes list up to 100,000 matches. Transfers keeps the last
100,000 finished entries.

[All guides](README.md)
