// Runs the Flutter web example end to end on this machine, as README.md describes:
// an iroh-relay that asks a kuri-link-gateway whom to carry, the echo back end
// behind the gateway, the page served over HTTP on loopback with a strict
// Content-Security-Policy, and headless Chrome driven over the DevTools
// protocol. The page pairs with a browser ticket passed after the '#', then
// binds its node to the relay, calls echo and streams through upper. Prints
// the page's measurements as JSON.
//
//   CHROME=/path/to/chrome IROH_RELAY=/path/to/iroh-relay \
//     node examples/web/harness.mjs [--bytes N,N...] [--idle SECONDS]
//
// BIN names the directory with kuri-link-gateway and kuri-link-echo-server
// (default: target/debug of this workspace).

import { spawn, execFile } from "node:child_process";
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, rmSync, existsSync } from "node:fs";
import { createServer } from "node:http";
import { createServer as createTcp, connect as tcpConnect } from "node:net";
import { tmpdir } from "node:os";
import { join, extname, normalize } from "node:path";
import { fileURLToPath } from "node:url";

const here = fileURLToPath(new URL(".", import.meta.url));
const www = join(here, "build", "web");
const bin = process.env.BIN ?? join(here, "..", "..", "target", "debug");
const chrome = need("CHROME");
const relayBin = need("IROH_RELAY");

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

async function main() {
  const relayPort = await freePort();
  const accessPort = await freePort();
  const pagePort = await freePort();
  const relay = `http://127.0.0.1:${relayPort}`;

  // The relay carries whom the gateway says: the gateway, its paired phones
  // and back ends, and a browser ticket's temporary key while it is live.
  const relayConfig = join(dir, "relay.toml");
  writeFileSync(relayConfig, [
    `http_bind_addr = "127.0.0.1:${relayPort}"`,
    "enable_quic_addr_discovery = false",
    "enable_metrics = false",
    "[access.http]",
    `url = "http://127.0.0.1:${accessPort}/"`,
    "",
  ].join("\n"));
  start(relayBin, ["--dev", "--config-path", relayConfig], "iroh-relay");
  await until("the relay", () => tcpOpen(relayPort));

  mkdirSync(gatewayDir, { mode: 0o700 });
  start(join(bin, "kuri-link-gateway"),
    ["--dir", gatewayDir, "--bind", "127.0.0.1", "--relay", relay, "--relay-access", `127.0.0.1:${accessPort}`],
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

  const ticket = ticketOf(await gatewayCmd("pair", "browser", "--app", "echo"));
  const url = `http://127.0.0.1:${pagePort}/index.html#${ticket}`;

  const profile = join(dir, "chrome");
  // Chrome's sandbox stays on unless asked: containers often need it off.
  const sandbox = process.env.CHROME_NO_SANDBOX ? ["--no-sandbox"] : [];
  const browser = start(chrome, ["--headless", ...sandbox, "--remote-debugging-port=0",
    `--user-data-dir=${profile}`, "about:blank"], "chrome");
  const wsUrl = await until("Chrome", async () => browser.output().match(/DevTools listening on (ws:\S+)/)?.[1]);
  const port = new URL(wsUrl).port;
  const targets = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
  const ws = new WebSocket(targets.find((t) => t.type === "page").webSocketDebuggerUrl);
  await new Promise((ok) => ws.addEventListener("open", ok));
  let next = 1;
  const waiting = new Map();
  const problems = [];
  ws.addEventListener("message", (e) => {
    const m = JSON.parse(e.data);
    if (m.id && waiting.has(m.id)) { waiting.get(m.id)(m); waiting.delete(m.id); }
    if (m.method === "Runtime.exceptionThrown") problems.push(m.params.exceptionDetails.exception?.description);
    if (m.method === "Log.entryAdded" && m.params.entry.level === "error") problems.push(m.params.entry.text);
  });
  const send = (method, params = {}) => new Promise((ok) => {
    const id = next++;
    waiting.set(id, ok);
    ws.send(JSON.stringify({ id, method, params }));
  });
  const evaluate = async (expression) => {
    const r = await send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
    if (r.result?.exceptionDetails) {
      const ex = r.result.exceptionDetails.exception;
      throw new Error(ex?.value ?? ex?.description ?? r.result.exceptionDetails.text);
    }
    return r.result?.result?.value;
  };
  await send("Runtime.enable");
  await send("Log.enable");
  await send("Page.enable");
  await send("Page.navigate", { url });
  await until("the page", () => evaluate("window.kuriLink !== undefined"));

  const href = await evaluate("window.kuriLink.href()");
  if (href.includes("#") || href.includes("KURI-LINK")) throw new Error(`the ticket is still in the address: ${href}`);
  if (requested.some((r) => r.includes("KURI-LINK"))) throw new Error("the ticket reached the page's server");
  if (!(await evaluate("window.kuriLink.ticketRead"))) throw new Error("the page did not read the ticket");

  const result = JSON.parse(await evaluate(`window.kuriLink.run(${JSON.stringify({ upper: bytes, idleMs })})`));
  const status = await gatewayCmd("status");
  result.paired_as_phone = status.includes(result.id);
  result.ticket_removed_from_address = true;
  result.page_errors = problems;
  // A Content-Security-Policy violation is a page error too.
  if (problems.length) throw new Error(`the page reported errors: ${JSON.stringify(problems)}`);
  ws.close();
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
