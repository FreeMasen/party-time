// The browser-only demo's service worker: the "server". It loads the site
// compiled to WebAssembly (src/demo.rs, src/demo_main.rs) and answers every
// request for the site's pages with it. The database is a DuckDB file in the
// module's memory, saved to IndexedDB after changes and put back when the
// worker starts again. Stylesheets, scripts and the module itself come from
// the network as usual.

importScripts("party-demo.js"); // defines PartyDemo (emcc -sMODULARIZE)

/** Where the site is: the worker's scope without its last slash ("/party-time"). */
const BASE = new URL(self.registration.scope).pathname.replace(/\/$/, "");
/** Paths (after BASE) served by the network, not the demo. */
const PASSTHROUGH = ["/css/", "/js/", "/party-demo.js", "/party_demo.wasm", "/demo-worker.js"];
const DB_PATH = "/data/party.duckdb";

self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (event) => event.waitUntil(self.clients.claim()));

self.addEventListener("fetch", (event) => {
    const url = new URL(event.request.url);
    if (url.origin !== self.location.origin) return;
    if (url.pathname !== BASE && !url.pathname.startsWith(`${BASE}/`)) return;
    const path = url.pathname.slice(BASE.length) || "/";
    if (PASSTHROUGH.some((p) => path.startsWith(p))) return;
    event.respondWith(answer(event, url, path));
});

// ---- the module ----

let started = null;

/** The running module, started (and the database restored) on first use. */
function demo() {
    started ??= start().catch((e) => {
        started = null;
        throw e;
    });
    return started;
}

async function start() {
    const m = await PartyDemo();
    m.FS.mkdir("/data");
    const saved = await idb("get", "db");
    if (saved) m.FS.writeFile(DB_PATH, new Uint8Array(saved));
    const config = {
        public_url: self.location.origin + BASE,
        tz: Intl.DateTimeFormat().resolvedOptions().timeZone || "UTC",
        db_path: DB_PATH,
    };
    if (call(m, "_party_demo_start", encode(JSON.stringify(config))) !== 0) {
        throw new Error(decode(output(m)));
    }
    if (!saved) await save(m);
    return m;
}

/** Calls an exported function with `bytes` as its input. */
function call(m, name, bytes) {
    const ptr = m._party_demo_alloc(bytes.length);
    m.HEAPU8.set(bytes, ptr);
    try {
        return m[name](ptr, bytes.length);
    } finally {
        m._party_demo_free(ptr, bytes.length);
    }
}

/** The module's last answer (a copy: its memory can move). */
function output(m) {
    const ptr = m._party_demo_output_ptr();
    return m.HEAPU8.slice(ptr, ptr + m._party_demo_output_len());
}

/** Writes the database to IndexedDB. */
async function save(m) {
    if (m._party_demo_checkpoint() !== 0) {
        console.warn("demo: couldn't checkpoint the database", decode(output(m)));
        return;
    }
    await idb("put", "db", m.FS.readFile(DB_PATH).buffer);
}

// ---- requests ----

async function answer(event, url, path) {
    const request = event.request;
    try {
        if (path === "/demo/reset" && request.method === "POST") {
            started = null;
            await idb("delete", "db");
            await demo();
            return Response.redirect(`${BASE}/demo`, 303);
        }
        const m = await demo();
        const head = {
            method: request.method,
            url: url.pathname + url.search,
            headers: [...request.headers],
        };
        const body = new Uint8Array(await request.arrayBuffer());
        const head_bytes = encode(`${JSON.stringify(head)}\n`);
        const input = new Uint8Array(head_bytes.length + body.length);
        input.set(head_bytes);
        input.set(body, head_bytes.length);
        call(m, "_party_demo_handle", input);
        const out = output(m);
        const split = out.indexOf(10); // "\n"
        const { status, headers } = JSON.parse(decode(out.subarray(0, split)));
        // Even a page view can write (marking comments seen), so save after
        // every request, but don't make the visitor wait for a GET's.
        const saving = save(m).catch((e) => console.warn("demo: couldn't save", e));
        if (request.method === "GET" || request.method === "HEAD") {
            event.waitUntil(saving);
        } else {
            await saving;
        }
        const nullBody = [101, 103, 204, 205, 304].includes(status);
        return new Response(nullBody ? null : out.subarray(split + 1), { status, headers });
    } catch (e) {
        console.error("demo:", e);
        return new Response(`The demo couldn't start or answer: ${e}`, {
            status: 500,
            headers: { "content-type": "text/plain; charset=utf-8" },
        });
    }
}

// ---- helpers ----

const encoder = new TextEncoder();
const decoder = new TextDecoder();
const encode = (s) => encoder.encode(s);
const decode = (b) => decoder.decode(b);

/** One IndexedDB operation on the demo's one store. */
function idb(op, key, value) {
    return new Promise((resolve, reject) => {
        const open = indexedDB.open("party-demo", 1);
        open.onupgradeneeded = () => open.result.createObjectStore("files");
        open.onerror = () => reject(open.error);
        open.onsuccess = () => {
            const db = open.result;
            const tx = db.transaction("files", op === "get" ? "readonly" : "readwrite");
            const store = tx.objectStore("files");
            const req = op === "put" ? store.put(value, key) : store[op](key);
            req.onsuccess = () => resolve(req.result);
            tx.oncomplete = () => db.close();
            tx.onerror = () => reject(tx.error);
        };
    });
}
