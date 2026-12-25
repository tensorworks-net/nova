# Transfers and peers

Select a download in **Transfers** or **All files** to see its **Files** tab.
Each file has a progress bar. Green blocks are downloaded, blue blocks are
downloading and gray blocks are still waiting. Files that you never downloaded
have no bar.

**Details** lists the transfer status, date, destination and file properties
in separate rows when available. Right-click a row and choose **Copy value**
to copy just that value, such as a file hash or destination path.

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

Everything peers send each other is encrypted with temporary keys, on the local
network too, and both sides prove their peer IDs. Announcements on the local
network are not encrypted. Anyone with a public index ID can
download the index.

## Compression

Peers compress what they send when it gets there sooner that way. Nova decides
this for each piece of up to 1 MiB, from the speed of the line, the speed of both computers
and how much the last pieces of the file shrank. On a 50 Mbit/s line,
text and tables arrive two to six times as fast. Files that are compressed
already, such as photos and video, go out as they are, and so does everything on a line
that is faster than the compression.

Records and small files travel by the hundred, so opening an index with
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
