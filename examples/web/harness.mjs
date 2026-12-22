// Runs the Flutter web example end to end on this machine, as README.md describes:
// a kuri-link-gateway that serves its own relay, the echo back end behind it,
// the page served over HTTP on loopback with a strict Content-Security-Policy,
// and headless Chrome driven over the DevTools protocol. The page pairs with a
// browser ticket passed after the '#', calls echo and streams through upper. It
// is loaded again and is the same device under another transport key, holds a
// stream open while its statements are renewed, works in two tabs side by side,
// and is out of both once it is unpaired. No private key may be in anything the
// page wrote, nor a transport key in what its browser did. Prints what it found
// and the page's measurements as JSON.
//
//   CHROME=/path/to/chrome \
//     node examples/web/harness.mjs [--bytes N,N...] [--idle SECONDS] [--tabs SECONDS]
//
// BIN names the directory with kuri-link-gateway and kuri-link-echo-server
// (default: target/debug of this workspace).

import { spawn, execFile } from "node:child_process";
import { createPrivateKey, createPublicKey } from "node:crypto";
import { mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync, existsSync } from "node:fs";
import { createServer } from "node:http";
import { createServer as createTcp, connect as tcpConnect } from "node:net";
import { tmpdir } from "node:os";
import { join, extname, normalize } from "node:path";
import { fileURLToPath } from "node:url";

const here = fileURLToPath(new URL(".", import.meta.url));
const www = join(here, "build", "web");
const bin = process.env.BIN ?? join(here, "..", "..", "target", "debug");
const chrome = need("CHROME");

// How long the page's statements hold here, and how long it holds a stream
// open: long enough to need a second one renewed.
const statementSeconds = 6;
const streamMs = 14000;

// The style elements Flutter (3.47) injects into the page.
const flutterStyles = [
  "'sha256-cgINIZw4iKgU7zccO2vPeZdQJIMlKEchLZG6hpkP+8k='",
  "'sha256-2hxujCU6WzSO6ycZznxFKlHE++BDsDuMYXT/O0zl8rM='",
];

const args = process.argv.slice(2);
const flag = (name, dflt) => {
  const i = args.indexOf(name);
  return i >= 0 ? args[i + 1] : dflt;
};
const bytes = flag("--bytes", String(1 << 20)).split(",").filter(Boolean).map(Number);
const idleMs = Number(flag("--idle", "0")) * 1000;
// How long two tabs are open side by side.
const tabsMs = Number(flag("--tabs", "5")) * 1000;

function need(name) {
  const v = process.env[name];
  if (!v) {
    console.error(`set ${name}; see examples/web/README.md`);
    process.exit(2);
  }
  return v;
}

for (const f of [join(www, "pkg", "kuri_link_ffi.js"), join(bin, "kuri-link-gateway"), join(bin, "kuri-link-echo-server")]) {
  if (!existsSync(f)) {
    console.error(`missing ${f}; see examples/web/README.md`);
    process.exit(2);
  }
}

const dir = mkdtempSync(join(tmpdir(), "kuri-link-web-"));
const children = [];
const sleep = (ms) => new Promise((ok) => setTimeout(ok, ms));

// Only the processes started here are stopped, by their own handles.
function start(cmd, argv, name) {
  const child = spawn(cmd, argv, { stdio: ["ignore", "pipe", "pipe"] });
  let out = "";
  child.stdout.on("data", (d) => { out += d; });
  child.stderr.on("data", (d) => { out += d; });
  child.output = () => out;
  child.label = name;
  children.push(child);
  return child;
}

function stopAll() {
  for (const child of children) {
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGTERM");
  }
}

async function freePort() {
  const server = createTcp();
  await new Promise((ok) => server.listen(0, "127.0.0.1", ok));
  const { port } = server.address();
  await new Promise((ok) => server.close(ok));
  return port;
}

async function until(what, check, ms = 30000) {
  const deadline = Date.now() + ms;
  for (;;) {
    const v = await check().catch(() => undefined);
    if (v) return v;
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await sleep(200);
  }
}

