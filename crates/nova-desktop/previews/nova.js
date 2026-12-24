// What a preview knows: `nova.file`, `nova.files` for a folder, and how to read them.
(() => {
  const about = ABOUT;
  const base = new URL("file", document.currentScript.src).href;
  const STEP = 1024 * 1024;
  // Nova shows a page when it has loaded and what it began to read is here.
  let waits = 1, told = false;
  function done() {
    if (--waits || told) return;
    told = true;
    const drawn = new Promise((yes) => requestAnimationFrame(() => requestAnimationFrame(yes)));
    const late = new Promise((yes) => setTimeout(yes, 50));
    Promise.race([drawn, late]).then(() => fetch(new URL("shown", base))).catch(() => {});
  }
  /** Keep the page out of view until this is done. Nova waits half a second at most. */
  function hold(promise) {
    waits++;
    const later = () => setTimeout(done);
    Promise.resolve(promise).then(later, later);
    return promise;
  }
  addEventListener("load", () => setTimeout(done), { once: true });

  const url = (path) => (path == null ? base : `${base}/${path.split("/").map(encodeURIComponent).join("/")}`);

  /** Read bytes. Nova fetches the parts that are not here yet, checks them and keeps them. */
  const read = (...what) => hold(fetchBytes(...what));

  async function fetchBytes(start = 0, length = Infinity, path, signal) {
    const file = path == null ? about.file : about.files?.find((f) => f.path === path);
    if (!file) throw new Error("This file is not in the folder.");
    const end = Math.min(file.size, start + length);
    const bytes = new Uint8Array(Math.max(0, end - start));
    for (let at = start; at < end; at += STEP) {
      const last = Math.min(end, at + STEP) - 1;
      const reply = await fetch(url(path), { headers: { Range: `bytes=${at}-${last}` }, signal });
      if (!reply.ok) throw new Error(await reply.text());
      bytes.set(new Uint8Array(await reply.arrayBuffer()), at - start);
    }
    return bytes;
  }

  /** Play a file in an audio or video element. Nova fetches it while it plays, a little ahead. */
  function play(player, path) {
    const size = path == null ? about.file.size : about.files.find((f) => f.path === path).size;
    let last = 0;
    const timer = setInterval(() => {
      if (player.error || !player.currentSrc.startsWith(url(path))) return clearInterval(timer);
      const seconds = Math.min(5, player.currentTime - last);
      last = player.currentTime;
      const played = seconds > 0 && player.duration < Infinity ? (2 * seconds * size) / player.duration : 0;
      // It ran dry: some parts of a video take more room than others.
      const dry = !player.ended && (player.readyState < 1 || (!player.paused && player.readyState < 3));
      if (dry || played) fetch(`${url(path)}?played=${dry ? "all" : Math.ceil(played)}`).catch(() => {});
    }, 500);
    hold(new Promise((yes) => ["loadeddata", "error"].forEach((name) => player.addEventListener(name, yes, { once: true }))));
    player.src = `${url(path)}?play`;
  }

  /** Say something in the middle of the page, in place of the rest. */
  function say(text) {
    const note = document.createElement("p");
    note.className = "nova-note";
    note.textContent = text;
    document.body.replaceChildren(note);
  }

  /** Say why the file does not show. If its data is missing, start again once a peer has it. */
  async function failed(text) {
    try {
      await read(0, 1);
      if (text) say(text);
      else setTimeout(() => location.reload(), 1000);
    } catch (error) {
      say(error.message);
      const again = () => read(0, 1).then(() => location.reload(), () => setTimeout(again, 3000));
      setTimeout(again, 3000);
    }
  }

  globalThis.nova = Object.freeze({ ...about, url, read, play, hold, say, failed });
})();
