import init, { newKey, pair, connect } from "./pkg/kuri_link_browser.js";

const log = (s) => { document.getElementById("log").textContent += s + "\n"; };

// The ticket comes after the '#': a browser never sends that part to the
// server the page comes from, nor in a Referer. Read it once, then remove it
// from the address bar and from the history.
const ticket = decodeURIComponent(location.hash.slice(1)).trim();
if (location.hash) history.replaceState(null, "", location.pathname + location.search);

const wasm = await init();

// Pair first, then connect: a relay that carries only paired keys refuses a
// node that reaches it before its key is paired.
//
// The key and the back end's address are what a page keeps between visits.
// This example keeps them in memory only, so a reload has to pair again.
async function run({ upper = [], idleMs = 0 } = {}) {
  if (!ticket) throw new Error("no ticket after the #");
  const out = {};
  const key = newKey();
  let t = performance.now();
  const backEnd = await pair(key, ticket);
  out.pair_ms = performance.now() - t;

  t = performance.now();
  const session = await connect(key, backEnd, "echo");
  out.connect_ms = performance.now() - t;
  out.id = session.id();
  out.path = session.path();
  try {
    t = performance.now();
    out.echo = await session.echo("hello from a page");
    out.echo_ms = performance.now() - t;
    out.upper = [];
    for (const bytes of upper) {
      const [sent_ms, total_ms] = await session.upper(bytes);
      const mib = bytes / 1048576;
      out.upper.push({ bytes, sent_ms, total_ms, up_mib_s: mib / (sent_ms / 1000), down_mib_s: mib / ((total_ms - sent_ms) / 1000) });
    }
    if (idleMs > 0) {
      await new Promise((ok) => setTimeout(ok, idleMs));
      t = performance.now();
      out.echo_after_idle = await session.echo("still there");
      out.echo_after_idle_ms = performance.now() - t;
    }
  } finally {
    await session.close();
  }
  out.wasm_memory_mib = wasm.memory.buffer.byteLength / 1048576;
  log(JSON.stringify(out, null, 1));
  return out;
}

// For the harness: the ticket is already gone from the address.
window.kuriLink = { run, ticketRead: ticket !== "", href: () => location.href };

const go = document.getElementById("go");
go.disabled = !ticket;
go.onclick = () => {
  go.disabled = true;
  run({ upper: [1 << 20] }).catch((e) => log("error: " + e));
};
