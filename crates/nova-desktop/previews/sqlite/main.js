// SQLite runs in the page and reads the database through Nova, block by block, as its queries need them.
import create from "./wa-sqlite-async.mjs";
import * as SQLite from "./sqlite-api.js";

const BLOCK = 64 * 1024;
const HELD = 512; // blocks in memory
const ROWS = 100; // rows to add at a time
const [select, run, sql, results, foot] = ["select", "#run", "textarea", "section", "footer"].map((s) => document.querySelector(s));

/** The database file, read only. */
class NovaFile {
  name = "nova";
  mxPathname = 64;
  blocks = new Map();

  constructor(module) {
    this.module = module;
  }

  view(pointer) {
    return new DataView(this.module.HEAPU8.buffer, this.module.HEAPU8.byteOffset + pointer);
  }

  block(n) {
    const found = this.blocks.get(n) ?? nova.read(n * BLOCK, BLOCK).catch((error) => {
      this.blocks.delete(n);
      this.error = error;
      throw error;
    });
    // The block used last is the last to go.
    this.blocks.delete(n);
    this.blocks.set(n, found);
    if (this.blocks.size > HELD) this.blocks.delete(this.blocks.keys().next().value);
    return found;
  }

  hasAsyncMethod(name) {
    return name === "xRead";
  }

  close() {}
  isReady() { return true; }

  xOpen(vfs, name, file, flags, out) {
    // Only the database itself exists. Journals and temporary files do not.
    if (!(flags & SQLite.SQLITE_OPEN_MAIN_DB)) return SQLite.SQLITE_CANTOPEN;
    if (out) this.view(out).setInt32(0, SQLite.SQLITE_OPEN_READONLY | SQLite.SQLITE_OPEN_MAIN_DB, true);
    return SQLite.SQLITE_OK;
  }

  async xRead(file, pointer, length, low, high) {
    const start = high * 2 ** 32 + (low >>> 0);
    const bytes = new Uint8Array(length);
    try {
      for (let at = start; at < start + length && at < nova.file.size; ) {
        const n = Math.floor(at / BLOCK);
        const part = (await this.block(n)).subarray(at - n * BLOCK, start + length - n * BLOCK);
        bytes.set(part, at - start);
        at += part.length;
      }
    } catch {
      return SQLite.SQLITE_IOERR_READ;
    }
    // A database in WAL mode opens without its log this way.
    for (const n of [18, 19]) {
      if (start <= n && n < start + length && bytes[n - start] === 2) bytes[n - start] = 1;
    }
    this.module.HEAPU8.set(bytes, pointer);
    return start + length > nova.file.size ? SQLite.SQLITE_IOERR_SHORT_READ : SQLite.SQLITE_OK;
  }

  xFileSize(file, out) {
    this.view(out).setBigInt64(0, BigInt(nova.file.size), true);
    return SQLite.SQLITE_OK;
  }

  xAccess(vfs, name, flags, out) {
    this.view(out).setInt32(0, 0, true);
    return SQLite.SQLITE_OK;
  }

  xFullPathname(vfs, name, size, out) {
    this.module.HEAPU8.set(new TextEncoder().encode("database\0"), out);
    return SQLite.SQLITE_OK;
  }

  xCheckReservedLock(file, out) {
    this.view(out).setInt32(0, 0, true);
    return SQLite.SQLITE_OK;
  }

  xDelete() { return SQLite.SQLITE_IOERR; }
  xClose() { return SQLite.SQLITE_OK; }
  xWrite() { return SQLite.SQLITE_READONLY; }
  xTruncate() { return SQLite.SQLITE_READONLY; }
  xSync() { return SQLite.SQLITE_OK; }
  xLock() { return SQLite.SQLITE_OK; }
  xUnlock() { return SQLite.SQLITE_OK; }
  xFileControl() { return SQLite.SQLITE_NOTFOUND; }
  xSectorSize() { return 512; }
  xDeviceCharacteristics() { return SQLite.SQLITE_IOCAP_IMMUTABLE; }
  xGetLastError() { return SQLite.SQLITE_OK; }
}

const quoted = (name) => `"${name.replaceAll('"', '""')}"`;
const bytes = (n) => (n < 1024 ? `${n} B` : n < 1024 ** 2 ? `${(n / 1024).toFixed(1)} KiB` : `${(n / 1024 ** 2).toFixed(1)} MiB`);
let api, db, file;

function cell(value) {
  const td = document.createElement("td");
  if (value === null) [td.className, td.textContent] = ["none", "NULL"];
  else if (value instanceof Uint8Array) [td.className, td.textContent] = ["none", `Blob, ${bytes(value.length)}`];
  else {
    if (typeof value !== "string") td.className = "number";
    // The rest of a long text would only slow the page down.
    td.textContent = String(value).slice(0, 1000);
  }
  return td;
}

