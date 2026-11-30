# Kuri Link in a browser

A web page cannot send UDP, so it reaches its back end only through a relay.
This example builds Kuri Link for `wasm32-unknown-unknown`, pairs with a
*browser ticket* (one with a temporary key, which the relay carries while the
ticket is live), then binds the page's node to the relay and calls the
example back end's `echo` and `upper`.

The order matters: pair first, then connect. A relay that carries only paired
keys refuses a node bound to it before its key is paired
([integration.md](../../docs/integration.md#5-pair)).

The ticket travels after the `#` of the page's address, which a browser never
sends to the page's server, and the page removes it with
`history.replaceState` as soon as it has read it.

## Build

```sh
cargo build --release -p kuri-link-browser --target wasm32-unknown-unknown
wasm-bindgen --target web --out-dir examples/browser/www/pkg \
  target/wasm32-unknown-unknown/release/kuri_link_browser.wasm
```

`wasm-bindgen` (the CLI) must be the same version as the `wasm-bindgen`
crate this example pins in `Cargo.toml`
(`cargo install wasm-bindgen-cli --version 0.2.129`).

## Run it end to end

`harness.mjs` starts, on loopback: an `iroh-relay` that asks a
`kuri-link-gateway` whom to carry, the echo back end behind the gateway, an
HTTP server for `www/` with a strict Content-Security-Policy, and headless
Chrome driven over the DevTools protocol. It issues a browser ticket, opens the
page with it after the `#`, checks that the ticket left the address bar and
never reached the page's server, and prints the page's measurements.

```sh
cargo build -p kuri-link-gateway -p kuri-link-echo
cargo install iroh-relay --version 1.3.0 --features server   # once
CHROME=/path/to/chrome-headless-shell IROH_RELAY=$(command -v iroh-relay) \
  node examples/browser/harness.mjs --bytes 1048576,104857600 --idle 20
```

Node 22 or later (it uses the built-in `WebSocket`). Chrome runs with its
sandbox; in a container that cannot give it one, set `CHROME_NO_SANDBOX=1`.

## What this example does not settle

- **Where a page keeps its key.** It keeps it in memory, so a reload pairs
  again. A real page keeps it in IndexedDB; clearing the site's data then
  means pairing again.
- **Who serves the page.** The page's origin is part of the security model
  ([design.md](../../docs/design.md)): one origin for this page alone, with a
  strict policy like the harness's.
- **A Flutter web front end** on this build.