const tcpOpen = (port) => new Promise((ok) => {
  const s = tcpConnect(port, "127.0.0.1", () => { s.destroy(); ok(true); });
  s.on("error", () => ok(false));
});

const gatewayDir = join(dir, "gateway");
const gatewayCmd = (...words) => new Promise((ok, err) => {
  execFile(join(bin, "kuri-link-gateway"), ["--dir", gatewayDir, ...words], (e, stdout, stderr) =>
    e ? err(new Error(stderr || e.message)) : ok(stdout));
});
const ticketOf = (text) => text.split("\n").map((l) => l.trim()).find((l) => l.startsWith("KURI-LINK:"));

// Whether any 32 bytes in a row of `bytes` are the private half of a key in
// `publics`: returns those that are. A key written in hex or base64 is found
// by reading the text so.
function privateHalvesIn(bytes, publics) {
  const found = new Set();
  const pkcs8 = Buffer.from("302e020100300506032b657004220420", "hex");
  const tried = new Set();
  const look = (part) => {
    // How often each byte is among the last 32, and how many are.
    const times = new Uint8Array(256);
    let different = 0;
    for (let i = 0; i < part.length; i++) {
      if (times[part[i]]++ === 0) different++;
      if (i >= 32 && --times[part[i - 32]] === 0) different--;
      // Trying one is slow. All but one random key in 70,000 have 24 different
      // bytes or more, and little of what a browser writes has.
      if (i < 31 || different < 24) continue;
      const seed = part.subarray(i - 31, i + 1);
      const text = seed.toString("latin1");
      if (tried.has(text)) continue;
      tried.add(text);
      const key = createPrivateKey({ key: Buffer.concat([pkcs8, seed]), format: "der", type: "pkcs8" });
      const { x } = createPublicKey(key).export({ format: "jwk" });
      if (publics.has(x)) found.add(x);
    }
  };
  look(bytes);
  const text = bytes.toString("latin1");
  for (const [hex] of text.matchAll(/[0-9a-fA-F]{64,}/g)) {
    look(Buffer.from(hex, "hex"));
    look(Buffer.from(hex.slice(1), "hex"));
  }
  for (const [run] of text.matchAll(/[A-Za-z0-9+/_-]{43,}/g)) {
    for (let i = 0; i < 4; i++) look(Buffer.from(run.slice(i), "base64"));
  }
  return found;
}

const base64url = (bytes) => Buffer.from(bytes).toString("base64url");

// In the page: everything its scripts can store and read back, and what the
// browser says to a request for the key's bytes.
const everythingStored = async () => {
  const stored = { text: [], bytes: [], keys: [], caches: [] };
  const encode = (view) => {
    const bytes = new Uint8Array(view.buffer ?? view, view.byteOffset ?? 0, view.byteLength);
    return btoa(String.fromCharCode(...bytes));
  };
  for (const storage of [localStorage, sessionStorage]) {
    for (let i = 0; i < storage.length; i++) {
      stored.text.push(`${storage.key(i)}=${storage.getItem(storage.key(i))}`);
    }
  }
  stored.text.push(document.cookie);
  const result = (request) => new Promise((ok, err) => {
    request.onsuccess = () => ok(request.result);
    request.onerror = () => err(request.error);
  });
  const look = async (value) => {
    if (value instanceof CryptoKey) {
      const refused = {};
      for (const format of ["pkcs8", "jwk", "raw"]) {
        refused[format] = await crypto.subtle.exportKey(format, value).then(() => "given", (e) => e.name);
      }
      stored.keys.push({ type: value.type, extractable: value.extractable, algorithm: value.algorithm.name, refused });
    } else if (value instanceof ArrayBuffer || ArrayBuffer.isView(value)) {
      stored.bytes.push(encode(value));
    } else if (value && typeof value === "object") {
      for (const inner of Object.values(value)) await look(inner);
    } else {
      stored.text.push(String(value));
    }
  };
  for (const { name } of await indexedDB.databases()) {
    const db = await result(indexedDB.open(name));
    for (const store of db.objectStoreNames) {
      const all = db.transaction(store).objectStore(store);
      const [names, values] = await Promise.all([result(all.getAllKeys()), result(all.getAll())]);
      for (const each of names) stored.text.push(`${name}/${store}/${each}`);
      for (const value of values) await look(value);
    }
    db.close();
  }
  if (globalThis.caches) stored.caches = await caches.keys();
  return JSON.stringify(stored);
};