const near = () => results.scrollHeight - results.scrollTop - results.clientHeight < 600;
let wake = () => {};
results.addEventListener("scroll", () => wake(), { passive: true });
new ResizeObserver(() => wake()).observe(results);

/** The query on the page, and the end of the one that the database works on. */
let query, running, work = Promise.resolve();

function stop() {
  if (query) query.stopped = true;
  query = undefined;
  run.textContent = "Run";
  wake();
}

/** Show the rows of a query. It goes on when their end comes into view. */
async function show(text) {
  stop();
  const mine = (query = { stopped: false });
  const last = work;
  let done;
  work = new Promise((resolve) => (done = resolve));
  await last;
  if (mine.stopped) return done();
  running = mine;
  let count = 0;
  const say = (state) => (foot.textContent = `${count.toLocaleString()} ${count === 1 ? "row" : "rows"}${state}`);
  run.textContent = "Stop";
  results.replaceChildren();
  results.scrollTop = 0;
  say(" so far");
  try {
    for await (const statement of api.statements(db, text)) {
      if (mine.stopped) break;
      const names = api.column_names(statement);
      const body = document.createElement("tbody");
      if (names.length) {
        const table = document.createElement("table");
        const head = table.createTHead().insertRow();
        for (const name of names) head.append(Object.assign(document.createElement("th"), { textContent: name }));
        table.append(body);
        results.replaceChildren(table);
        count = 0;
      }
      while ((await api.step(statement)) === SQLite.SQLITE_ROW) {
        if (mine.stopped) break;
        const row = body.insertRow();
        for (const value of api.row(statement)) row.append(cell(value));
        count += 1;
        if (count % ROWS) continue;
        say(" so far");
        await new Promise(requestAnimationFrame);
        if (near() || mine.stopped) continue;
        run.textContent = "Run";
        while (!near() && !mine.stopped) await new Promise((resolve) => (wake = resolve));
        if (!mine.stopped) run.textContent = "Stop";
      }
    }
    if (!mine.stopped) say("");
  } catch (error) {
    if (!mine.stopped) foot.textContent = file.error?.message ?? error.message;
    file.error = undefined;
  }
  if (!mine.stopped) stop();
  done();
}

/** All rows of a short query. */
async function rows(text) {
  const all = [];
  for await (const statement of api.statements(db, text)) {
    while ((await api.step(statement)) === SQLite.SQLITE_ROW) all.push(api.row(statement));
  }
  return all;
}

async function start() {
  if (nova.file.size === 0) return nova.say("This file is empty.");
  const module = await create();
  api = SQLite.Factory(module);
  file = new NovaFile(module);
  api.vfs_register(file, true);
  try {
    db = await api.open_v2("database", SQLite.SQLITE_OPEN_READONLY);
    // Let the page breathe during long work, and end it when another query starts.
    api.progress_handler(db, 20000, async () => {
      await new Promise((resolve) => setTimeout(resolve));
      return running?.stopped ? 1 : 0;
    }, 0);
    await rows("PRAGMA temp_store = MEMORY; PRAGMA cache_size = -16000");
    const list = await rows("SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type = 'view', name COLLATE NOCASE");
    const tables = list.filter(([type, name]) => (type === "table" || type === "view") && !name.startsWith("sqlite_"));
    const schema = new Option("Schema", "");
    select.append(schema, ...tables.map(([type, name]) => new Option(type === "view" ? `${name} (view)` : name, name)));
    select.onchange = () => {
      if (select.value) {
        sql.value = `SELECT * FROM ${quoted(select.value)}`;
        return show(sql.value);
      }
      stop();
      sql.value = "SELECT type, name, sql FROM sqlite_schema";
      const text = list.filter((row) => row[3]).sort((a, b) => a[2].localeCompare(b[2]) || (a[0] === "index") - (b[0] === "index"));
      results.replaceChildren(Object.assign(document.createElement("pre"), { textContent: text.map((row) => `${row[3]};`).join("\n\n") }));
      const counts = ["table", "view"].map((type) => [tables.filter((row) => row[0] === type).length, type]);
      foot.textContent = counts.filter(([n]) => n).map(([n, type]) => `${n} ${type}${n === 1 ? "" : "s"}`).join(", ");
    };
    select.selectedIndex = tables.length ? 1 : 0;
    nova.hold(select.onchange());
  } catch (error) {
    if (file.error) return nova.failed();
    nova.say(/not a database/.test(error.message) ? "This is not a SQLite database, or it is encrypted." : error.message);
  }
  run.onclick = () => (run.textContent === "Stop" ? stop() : show(sql.value));
  sql.onkeydown = (event) => {
    if (event.key !== "Enter" || event.shiftKey) return;
    event.preventDefault();
    show(sql.value);
  };
}

nova.hold(start()).catch((error) => nova.say(error.message));
