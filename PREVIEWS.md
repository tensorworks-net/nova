# Write a preview

A preview is a folder with a web page and a `preview.json`. Nova opens the page
for the files that it can show. It needs no build step and no library.

## A first one

`preview.json` says what it shows:

```json
{
  "name": "Hex view",
  "extensions": ["bin", "dat"]
}
```

`index.html` shows it:

```html
<!doctype html>
<meta charset="utf-8">
<link rel="stylesheet" href="nova.css">
<pre></pre>
<script src="nova.js"></script>
<script>
  nova.read(0, 4096).then((bytes) => {
    const hex = [...bytes].map((b) => b.toString(16).padStart(2, "0"));
    document.querySelector("pre").textContent = hex.join(" ");
  }, () => nova.failed());
</script>
```

Choose the folder in **Settings > Previews > Add…**. Nova copies it to `previews`
in its profile. Edit the copy while you work on it: **Reload** in the menu of the
preview shows your changes. To replace a preview, add one with the same name.

## preview.json

| Field | |
|---|---|
| `name` | Up to 60 characters. Required. |
| `types` | Media types. One `*` in each can stand for anything, as in `image/*` or `*+json`. |
| `extensions` | Extensions of names, for files without a known type. |
| `folders` | `true` if it can also show a whole folder. |
| `page` | The page to open, if it is not `index.html`. |

`types` or `extensions` is required. A preview that you add goes before a
built-in one for the same type. The type `*` alone is for whatever no other
preview shows, folders included.

A preview can have up to 2,000 files and 256 MB. Hidden files and symbolic links
are not copied.

## What a page can use

Load `nova.js` with a plain script element from the page itself. `nova.css` is
optional and has the font and colors of the built-in previews.

| | |
|---|---|
| `nova.file` | `name`, `type` and `size` of what is shown |
| `nova.files` | The `path`, `type` and `size` of each file in a folder, else `null` |
| `nova.read(start, length, path, signal)` | A promise of a `Uint8Array`. `path` picks a file of a folder, `signal` is an `AbortSignal`. All are optional. |
| `nova.play(element, path)` | Plays the file in an `audio` or `video` element and fetches a little ahead |
| `nova.url(path)` | An address for `img`, `fetch` and the like. It answers range requests. |
| `nova.hold(promise)` | Keeps the page out of view until this is done. Returns the promise. |
| `nova.say(text)` | Shows a text in place of the page |
| `nova.failed(text)` | Shows why the file could not be read, and loads the page again once it can. If it can be read already, shows `text`. |

`read` takes as long as peers take. Ask only for what you need: a header or an
index first, then the parts that it points to. Nova fetches blocks of 128 KB,
keeps them while the preview is open, and reads ahead if a page reads in order.
A read fails if nobody has the part.

The last preview stays in view until yours has loaded and its first reads are
done, so that nothing flickers. This takes half a second at most. Use
`nova.hold` for other work that the first picture needs.

## Limits

- No network of any kind, no frames, no workers, no new windows, no downloads,
  no dialogs. WebAssembly works, on the page's own thread.
- No other files, unless the user chooses one in a file dialog that the page opens.
- Nothing is kept. `localStorage` and the like are empty at each load.
- A page that blocks its thread for 10 seconds or uses more than 2 GB of memory is
  closed. Split long work with `await new Promise((done) => setTimeout(done))`.
- More than about 500 requests per second are slowed down.
- Gamepad, microphone, camera, MIDI, mouse capture and full screen are off until
  the user allows them in the menu, which loads the page again. Use the normal web
  interfaces for them. WebKit on Linux and macOS has no MIDI, and often no gamepads.
- While the microphone or the camera is allowed, Nova fetches the file from front to
  back. A read then waits until its part arrives.

To debug a page, press F12 on Windows, or right-click it and choose **Inspect
Element** on Linux and macOS. The limit of 10 seconds does not apply while the tools are open.
