# Kuri Link in a web page, from Flutter

A web page cannot send UDP, so it reaches its back end only through a relay.
This example is a Flutter web app on Kuri Link's Dart package. It pairs once,
with a *browser ticket* (one with a temporary key, which the relay carries while
the ticket is live). Then, and on every later visit, it calls the example back
end's `echo` and `upper`, the latter once also so that the method fails partway,
and asks for an application the back end does not have, to check that it hears
so.

The page's key is its browser's: made there, kept there, and given to no one,
this page included. The page connects as another key, new at each visit and
written nowhere, for which the browser's key signs
([design.md](../../docs/design.md#web-pages-a-key-that-only-signs)). What the
page itself keeps, in its local storage, is where its back end is.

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

`harness.mjs` starts, on loopback: a `kuri-link-gateway` that serves its own
relay, the echo back end behind it, an HTTP server for `build/web` with a strict
Content-Security-Policy, and headless Chrome driven over the DevTools protocol.
Then it checks, in this order:

1. The page pairs with a browser ticket for its origin, passed after the `#`.
   The ticket is gone from the address bar and never reached the page's server.
   The page calls and streams, sees a stream that failed as one, and is told of
   an application that is not served.
2. Loaded again, the page is the same device under another transport key. A
   stream runs on while the browser signs for that key several times.
3. Open in a second tab too, the page is the same device there, under a transport
   key of that tab's own. Both tabs keep their one connection to the relay and
   an open stream, and get their answers, for `--tabs` seconds.
4. The page stored one key, which the browser refuses to give out, and no
   private key's bytes: not in local or session storage, IndexedDB, a cookie, a
   cache, the console or an address. It looks for them by their public half, so
   it finds a key it was never told.
5. Unpaired, both tabs' open streams end at once, and the page is refused at its
   next call and at its next visit. Told to forget the pairing, it keeps nothing
   of it.
6. No transport key is in what the browser wrote to disk. The page's long-term
   key may be: the browser has to keep it somewhere, and the run says what it
   found.

It prints the page's measurements with that. Any page error, a policy violation
included, fails the run.

```sh
cargo build -p kuri-link-gateway -p kuri-link-echo
CHROME=/path/to/chrome-headless-shell \
  node examples/web/harness.mjs --bytes 1048576,104857600 --idle 20 --tabs 180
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

- **When the browser drops the key.** Clearing the site's data unpairs the page
  in all but name, and a browser short of room may clear it by itself unless the
  page has asked for persistent storage, which this one does not. It then takes
  a new ticket, and the old device is unpaired at the gateway.
- **Browsers other than Chrome.** Only Chrome has been tried.
- **Who serves the page.** The page's origin is part of the security model
  ([design.md](../../docs/design.md)): one origin for this page alone, with a
  policy like the harness's.