async function main() {
  const relayPort = await freePort();
  const pagePort = await freePort();
  const relay = `http://127.0.0.1:${relayPort}`;
  const origin = `http://127.0.0.1:${pagePort}`;

  // The gateway's own relay carries the gateway, what is paired with it, a
  // browser ticket's temporary key while it is live, and a key that a paired
  // page's browser says speaks for it.
  mkdirSync(gatewayDir, { mode: 0o700 });
  start(join(bin, "kuri-link-gateway"),
    ["--dir", gatewayDir, "--bind", "127.0.0.1", "--relay", relay, "--serve-relay", `127.0.0.1:${relayPort}`],
    "kuri-link-gateway");
  await until("the gateway", () => gatewayCmd("status"));

  const backEndTicket = ticketOf(await gatewayCmd("pair", "back-end"));
  start(join(bin, "kuri-link-echo-server"),
    ["--gateway", join(dir, "gateway.addr"), "--gateway-ticket", backEndTicket, "--key", join(dir, "echo.key")],
    "kuri-link-echo-server");
  await until("echo to be served", async () => / echo served /.test(await gatewayCmd("status")));

  // The page, with a policy a real deployment would use: its own scripts and
  // WebAssembly, and connections to the relay alone.
  const csp = [
    "default-src 'none'",
    "script-src 'self' 'wasm-unsafe-eval'",
    // Flutter injects two style elements of its own; their hashes, not
    // 'unsafe-inline'. A Flutter upgrade that changes them fails this check.
    `style-src 'self' ${flutterStyles.join(" ")}`,
    "img-src 'self'",
    `connect-src 'self' ${relay} ws://127.0.0.1:${relayPort}`,
    "base-uri 'self'",
    "form-action 'none'",
    "frame-ancestors 'none'",
  ].join("; ");
  const types = {
    ".html": "text/html", ".js": "text/javascript", ".mjs": "text/javascript", ".wasm": "application/wasm",
    ".json": "application/json", ".png": "image/png", ".ttf": "font/ttf", ".otf": "font/otf",
  };
  const requested = [];
  const page = createServer((req, res) => {
    requested.push(req.url);
    const path = normalize(decodeURIComponent(new URL(req.url, "http://x").pathname)).replace(/^\/+/, "");
    const file = join(www, path || "index.html");
    if (!file.startsWith(www) || !existsSync(file)) {
      res.writeHead(404).end();
      return;
    }
    res.writeHead(200, {
      "content-type": types[extname(file)] ?? "application/octet-stream",
      "content-security-policy": csp,
      "referrer-policy": "no-referrer",
      "cache-control": "no-store",
    });
    res.end(readFileSync(file));
  });
  await new Promise((ok) => page.listen(pagePort, "127.0.0.1", ok));

  const profile = join(dir, "chrome");
  // Chrome's sandbox stays on unless asked: containers often need it off.
  const sandbox = process.env.CHROME_NO_SANDBOX ? ["--no-sandbox"] : [];
  const browser = start(chrome, ["--headless", ...sandbox, "--remote-debugging-port=0",
    `--user-data-dir=${profile}`, "about:blank"], "chrome");
  const wsUrl = await until("Chrome", async () => browser.output().match(/DevTools listening on (ws:\S+)/)?.[1]);
  const port = new URL(wsUrl).port;
  const devTools = async (path, options) =>
    (await fetch(`http://127.0.0.1:${port}/json${path}`, options)).json();

  // What the page did, in whichever tab.
  const problems = [];
  const said = [];
  // Its connections to the relay: at which visit, the address, which holds the
  // statement it shows, the key it proved, in its first frame, and whether the
  // connection is over.
  const relayed = [];
  let visits = 0;

  // One tab, driven over a DevTools connection of its own.
  const attach = async ({ webSocketDebuggerUrl }) => {
    const ws = new WebSocket(webSocketDebuggerUrl);
    await new Promise((ok) => ws.addEventListener("open", ok));
    const tab = { visit: 0 };
    let next = 1;
    const waiting = new Map();
    const sockets = new Map();
    ws.addEventListener("message", (e) => {
      const m = JSON.parse(e.data);
      if (m.id && waiting.has(m.id)) { waiting.get(m.id)(m); waiting.delete(m.id); }
      if (m.method === "Runtime.exceptionThrown") problems.push(m.params.exceptionDetails.exception?.description);
      if (m.method === "Runtime.consoleAPICalled") said.push(m.params.args.map((a) => a.value ?? a.description).join(" "));
      if (m.method === "Log.entryAdded") {
        said.push(m.params.entry.text);
        if (m.params.entry.level === "error") problems.push(m.params.entry.text);
      }
      if (m.method === "Network.webSocketCreated") {
        const socket = { visit: tab.visit, url: m.params.url, over: false };
        sockets.set(m.params.requestId, socket);
        relayed.push(socket);
      }
      const socket = sockets.get(m.params?.requestId);
      if (socket && m.method === "Network.webSocketClosed") socket.over = true;
      if (socket && !socket.key && m.method === "Network.webSocketFrameSent") {
        const frame = Buffer.from(m.params.response.payloadData, "base64");
        // iroh's ClientAuth: a 1, the public key, a signature.
        if (frame[0] === 1) socket.key = base64url(frame.subarray(1, 33));
      }
    });
    tab.send = (method, params = {}) => new Promise((ok) => {
      const id = next++;
      waiting.set(id, ok);
      ws.send(JSON.stringify({ id, method, params }));
    });
    tab.evaluate = async (expression) => {
      const r = await tab.send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
      if (r.result?.exceptionDetails) {
        const ex = r.result.exceptionDetails.exception;
        throw new Error(ex?.value ?? ex?.description ?? r.result.exceptionDetails.text);
      }
      return r.result?.result?.value;
    };
    tab.load = async (address) => {
      // A page of its own each time, as a visitor's next visit has.
      await tab.send("Page.navigate", { url: "about:blank" });
      tab.visit = visits += 1;
      await tab.send("Page.navigate", { url: address });
      await until("the page", () => tab.evaluate("window.kuriLink !== undefined"));
    };
    tab.ask = async (name, ...args) => {
      const call = `window.kuriLink.${name}(${args.map((a) => JSON.stringify(a)).join(", ")})`;
      const answer = JSON.parse(await tab.evaluate(call));
      if (answer.error) throw new Error(answer.error);
      return answer;
    };
    // Resolves to why the page was refused, and after how long.
    tab.refusal = async (name, ...args) => {
      const from = Date.now();
      const why = await tab.ask(name, ...args).then(() => null, (e) => e.message);
      if (why === null) throw new Error(`${name} went through once the page was unpaired`);
      if (!why.includes("denied")) throw new Error(`${name} failed for another reason: ${why}`);
      return { why, ms: Date.now() - from };
    };
    for (const domain of ["Runtime", "Log", "Network", "Page"]) await tab.send(`${domain}.enable`);
    return tab;
  };
  const tab = await attach((await devTools("")).find((t) => t.type === "page"));
  const { ask, evaluate, load, refusal } = tab;
  // The page's own connections to the relay at a visit, not the ones it paired
  // over, and the keys it made them with.
  const connections = (at) => relayed.filter((socket) => socket.visit === at && socket.url.includes("token="));
  const transports = (at) => new Set(connections(at).map((socket) => socket.key).filter(Boolean));
  const result = {};

  // It pairs, for its own origin alone, and the ticket is gone from its address.
  const ticket = ticketOf(await gatewayCmd("pair", "browser", "--app", "echo", "--role", "page", "--origin", origin));
  await load(`${origin}/index.html#${ticket}`);
  const href = await evaluate("window.kuriLink.href()");
  if (href.includes("#") || href.includes("KURI-LINK")) throw new Error(`the ticket is still in the address: ${href}`);
  if (requested.some((r) => r.includes("KURI-LINK"))) throw new Error("the ticket reached the page's server");
  if (!(await evaluate("window.kuriLink.ticketRead"))) throw new Error("the page did not read the ticket");
  Object.assign(result, await ask("pair"));
  const { id } = result;
  if (!(await gatewayCmd("status")).includes(id)) throw new Error("the gateway did not pair the page's key");

  Object.assign(result, await ask("open", null), await ask("echo", "hello from Flutter"));
  result.upper = [];
  for (const n of bytes) result.upper.push(await ask("upper", n, 0));
  if (idleMs) {
    await sleep(idleMs);
    result.echo_after_idle = await ask("echo", "still there");
  }
  Object.assign(result, await ask("breakOff"), await ask("missingApp"));
  if (result.failed_stream_code !== 1) throw new Error(`a failed stream ended with ${result.failed_stream_code}`);
  // The home answered, so nothing is wrong with how the page reached it.
  await ask("echo", "still there");
  if (connections(tab.visit).length !== 1) throw new Error("the page connected to the relay again");

  // Loaded again, with no ticket: the same device, under another transport key.
  await load(`${origin}/index.html`);
  const again = await ask("open", statementSeconds);
  if (again.id !== id) throw new Error(`it came back as another device: ${again.id}`);
  result.connect_again_ms = again.connect_ms;
  // A stream that outlives two statements.
  result.long_stream = await ask("upper", 28 * 64 * 1024, streamMs);
  const { echo } = await ask("echo", "still the same connection");
  if (echo !== "still the same connection") throw new Error(`echo answered ${echo}`);

  // Beside it, the same page in a second tab: the same device, and another
  // transport key, as a relay sends what is for a key to one connection only.
  // Each tab keeps its connection to the relay and a stream, and gets its own
  // answers.
  const beside = await attach(await devTools("/new?about:blank", { method: "PUT" }));
  await beside.load(`${origin}/index.html`);
  const besides = await beside.ask("open", statementSeconds);
  if (besides.id !== id) throw new Error(`the second tab is another device: ${besides.id}`);
  const tabs = [tab, beside];
  for (const each of tabs) await each.ask("hold");
  const side = { seconds: 0, answers: [0, 0], slowest_ms: [0, 0] };
  const from = Date.now();
  do {
    await Promise.all(tabs.map(async (each, i) => {
      const text = `tab ${i}, ${side.answers[i]}`;
      const { echo, echo_ms } = await each.ask("echo", text);
      if (echo !== text) throw new Error(`tab ${i} asked for "${text}" and got "${echo}"`);
      side.answers[i] += 1;
      side.slowest_ms[i] = Math.max(side.slowest_ms[i], echo_ms);
    }));
    await sleep(500);
  } while (Date.now() - from < tabsMs);
  side.seconds = (Date.now() - from) / 1000;
  for (const [i, each] of tabs.entries()) {
    const [one, ...more] = connections(each.visit);
    if (!one || one.over || more.length) throw new Error(`tab ${i} did not keep its one connection to the relay`);
  }
  result.two_tabs = side;

  // What it showed a statement for, at each visit.
  const shown = [1, 2, 3].map(transports);
  const keys = shown.flatMap((at) => [...at]);
  if (shown.some((at) => at.size !== 1) || new Set(keys).size !== keys.length) {
    throw new Error(`not one transport key of its own for each visit: ${shown.map((at) => `[${[...at]}]`)}`);
  }
  const identity = base64url(Buffer.from(id, "hex"));
  if (keys.includes(identity)) throw new Error("the page connected as its long-term key");
  result.transport_keys = keys.length;

  // What it left behind: with every private key looked for by its public half.
  const publics = new Set([identity, ...keys]);
  for (const each of tabs) {
    const stored = JSON.parse(await each.evaluate(`(${everythingStored})()`));
    const [key, ...more] = stored.keys;
    const refused = key && Object.values(key.refused).every((e) => e !== "given");
    if (more.length || !key || key.type !== "private" || key.extractable || !refused) {
      throw new Error(`not one key that stays in the browser: ${JSON.stringify(stored.keys)}`);
    }
    if (stored.caches.length) throw new Error(`the page cached ${stored.caches}`);
    result.stored_key = key;
    const readable = Buffer.concat([
      ...stored.bytes.map((b) => Buffer.from(b, "base64")),
      Buffer.from([...stored.text, ...said, ...requested, ...relayed.map((s) => s.url)].join("\n")),
    ]);
    if (privateHalvesIn(readable, publics).size) throw new Error("the page wrote down a private key");
  }
  result.private_keys_the_page_wrote = 0;

  // Unpaired, it is out: its open streams end, long before the statement they
  // run by does, and it is refused at its next request, in both tabs, and at
  // its next visit.
  const ending = async (each) => ({ ...await each.ask("held"), at: Date.now() });
  const [unpaired, ...ends] = await Promise.all([
    gatewayCmd("unpair", id).then(() => Date.now()),
    ...tabs.map(ending),
  ]);
  result.streams_ended = ends.map(({ stream_code, at }) => ({ stream_code, ms: Math.max(0, at - unpaired) }));
  if (result.streams_ended.some(({ stream_code, ms }) => stream_code !== 3 || ms > statementSeconds * 500)) {
    throw new Error(`the open streams were not cut at once: ${JSON.stringify(result.streams_ended)}`);
  }
  result.refused_call = await refusal("echo", "let me in");
  await beside.refusal("echo", "let me in");
  await load(`${origin}/index.html`);
  result.refused_visit = await refusal("open", null);

  // Told to, it forgets the pairing.
  await ask("forget");
  const left = JSON.parse(await evaluate(`(${everythingStored})()`));
  if (left.keys.length || left.bytes.length || left.text.some((t) => t.includes("kuri-link"))) {
    throw new Error(`the page still keeps ${JSON.stringify(left)}`);
  }

  // All that the browser wrote to disk, now that it has. No transport key is
  // there. The long-term key may be: the browser has to keep it somewhere.
  await tab.send("Browser.close");
  await until("Chrome to stop", async () => browser.exitCode !== null || browser.signalCode !== null);
  const onDisk = new Set();
  let scanned = 0;
  for (const entry of readdirSync(profile, { recursive: true, withFileTypes: true })) {
    if (!entry.isFile()) continue;
    const written = readFileSync(join(entry.parentPath, entry.name));
    scanned += written.length;
    for (const found of privateHalvesIn(written, publics)) onDisk.add(found);
  }
  if (!scanned) throw new Error(`the browser wrote nothing in ${profile}`);
  if (keys.some((transport) => onDisk.has(transport))) throw new Error("a transport key is on the disk");
  result.profile_bytes_searched = scanned;
  result.browser_keeps_long_term_key_in_its_profile = onDisk.has(identity);

  result.page_errors = problems;
  // A Content-Security-Policy violation is a page error too.
  if (problems.length) throw new Error(`the page reported errors: ${JSON.stringify(problems)}`);
  return result;
}

let code = 0;
try {
  console.log(JSON.stringify(await main(), null, 1));
} catch (e) {
  code = 1;
  console.error("harness:", e.message);
  for (const child of children) {
    if (child.label !== "chrome") console.error(`--- ${child.label}\n${child.output().slice(-3000)}`);
  }
} finally {
  stopAll();
  await sleep(500);
  rmSync(dir, { recursive: true, force: true });
  process.exit(code);
}
