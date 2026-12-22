# Kuri Link in a web page, from Flutter

A web page cannot send UDP, so it reaches its back end only through a relay.
This example is a Flutter web app on Kuri Link's Dart package. It pairs with a
*browser ticket* (one with a temporary key, which the relay carries while the
ticket is live), then binds the page's node to the relay and calls the example
back end's `echo` and `upper`, once also so that the method fails partway. At
last it asks for an application the back end does not have, and checks that it
hears so.

The order matters: pair first, then connect. A relay that carries only paired
keys refuses a node bound to it before its key is paired
([integration.md](../../docs/integration.md#5-pair)).

The ticket travels after the `#` of the page's address, which a browser never
sends to the page's server, and the page removes it with
`history.replaceState` as soon as it has read it.

## Build

```sh
cargo install wasm-bindgen-cli --version 0.2.129   # once: the version in Cargo.lock
examples/web/build.sh
```

`build.sh` builds `kuri-link-ffi` for `wasm32-unknown-unknown` on the
repository's toolchain, writes its glue with `wasm-bindgen --target web` into
`web/pkg`, and runs `flutter build web --no-web-resources-cdn --csp`, so the
page in `build/web` fetches nothing from anywhere but its own origin.

## Run it end to end

`harness.mjs` starts, on loopback: an `iroh-relay` that asks a
`kuri-link-gateway` whom to carry, the echo back end behind the gateway, an
HTTP server for `build/web` with a strict Content-Security-Policy, and headless
Chrome driven over the DevTools protocol. It issues a browser ticket, opens the
page with it after the `#`, checks that the ticket left the address bar and
never reached the page's server, and prints the page's measurements. Any page
error, a policy violation included, fails the run.

```sh
cargo build -p kuri-link-gateway -p kuri-link-echo
cargo install iroh-relay --version 1.3.0 --features server   # once
CHROME=/path/to/chrome-headless-shell IROH_RELAY=$(command -v iroh-relay) \
  node examples/web/harness.mjs --bytes 1048576,104857600 --idle 20
```

Node 22 or later (it uses the built-in `WebSocket`). Chrome runs with its
sandbox; in a container that cannot give it one, set `CHROME_NO_SANDBOX=1`.

## The policy a page needs

The harness serves the page with the policy a deployment would use:

```
default-src 'none'; script-src 'self' 'wasm-unsafe-eval';
style-src 'self' <Flutter's two style hashes>; img-src 'self';
connect-src 'self' <the relay>; base-uri 'self'; form-action 'none';
frame-ancestors 'none'
```

No `'unsafe-eval'`, no `'unsafe-inline'`, and no cross-origin isolation
headers. The two hashes are of the style elements Flutter injects; a Flutter
upgrade that changes them fails the harness, which prints the new hashes.

## What this example does not settle

- **Where a page keeps its key.** It keeps it in memory, so a reload pairs
  again. An app keeps the 32 bytes of `newKey()` in the page's storage;
  clearing the site's data then means pairing again.
- **Who serves the page.** The page's origin is part of the security model
  ([design.md](../../docs/design.md)): one origin for this page alone, with a
  policy like the harness's.
