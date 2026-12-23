# Using Kuri Link in an app

This guide puts Kuri Link into a Flutter app of your own: a Dart front end,
and a Rust back end that runs in the app's process, on another device, or
either, chosen at run time. It goes step by step and points at the files in
this repository that already do each step; `examples/app` is a complete app
built this way. The Dart API is described in detail in
[`dart/README.md`](../dart/README.md), and the wire format and security model
in [`design.md`](design.md).

## What runs where

- **The front end is Dart**: the `kuri_link` package. It starts this device's
  node, pairs with a back end, opens an application on it, and makes calls and
  opens streams.
- **The back end is Rust**: a `Methods` value (or your own `Service`) per
  application. The same value serves both placements:
  - *in the app's process*: your app's native library registers it with
    `register_local`, and the front end opens `Backend.local()`;
  - *on another device*: a Rust program you run serves it from a `Node`, and
    the front end opens `Backend.remote(peer: ...)`.
- **Serving, pairing and authorization are Rust only.** From Dart a node can
  call a back end, not serve one, and it cannot issue pairing tickets.

## Platforms

| Platform | State |
|---|---|
| Linux desktop, x86_64 | Works. `examples/app` builds and runs, and its integration test passes with the back end in process and in another process over loopback. |
| Android, arm64-v8a and x86_64 | Works. `examples/app` builds for both ABIs, and has been tested on a phone (WiFi, mobile data, through a relay, switching between networks; from outside the home with no relay, after the back end restarted and after it moved to another port) and on the emulator. |
| macOS, Apple silicon | Works. The Rust tests and the Dart package's tests pass, and `examples/app` builds, for both architectures in release, and runs; its integration test passes with the back end in process and in another process over loopback. |
| iOS | Runs on the simulator. `examples/app` builds for devices and the simulator, and its integration test passes on the simulator with the back end in process and in another process over loopback; no device has run it yet. Needs libc pinned for now (step 2). |
| Fuchsia, arm64 | Runs as a back end, not as a front end: no Flutter, no Dart. The echo server, built for `aarch64-unknown-fuchsia` with the Fuchsia SDK, has served a Linux front end on a Khadas VIM3 over Ethernet and WiFi, and reached a relay before the board had set its clock. Some dependencies need patches (step 4). |
| Windows | Not yet. Nothing here builds or bundles the native library for it, and nothing has been tested on it. |
| Web (`wasm32-unknown-unknown`) | Works in Chrome through a relay only, since a page cannot open raw UDP. The library and `kuri-link-ffi` build there without port mapping, mDNS or network watching. `examples/web`, a Flutter web app, pairs with a browser ticket, calls and streams through a relay that carries only paired keys, under a strict Content-Security-Policy; tested in headless Chrome on one machine, by hand: CI only checks that the Rust side builds and lints for the web, and analyzes the Dart side. Its browser keeps the page's key and gives it to no one, which takes Ed25519 in WebCrypto: Chrome 137 or later, and by their documentation Firefox 129 and Safari 17, where nobody has tried it (step 2). |

## Versions

An app with a Flutter front end depends on a git tag, and names the same one
in Cargo and in pub: `kuri-link-ffi` and the Dart package are not published.
(A Rust program alone can take `kuri-link` from crates.io instead, from 0.3.3
on; with the FFI, take both from the tag, or the two would build different
copies of `kuri-link`.)

```toml
[dependencies]
kuri-link = { git = "https://github.com/kuriyen/kuri-link", tag = "v0.9.0" }
kuri-link-ffi = { git = "https://github.com/kuriyen/kuri-link", tag = "v0.9.0" }
```

```yaml
dependencies:
  kuri_link:
    git:
      url: https://github.com/kuriyen/kuri-link
      path: dart
      ref: v0.9.0
```

The Dart package's generated code and the Rust side each carry a hash of the
API they were generated from, and `KuriLinkLib.init` fails when the two
differ. So Cargo and pub must name the same version. Both sides also pin
flutter_rust_bridge to exactly 2.13.0; an app cannot use another version of it
alongside Kuri Link.

The compatibility promise is in [`CHANGELOG.md`](../CHANGELOG.md): from 0.1.0
on, peers that speak wire format 1 keep working together across releases, so
a phone app and a back end can be updated on different days; the Rust and
Dart APIs follow Cargo's 0.x rules, so 0.3.x releases do not break them and
0.4 may.

## 1. Make one native library

An app ships exactly one native library, holding both the Kuri Link bindings
and its in-process back ends. In-process back ends register in a registry
inside the `kuri-link` crate; a second library would carry a second registry,
and `Backend.local()` would find nothing in it. [`dart/README.md`](../dart/README.md)
("One native library per app") has the details.

Make it a crate of your own, with the dependencies above and:

```toml
[lib]
# cdylib: the app's native library. lib: so that a server program (step 4)
# can depend on the crate and serve the same methods.
crate-type = ["lib", "cdylib"]
```

```rust
use kuri_link::Methods;

// Without this line the bindings' entry points are not exported.
pub use kuri_link_ffi;

pub const APP: &str = "calc";

pub fn methods() -> Methods {
    Methods::new().typed("add", |_caller, (a, b): (i64, i64)| async move { Ok(a + b) })
}

/// Called once from Dart at start-up, before `Backend.local()` is opened.
#[no_mangle]
pub extern "C" fn my_app_register() {
    kuri_link::register_local(APP, methods());
}
```

`Methods` has three kinds of method: `unary` takes and returns CBOR values,
`typed` converts arguments and result through serde, and `duplex` takes over
a raw byte stream once it accepts. `examples/echo/src/lib.rs` has one of each.
How a stream ends is in [Streams](#streams).

- An app with no in-process back end still needs a library that exports the
  bindings: the crate above without `register_local` does, and so does
  `libkuri_link_ffi.so` as this repository builds it.
- An app with a Rust API of its own to call from Dart through
  flutter_rust_bridge cannot put it in a second generated library: two
  generated crates cannot share one library, so it has to be generated
  together with this one.

## 2. Build it with the app

Each platform's Flutter build runs Cargo and puts the library where the app
loads it from. Copy the steps from `examples/app`:

- **Linux.** `linux/CMakeLists.txt` adds a target that runs
  `cargo build --lib` for the crate, and installs the `.so` into the bundle's
  `lib/` directory, next to the Flutter engine. The app loads it from there.
- **Android.** `android/app/build.gradle.kts` runs `cargo ndk` for arm64-v8a
  and x86_64 before Gradle merges the JNI libraries, and copies only your
  library into them: the same Cargo build also leaves `libkuri_link_ffi.so`
  in the target directory, which the app does not need. The loader then finds
  the library by name. It needs the Android targets and
  [cargo-ndk](https://github.com/bbqsrc/cargo-ndk):

  ```sh
  rustup target add aarch64-linux-android x86_64-linux-android
  cargo install cargo-ndk
  ```
- **macOS and iOS.** A build phase of the Runner target in each Xcode project
  runs `darwin/build_library.sh`. It runs `cargo build --lib` for each
  architecture Xcode builds, joins the results with `lipo`, names the library
  by `@rpath`, puts it in the app's Frameworks and signs it with the app's
  identity. iOS loads code only from frameworks, so there the library is the
  binary of a framework with an `Info.plist` of its own. It needs the targets:

  ```sh
  rustup target add aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios
  ```

  Run Cargo as a terminal would, not with Xcode's environment as it stands.
  Xcode's clang finds an SDK only through `SDKROOT`, which names the app's
  platform and is wrong for the build scripts Cargo compiles to run on the
  Mac; and an iOS build sets `MACOSX_DEPLOYMENT_TARGET` to the SDK's version,
  which can be newer than the Mac. Keep the deployment target of the platform
  being built: rustc and the C compiler must agree on it, or the link fails.

  **For iOS, pin libc for now.** netdev, which iroh uses to list network
  interfaces, does not build for iOS against libc 0.2.190 or later, which
  declares the `in6_ifreq` it uses on macOS only. Until a release of netdev
  builds, keep libc at 0.2.189 in the app's lockfile, as this repository does:

  ```sh
  cargo update -p libc --precise 0.2.189
  ```

At start-up, load the library, register the in-process back end, and start
this device's node:

```dart
import 'dart:ffi';
import 'dart:io';

import 'package:kuri_link/kuri_link.dart';

String nativeLibrary() {
  final dir = File(Platform.resolvedExecutable).parent.path;
  if (Platform.isAndroid) return 'libmy_app_native.so';
  if (Platform.isMacOS) return '$dir/../Frameworks/libmy_app_native.dylib';
  if (Platform.isIOS) {
    return '$dir/Frameworks/my_app_native.framework/my_app_native';
  }
  return '$dir/lib/libmy_app_native.so';
}

Future<LinkNode> startLink(String dataDir, List<String> relays) async {
  final library = nativeLibrary();
  await KuriLinkLib.init(externalLibrary: ExternalLibrary.open(library));
  DynamicLibrary.open(library).lookupFunction<Void Function(), void Function()>(
    'my_app_register',
  )();
  return LinkNode.start(keyPath: '$dataDir/device.key', relays: relays);
}
```

The key file is created on first start and is this device's identity: every
back end it pairs with knows it by that key. Keep it in the app's private
storage (`examples/app` uses `getApplicationSupportDirectory()` from
`path_provider`) and keep it across updates, or the device has to pair again.
One node per app process is enough.

**Apple's permissions.** A sandboxed macOS app needs
`com.apple.security.network.client` and `com.apple.security.network.server`
in its entitlements, Debug and Release alike, or its node can neither dial nor
be reached. iOS, and macOS since version 15, ask the user before an app uses
the local network; say why in `Info.plist` under
`NSLocalNetworkUsageDescription`. Loopback needs no permission.

### In a web page

A Flutter web app takes the same Dart package; the native library becomes a
WebAssembly build of the same crate, which the page serves next to itself.
Copy `examples/web/build.sh`:

```sh
cargo build --release -p my-app-ffi --target wasm32-unknown-unknown
wasm-bindgen --target web --no-typescript --out-dir web/pkg \
  --out-name kuri_link_ffi target/wasm32-unknown-unknown/release/my_app_ffi.wasm
flutter build web --release --no-web-resources-cdn --csp
```

The crate builds on the repository's own stable toolchain, single-threaded:
not flutter_rust_bridge's `build-web`, whose threaded build (nightly,
`+atomics`) stalled the first relay handshake of a page for ten seconds and
needs the page served cross-origin isolated. `wasm-bindgen` (the CLI) must be
the version of the `wasm-bindgen` crate in your `Cargo.lock`. Keep tokio's
`rt-multi-thread` feature off the web build (`kuri-link-ffi/Cargo.toml` shows
how): tokio refuses it on wasm32.

Load it with `loadWebLibrary` instead of opening a file, pair the page once,
with a ticket for a browser (step 5), and start its node by the name the key was
paired under:

```dart
await KuriLinkLib.init(externalLibrary: await loadWebLibrary());

// Once. What comes back is where the back end is, which is no secret.
save(await pairWebPage(name: 'calc', ticket: ticket));

// On that visit and on every later one.
final node = await LinkNode.startInWebPage(name: 'calc');
final client = await node.connect(peer: stored, app: 'calc');
```

**The browser keeps the page's key.** It makes the key, signs with it for the
page, and gives its bytes to no one, so code that gets into the page cannot
carry the device off. The node connects as another key, made for the visit and
written nowhere, and shows the back end a statement of ten minutes, signed by
the browser, that it speaks for the paired one. It renews that by itself while a
connection is in use, streams included. A page that is unpaired is out as any
device is: its open streams end at once, and its next request is refused. What
follows from it:

- **The gateway must be of the page's release or later,** or the back end, where
  the page reaches one without a gateway. And a relay that carries only paired
  devices must be the one the gateway serves itself (`--serve-relay`, see Relays
  below). Otherwise the page is refused, and `LinkError` says that this may be
  why.
- **The page needs `https://`,** or `localhost`: elsewhere browsers have no
  WebCrypto.
- **Code in the page is still the page while it is open:** it can make requests
  and have the browser sign. So the page should be the only thing on its origin,
  with a strict content security policy.
- **Keys belong to the origin.** All pages on it share them by their names: give
  each back end a name of its own. `webKeyId(name)` says which device a name is,
  and is `null` before pairing.
- **The browser may drop the key** with the rest of the site's data: when its
  person clears it, when room runs short, and in Safari after seven days of use
  without a visit to the site. Ask for persistent storage
  (`navigator.storage.persist()`) where that matters, and pair again when
  `webKeyId` is `null`. The old device stays in the back end's list until it is
  unpaired there.
- **A page that kept `newKey()`'s bytes pairs anew.** Such a key may have been
  copied already, so it is not brought over: call `pairWebPage` with a new
  ticket, delete the bytes from the page's storage, and unpair the old key.
  `LinkNode.startWithKey` still works in a page, with that weakness.
- **The home puts the new pairing in the old one's place.** To the back end a page
  that pairs anew is one device more, whether it moved to a key of its browser's
  or the browser dropped that key. If nobody unpairs the old one, the list of
  devices grows by one each time, and the old key, which someone may have copied,
  still opens everything it did. So once a page has paired, unpair the device
  that was this page until then: the one paired for the same page, from the same
  origin, as the same person. `PeerSet::paired_as` says the last two of each
  device, and its role; which page it is, the home knows from having issued the
  ticket. Do it once the new key is paired, not before, or a page whose ticket ran
  out is left with nothing. If the same person has that page in two browsers, ask
  which one it replaces.

`loadWebLibrary` imports the glue as a module of the page's own origin and
evaluates no text as code, so the page can run under
`script-src 'self' 'wasm-unsafe-eval'`. With `--no-web-resources-cdn` Flutter
fetches nothing from elsewhere; it does inject two style elements of its own,
which `examples/web/harness.mjs` allows by hash, with `img-src 'self'` for the
icon. Nothing more is needed: no `'unsafe-eval'`, no `'unsafe-inline'`, and no
cross-origin isolation headers. One thing such a policy refuses that Flutter
otherwise does: for a character its bundled fonts lack (CJK, symbols, emoji)
Flutter fetches a fallback font from Google's font CDN. Either serve those
fonts from the page's origin (set `fontFallbackBaseUrl` in
`web/flutter_bootstrap.js` and copy the files the engine names next to the
page; kuri-pub's front end does) or allow the CDN, which then learns when the
page is used.

## 3. Choose the back end

Where the back end runs is configuration. The code that picks it is the only
code that differs:

```dart
final backend = useLocal
    ? const Backend.local()
    : Backend.remote(peer: pairedBackEnd);
final client = await node.openApp(app: 'calc', backend: backend, credential: null);
```

Everything after that line is the same for both. Arguments and results are
CBOR, encoded and decoded with the [`cbor`](https://pub.dev/packages/cbor)
package; empty arguments stand for CBOR null:

```dart
import 'dart:convert';
import 'dart:typed_data';

import 'package:cbor/cbor.dart';

Future<int> add(LinkClient client, int a, int b) async {
  final args = CborList([CborSmallInt(a), CborSmallInt(b)]);
  final out = await client.call(
    method: 'add',
    argsCbor: Uint8List.fromList(cbor.encode(args)),
  );
  return (cbor.decode(out) as CborInt).toInt();
}

// A method served with `Methods::duplex`: write, finish, then read the reply.
Future<String> upper(LinkClient client, String text) async {
  final io = await client.open(method: 'upper', argsCbor: Uint8List(0));
  await io.write(data: utf8.encode(text));
  await io.finish();
  return utf8.decode(await io.readToEnd());
}
```

`EchoPanel` in `examples/app/lib/main.dart` is a widget written this way: it
gets a `LinkClient` and never learns where the back end runs.

A request that fails throws `LinkError`, and so does connecting. Its `fault` is
set when the back end answered:

| `fault` | Meaning |
|---|---|
| `denied` | The back end does not admit this device: pair first, or pair again. |
| `methodNotFound` | The application serves no method by that name. |
| `badRequest` | The arguments did not fit the method. |
| `app` | The method ran and failed. |
| `unavailable` | A gateway answered, and the back end that serves the application there is away: try again later. |
| `notServed` | The peer answered, and has no such application: none by that name, or none this release can talk to. |
| `unsupportedVersion` | The back end does not speak this wire version. |
| `unknown` | A code from a newer back end. |
| `null` | No answer came: a bad argument on this side, an unreachable back end, a broken stream. |

`notServed` comes from connecting, or from the first request after a lost
connection. Waiting does not mend it: someone adds the application to the
home, or updates one of the two sides, for the refusal looks the same when the
peer speaks another version of the wire format. The peer has not proven its
key at that point, so show it to the person, and keep the pairing. In Rust it
is `Error::Connect` with `failure: ConnectFailure::NotServed`, inside a
`CallError::Connect` when a request had to connect again; `Unreached` is a
peer that did not answer.

Reading a stream throws one too when the back end broke off partway, so a
`readToEnd` that returns has everything. Its `streamCode` is then the code the
stream ended with: `1` when the method failed, `4` when the front end should
open the stream again, and what your back end says from `16` on (see
[Streams](#streams)).

### Streams

A stream has two directions, and each ends on its own: cleanly, when its
sender shuts it down (`send.shutdown()`, `finish()` in Dart), or with an error,
which makes the other side's reads fail instead of coming to an end. So a
reader that comes to the end has everything.

- **A method that fails partway returns its error,** and `Methods::duplex`
  ends the stream with one on the caller's side. A `Service` of your own gets
  the same by making its handlers with `open_handler`.
- **A side that gives up says so.** `io.reset(code)`, `io.reset(code: 17)` in
  Dart, ends both directions with an error; `send.reset(code)` and
  `recv.stop(code)` one of them. Dropping a stream, or disposing of it in
  Dart, ends it cleanly, which the other side takes for the whole. Codes 0 to
  15 are Kuri Link's own, and yours start at 16.
- **A failed read or write says why** in `StreamError::of(&error)`: `Reset` or
  `Stopped`, with the code, which is `streamCode` in Dart. It is `None` when no
  one ended the stream, as when the connection was lost.
- **A method that waits for something else than its stream,** such as news to
  pass on, waits for its caller to leave as well: `io.send.closed()`, in a
  `select!` with the news. Otherwise it goes on until there is something to
  write, long after the caller has gone, and counts as open all that time.
- **A stream lasts as long as its caller's right to it.** Once the device is
  unpaired, or its person may no longer use the application, the stream ends
  for both sides with the code `STREAM_DENIED` (3), and the next request says
  why. When what the caller claims changes, such as whether its person is a
  minor, it ends with `STREAM_CLAIMS_CHANGED` (4): the front end opens the
  method again, which gets the claims as they are. A method that sends something in pieces
  should therefore let its caller say where to go on.
- **Many streams leave room for calls.** A node runs 100 of them at once on a
  device's connection, and 1000 behind a gateway, where the devices share one.
  One more waits until another ends, and calls go through meanwhile.
  `NodeBuilder::max_streams` sets another number: more if every device follows
  many things at once, fewer on a machine with little memory, since a stream
  holds up to 1.25 MB of what its caller sent while the method does not read.

`Duplex::pipe` makes a stream in memory that ends the same ways, to test a
method with.

## 4. Serve it from another device

A remote back end is a Rust program with a `Node` that serves the same
`Methods` and lets devices pair:

```rust
use std::path::Path;
use std::time::Duration;

use kuri_link::{load_or_create_key, Node, Pairing, PeerSet, Relays};

let pairing = Pairing::new(PeerSet::open("paired-devices")?);
let node = Node::builder()
    .secret_key(load_or_create_key(Path::new("server.key"))?)
    .port(stored_port) // chosen once, kept like the key: see below
    .port_mapping(owner_chose_it) // opens a port on the router: see below
    .relays(Relays::None)
    .pairing(pairing.clone())
    .serve(my_app_native::APP, my_app_native::methods())
    .bind()
    .await?;

// With port mapping on, let the router answer first, so the ticket carries
// the public address. Off, this returns at once.
let reach = node.reach(Duration::from_secs(5)).await;
// Show this as a QR code, next to the back end, when a device asks to pair.
let ticket = pairing.issue(node.addr(), Duration::from_secs(120));
println!("{ticket}");
```

- **Keep the key, the port and the paired set**, as above, so a device paired
  once still finds the back end, and is still admitted, after a restart.
- **Who may call.** With `pairing`, the node's applications admit the paired
  devices and no one else; the caller's key is proven by the handshake.
  `NodeBuilder::authorizer` replaces that with your own `Authorizer`, which
  also sees the `credential` bytes a front end passes to `openApp`. Without
  either, the node refuses everyone.
- **Unpairing** is `pairing.peers().remove(&id)`. At once, it ends the streams
  the device has open and refuses whatever it asks for next, even on a
  connection already open. Taking an application from it with `rescope` does
  the same for that application, and removing its person from the household
  for all of them (see [Streams](#streams)).
- **An `Authorizer` of your own** is asked at each request, and again about
  those under way when the paired devices change. If it goes by anything else
  that changes, it says so in `Authorizer::changes`; otherwise a stream it
  would refuse by now stays open.

`examples/echo/src/bin/kuri-link-echo-server.rs` is a complete server: it
takes the key, port, paired set and relays as arguments, waits for the router
before it issues the ticket and says whether devices outside can reach it,
puts its relays in the ticket, and draws the ticket as a QR code on a
terminal.

### On Fuchsia

A back end runs natively on Fuchsia as an ELF component, built for
`aarch64-unknown-fuchsia` with the Fuchsia SDK. It has been tried on one
board, a Khadas VIM3; see the platform table.

- **Patched dependencies.** Kuri Link's own code needs no change, but as
  published some crates under iroh do not build or work there: netwatch has
  no Fuchsia backend to list the interfaces and follow their changes, netdev
  does not build, and mio, libc and noq-udp need small fixes. A Fuchsia build
  patches them until they support it.
- **Capabilities.** The component uses `fuchsia.posix.socket.Provider` for
  its sockets, `fuchsia.net.name.Lookup` to resolve relays' names, a `data`
  storage to keep its key and paired set, and `fuchsia.net.interfaces.State`
  to hear when the network changes. Without the last it still serves, but
  notices no change of address until it restarts.
- **Stopping.** There are no signals: component manager stops the component
  by ending its process, so a server serves until then.
- **The clock.** Until Fuchsia sets its clock from the network, which on a
  board with no battery for its real-time clock can take a day after boot,
  a node checks its relays' certificates without their dates (see the
  changelog); anything else it reaches over TLS waits for the clock.
- **Addresses.** Fuchsia's netstack sends a UDP reply from the address its
  routes choose, not from the one the request came to
  ([fxbug.dev/42094933](https://fxbug.dev/42094933)), so a device can be
  dialed at only some of its addresses: with Ethernet and WiFi on one
  network, only at the preferred interface's, and only at its temporary IPv6
  address where it has one. A node bound to every interface publishes only
  those. One bound with `bind_addr` to an address of its own sends from it.

### In a container

A node lists the addresses of the interfaces it sees, and in a container those
are the container's: another machine cannot dial them. Publish its UDP port, and
give the node the machine's address and that port with
`NodeBuilder::external_addr`, or the gateway with `--address ADDR:PORT`. Keep
the port with `NodeBuilder::port`, so that what is published goes on leading to
it.

### From outside the home

By default a back end opens no port on the home router, so a device away
from home, such as a phone on mobile data, reaches it only through a relay
(see [Relays](#relays)). Forwarding a port adds a direct path, with no relay
and no service in between: turn it on with `NodeBuilder::port_mapping(true)`.
The back end then asks the router itself, by NAT-PMP or UPnP, which home
routers answer in their default settings. It asks for the outside port to be
its own port, and renews the mapping while it runs.

**What turning it on exposes:** the router holds an inbound port that leads to
the back end's machine, for as long as the node runs; after a crash, until the
mapping lapses, at most two hours. Anyone on the internet can send packets to
that port. Only paired devices get past the handshake, but say so to the user
and let them choose. A router that grants only permanent mappings, which
would outlive the back end, is not used.

- **Keep the port.** With `NodeBuilder::port`, the back end listens on the
  same port after a restart, and the router forwards the same outside port
  again, so the address in every ticket it issued stays good. Without it the
  port is random, and every restart gives the back end a new public address,
  which the devices away from home do not learn until they come back. Choose a
  port once, say at random above 1024, and keep it with the key.
- **Ask before issuing a ticket.** `node.reach(timeout)` waits for the
  router's answer, well under a second on a home network, and says what
  devices outside can do:

  | `Reach` | Meaning |
  |---|---|
  | `Public(addr)` | Devices anywhere can dial `addr`. It is in `node.addr()`, so tickets issued from now on carry it. |
  | `BehindNat(addr)` | The router forwards a port, but its own outside address, `addr`, is not public: the ISP puts the home behind its NAT (carrier-grade NAT), or a second router stands in front. |
  | `Unmapped(reason)` | No port is forwarded: mapping is off, or the router does not speak NAT-PMP or UPnP, has them turned off, or grants only permanent mappings. `reason` says which. |

  In the last two cases devices outside cannot reach the back end without a
  relay, while devices on the home network still can. Tell the user so when
  they pair, rather than letting their phone time out later.
- **What still changes the address** is a new public IP from the ISP. The
  back end notices within two minutes, and the devices connected to it learn
  the new address at once (see "Keep the stored address current" under
  [Pair](#5-pair)). A device that is away and not connected at that moment
  learns it once it is back on the home network, if mDNS is on (see below).

Only IPv4 is mapped and judged. The back end's global IPv6 addresses go into
its address as well, but whether the router's firewall lets devices outside
reach them cannot be seen from inside.

## 5. Pair

A ticket is the back end's address (its key, its sockets, its relays) and a
one-time token, as text: `KURI-LINK:` followed by base32. It admits one
device, expires (at most a day after it is issued; keep it to a minute or
two), and lives only in the back end's memory, so a restart withdraws it.
Until it is redeemed it is a secret: whoever presents it first pairs.

On the front end:

```dart
// Read the back end's address without redeeming the ticket, and start the
// node with the relays it names (see Relays below).
final named = ticketBackEnd(ticket: text);
node = await restartWithRelays(node, dataDir, named.relays);

final PeerAddr paired = await node.pair(ticket: text);
save(paired); // id, addrs and relays: everything needed to reach it later
```

On later launches, start the node with the stored address's relays and open
`Backend.remote(peer: stored)`; no ticket is needed again. `PeerStore` in
`examples/app/lib/main.dart` keeps the address as JSON.

**Keep the stored address current.** A back end's address can change after
pairing: the ISP gives the home a new IP, or the router gives the back end a
new address at home. A remote client hears of each change from the back end
itself, after its first request and then as it happens, and dials the new
address from then on. Store it, so the next launch dials it too:

```dart
final client = await node.openApp(
  app: 'calc',
  backend: Backend.remote(peer: stored),
  credential: null,
);
final updates = client.backEndUpdates()!;
for (PeerAddr? now; (now = await updates.next()) != null;) {
  save(now!);
}
```

`next()` returns `null` once the client is disposed, which ends the loop.
`client.backEnd()` is the address as the client knows it now. `follow` in
`examples/app/lib/main.dart` does this.

Pairing goes one way: the back end learns the device's key, and the device
keeps the back end's address. Two nodes that serve each other pair twice.

**A device that reaches the back end only through a relay**, such as a web
page, needs a ticket with a temporary key: `Pairing::issue_with_key` on the
back end, `pair browser` on the gateway. `node.pair` redeems it the same way,
through a short-lived node bound to the temporary key, and pairs the node's
own key; in a web page `pairWebPage` does, and pairs one that the browser makes
and keeps. Such a ticket pairs from anywhere the relay reaches, so keep it
short-lived, and in a link put it after the `#` and remove it from the
address bar with `history.replaceState` once the page has read it. See
[design.md](design.md#pairing-through-a-relay-tickets-with-a-temporary-key)
for what it can and cannot do.

**A device can be paired for some apps or methods only.** Issue its
ticket with `Pairing::issue_scoped` or `issue_with_key_scoped`, or on the
gateway with `--app`, repeated: `pair browser --app pub/get --app pub/list`
pairs a page that may call those two methods of `pub` and nothing else, and
`--app pub` would allow every method of `pub`. Which methods of an app only
read is the app's to say. A device in a scope still follows the address of
an app its scope names. Redeeming another ticket replaces its scope, it is
not merged: to give a device everything again, pair it with a ticket that
has no scope (`--all-apps` on the gateway). `Scope::none()` is nothing at all
(`--nothing`): the device stays paired, as what it is, and is refused
everything until it is given something, as when a person's last app is taken
back. A peers file says it with `@scope:none`, since a key with no rules may
use everything. The gateway's `pair phone` and `pair browser` take `--app`,
`--all-apps` or `--nothing`, and refuse a line with none of them: a device is
given every app only when someone says so.

**A device can be paired as a person's.** Issue its ticket with
`Pairing::issue_for` or `issue_with_key_for`, or on the gateway with
`--person NAME`: `pair browser --person ana --app pub` pairs a page that is
ana's. Every request the device makes then carries `{"person": "ana"}` in
its claims, and a back end behind the gateway reads it with
`caller.person()` and keeps what it keeps per person (a reader's place in a
book, a list of their own) under that name, the same for each of ana's
devices. Read a person only from the claims, never from a request's
arguments, and only behind the gateway or an authorizer of your own. A name
is 1 to 64 bytes of `a-z`, `0-9` and `-`; give it to one person and never
again to another, since back ends keep things under it. A device paired again
without a person stays whose it was. In a peers file the person is the word
`@NAME` on the key's line; no app's name starts with `@`.

**A device is paired with a role.** Issue its ticket with
`Pairing::issue_as` or `issue_with_key_as` and a `PairedAs::Device`, or on
the gateway with `--role ROLE`: `app`, the native app on a person's phone or
computer; `setup`, a home's setup page; `page`, an app's web page; or
`preview`, a preview page, the narrowest and what a device paired without a
role is. Every request then claims `{"role": ROLE}` beside its person, and a
back end reads it with `caller.role()`. What each role may use is the back
end's to say. A device's role never changes: a ticket for another role is
refused, and spent; unpair the device and pair it anew. What it may use can
change without its pairing again: `PeerSet::rescope` gives a device already
paired another scope and leaves what it is paired as (on the gateway,
`scope KEY --app ...`), and refuses a key that is not paired rather than
pair it.

**A device in a web page can be bound to the page's origin.** Pair it as a
`PairedAs::Device` with an `origin` (a `WebOrigin`, such as
`https://setup.example`), or on the gateway with `pair browser --origin
ORIGIN`. A relay that knows each connection's `Origin` header asks
`Pairing::relays(key, origin)`, which carries the ticket's temporary key and
the device only from a browser on that origin; a ticket opened on another
page pairs nothing that can reach the back end. A device bound to no origin
is carried only from a native client, which sends no `Origin`, except a
`page` or `preview` device, which may live in any page. An `app` device is
never bound to one, and a service's client is carried only natively. The
gateway refuses a setup page's ticket that names no origin. In a peers file
the origin is the word `@origin:ORIGIN`. The binding is the relay's rule and
holds web pages: a page reaches a node only through a relay, and its browser
writes the `Origin` header, which no script can change. It does not hold a
native client that has the device's key, or its ticket before it is redeemed:
that can write any `Origin` it likes to the relay, and a direct connection has
none to check. So keep both as you would keep any other secret; a key that the
browser keeps (step 2) is one no script can take.

**A service's own client is paired as the service.** A back end that calls
other back ends through the gateway pairs a client key with a ticket from
`PairedAs::Service(NAME)`, or the gateway's `pair service NAME`. Its
requests claim `{"service": NAME, "role": "service"}` and never a person, and
a back end reads it with `caller.service()`, which is `None` for any claims
that also name a person. So a back end served only to one service can tell
that service from every device. In a peers file a device's role is the word
`@role:ROLE`, and a service is `@service:NAME` alone.

One node is enough for a back end that also calls through its gateway. Pair it
twice: with the back end's ticket (`Node::pair_gateway`, the gateway's `pair
back-end`), so that it may serve, and with the service's (`Node::pair`), so
that it may call. Then dial the gateway with `Node::connect`, as a device
does:

```rust
let node = Node::builder()
    .secret_key(key)
    .behind_gateway(gateway.clone())
    .serve("facade", methods)
    .bind()
    .await?;
// Once each, on the first start:
node.pair_gateway(&back_end_ticket).await?;
node.pair(&service_ticket).await?;

let library = node.connect(gateway, "library").await?;
```

**A program that acts for a person is paired as an agent.** A program a
language model drives is not its person's device: what it was told to do may
come from text it read somewhere. Pair it with a ticket from
`PairedAs::Agent { name, acts_for }`, or the gateway's `pair agent NAME
--person WHO --app ...`, and name only the methods it is for. Its requests
claim `{"agent": NAME, "for": WHO, "role": "agent"}`, and a back end reads it
with `caller.agent()`. It claims no `person`, and nothing of what the
household says of WHO, such as that they are an owner, so a back end that
knows nothing of agents takes it for no one. Whom it acts for is said by its
pairing and never by a request's arguments. It is refused whenever WHO's
devices are: while the household is held, and once WHO was removed. It is
refused too while the household does not hold WHO. `PeerSet::person` and
`PairedAs::person` answer `None` for it. In a peers file it is the words
`@WHO @agent:NAME`, which a gateway from before agents refuses to read.

**A gateway can say who each person is in the home.** Attach a `Household`
to the `PeerSet` with `with_household` before cloning it into a `Pairing`,
and every request a person's device makes also claims `household` (whether
the person lives there), `minor` and `owner`, each `true` or `false`. What
the copy does not hold reads as the narrowest: not in the household, a
minor, not an owner. So a back end that grants something only to adults or
owners never grants it by a claim left out. Whatever sets the home up keeps
the household and gives the copy by number, `Household::set` with a `Given`
(on the gateway, `household set NUMBER WORD...` with words
`NAME=minor|adult|owner` and `NAME=removed`); a number older than the copy's
is refused, and so is a copy that no longer lists a name it once removed.
Until it first does, the copy is made by hand as devices are paired
(`--person NAME`, and `--adult` or `--owner`). A copy that setup gave is held
when the gateway starts again: every device is refused, and none is paired
for a person, until setup gives it again, while services' clients, which name
no person, are served at once, so setup itself is never shut out. A name once
removed is never given again: `Household::refuses` says so, and a `PeerSet`
with the household attached refuses to pair a device for it, even on a ticket
issued before the removal. It refuses that person's devices already paired as
well, from the moment the copy says so; setup still unpairs them.

**A ticket has a name.** `Ticket::id` is 32 hex digits hashed from the
token, so it pairs nothing; a home's setup keeps it in place of the ticket.
`Pairing::ticket(name)` says whether the ticket is still live, being
redeemed by a device that presented it, which key redeemed it (remembered
for a day, in memory), or that it is gone; a ticket being redeemed is never
gone before its pairing ends. And
`Pairing::withdraw(name)` withdraws one not yet redeemed. On the gateway,
`ticket NAME` and `withdraw NAME`.

**Pair first, then bind to the relay.** A relay that carries only paired keys
refuses a node that connects before its key is paired, and after pairing that
node's first call waits on its relay reconnect backoff. So a device that
reaches its back end only through a relay pairs with a node that binds to no
relay (pairing needs only its key to sign with; the short-lived node of the
temporary key does the relay work), then builds its node with the relays of
the address `pair` returned. In a web page `pairWebPage` and `startInWebPage`
keep to that order by themselves. Connecting first and pairing later is not
tested, and not advised.

**QR codes.** Any decoder works; the ticket's text uses only characters of the
QR alphanumeric mode, and reading it back ignores case and whitespace. Accept
only text that starts with `KURI-LINK:`. `examples/app` decodes on the device
with `flutter_zxing`, so the image never leaves the phone, and its
`AndroidManifest.xml` removes the microphone and storage permissions that the
camera plugins would otherwise add.

## Relays

A relay forwards packets between two nodes that cannot reach each other
directly: a phone on mobile data and a back end whose router forwards no
port, or two devices that are both away from home.
The packets are encrypted end to end: a relay sees which keys talk to each
other, when, and how much, never what they say.

Kuri Link uses no relay unless you name one:

- **None.** `LinkNode.start(relays: [])` and `Relays::None`: direct paths
  only, on the same network or to the addresses a peer's address lists.
- **Your own.** A list of URLs, `Relays::Custom(urls)` in Rust: relays you
  run, such as [`iroh-relay`](https://crates.io/crates/iroh-relay). On the
  back end, also add each one to the address in the ticket
  (`addr.with_relay(url)`): right after `bind`, iroh does not yet list a relay
  it has not finished connecting to.
- **Public.** In Rust only, `Relays::PublicDefault` selects the public relays
  that the iroh maintainers run. That is a third party; choose it explicitly
  or not at all.

A node uses only the relays it started with; a back end behind a gateway also
dials the gateway through the relays in the gateway's address, and a web page's
node (`startInWebPage`) reaches each back end through those in its address and
takes none of its own. To reach a back
end through the relays it names, start the node with them:
`ticketBackEnd(ticket:).relays` before pairing, the stored address's `relays`
after. To change relays, shut the node down and start it again from the same
key file; it is still the same device to every back end:

```dart
Future<LinkNode> restartWithRelays(
  LinkNode node,
  String dataDir,
  List<String> relays,
) async {
  final have = node.relays().toSet();
  if (have.length == relays.length && have.containsAll(relays)) return node;
  final started = await LinkNode.start(
    keyPath: '$dataDir/device.key',
    relays: relays,
  );
  await node.shutdown();
  return started;
}
```

The gateway can serve the home's relay itself: `--serve-relay ADDR` serves
one on ADDR as plain HTTP, which carries the gateway and the devices and back
ends paired with it, each only from where it lives, since it sees each
connection's `Origin` header (see binding a device to a web page's origin,
above). It carries a web page whose browser keeps its key too: the page
connects as another key, and shows the relay a statement that this one speaks
for the paired one. Put a TLS proxy in front of it, which a web page on
`https://` needs to reach it, and give the proxy's `https://` address with
`--relay`. The gateway says so at its start when ADDR is not a loopback address.
A relay of your own that knows the `Origin` header asks `Pairing::relays` the
same question, and `Statements::carried` about a key that is not paired itself
but comes with a token.

Or run `iroh-relay`. Next to a gateway, let the gateway decide whom it carries, so that a relay
meant for one home carries that home alone. Start the gateway with
`--relay-access 127.0.0.1:3341`, and give the relay:

```toml
[access.http]
url = "http://127.0.0.1:3341/"
```

The relay then carries the gateway, and the phones and back ends paired with
it, and no one else. Pairing or unpairing a device needs no change to the
relay's config. `iroh-relay` passes on neither a connection's `Origin` nor the
statement a web page shows, so the gateway answers for every key as a native
client's: neither a device bound to a web page's origin nor a page whose browser
keeps its key is ever carried this way. Pages need `--serve-relay`.

The relay sees only a key, never a ticket, so it does not carry a phone that
is not paired yet. A phone therefore pairs over the home network, where it
reaches the gateway without the relay; a pairing screen should say so.

## Network changes and lost connections

**Android needs a hint when the network changes.** Native code there cannot
watch the network, so without help a switch between WiFi and mobile data
stalls requests until the old path times out, which took 15 to 17 seconds
on a phone. If the connection hears nothing at all for 8 seconds of that, a
request waiting on it fails instead, as below. Watch the default network from
the activity and pass each change to Dart:

```kotlin
import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.os.Handler
import android.os.Looper
import io.flutter.embedding.android.FlutterActivity
import io.flutter.embedding.engine.FlutterEngine
import io.flutter.plugin.common.MethodChannel

class MainActivity : FlutterActivity() {
    override fun configureFlutterEngine(flutterEngine: FlutterEngine) {
        super.configureFlutterEngine(flutterEngine)
        val channel = MethodChannel(flutterEngine.dartExecutor.binaryMessenger, "my_app/network")
        val main = Handler(Looper.getMainLooper())
        val changed = { main.post { channel.invokeMethod("changed", null) } }
        val connectivity = getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
        connectivity.registerDefaultNetworkCallback(object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) { changed() }
            override fun onLost(network: Network) { changed() }
            override fun onLinkPropertiesChanged(network: Network, properties: LinkProperties) { changed() }
        })
    }
}
```

```dart
const MethodChannel('my_app/network')
    .setMethodCallHandler((_) => node.networkChanged());
```

The full version, which also unregisters the callback, is
`examples/app/android/app/src/main/kotlin/io/github/kuriyen/kuri_link_example/MainActivity.kt`.
On Linux iroh notices network changes by itself; calling `networkChanged()`
there does no harm.

**At home, the back end can be found by mDNS.** Off by default; turn it on
with `NodeBuilder::local_discovery(true)` on the back end and
`LinkNode.start(..., localDiscovery: true)` on the device. The back end then
announces its key and addresses on the local network, and the device looks
peers up there when it dials. So a device back on the home network finds the
back end even if its address there changed, and learns its new public address
from it. **What it exposes:** everyone on that network, guests and housemates
included, sees the back end's key and addresses, and the device's lookups;
only paired devices get any further. Say so where the user turns it on.

Without it, a device knows only the addresses the back end gave it: at
pairing, and pushed over `kuri-link.addr` while it was connected. When the
back end's address changes while the device is not connected, the device
reaches it again only through a relay, or by pairing again.

Android drops multicast packets before they reach an app that does not hold a
multicast lock, so take one while the app runs, with
`<uses-permission android:name="android.permission.CHANGE_WIFI_MULTICAST_STATE"/>`
in the manifest:

```kotlin
import android.net.wifi.WifiManager

val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
val multicast = wifi.createMulticastLock("my_app/mdns").apply {
    setReferenceCounted(false)
    acquire()
}
// multicast.release() in cleanUpFlutterEngine.
```

`MainActivity.kt` in `examples/app` does both, when the app asks for it. A
node that serves nothing never announces itself.

iOS lets an app send multicast only with the
`com.apple.developer.networking.multicast` entitlement, which Apple grants on
request. Without it, leave `localDiscovery` off on iOS, as `examples/app`
does.

**A back end only reachable at home is given up on in five seconds.** When
none of a back end's addresses can be reached from outside its own network
and it names no relay, a device elsewhere would wait 30 seconds for an answer
that cannot come. It gives up after five instead, and the `LinkError` says
that only a device on the back end's network can reach it.

**A lost connection is dialed again.** When a remote client's connection is
lost, the client dials again before its next request. A phone out of signal
loses its connection after QUIC's idle timeout, 30 seconds, or after 8
seconds if a request is waiting meanwhile, as below. Everything on the
connection ends with it: every raw stream opened on it, and every request
under way, which fails and is not sent again, since it may already have taken
effect; whether to retry it is the app's decision.

**A back end that crashed is noticed within seconds.** A back end that stops
cleanly closes its connections, and its clients dial again at once. One that
crashes or loses power says nothing, and once it is back on the same address
it does not know the old connections; QUIC's reset cannot tell the clients
either, since the new process makes it with a key of its own. So a request
that hears nothing at all from its back end for 8 seconds, not even an
acknowledgement, takes the connection for lost: it fails, and the next request
dials again. A back end that is only slow is not affected: while it works on
a reply, the two sides' keep-alives pass every five seconds.

Nor is a phone that changes networks, as from WiFi to mobile data: while iroh
looks for a path on the new network, the back end answers its tries on the
paths that work, and a request waits until one of them carries it, as before.
Only if no path at all answers for 8 seconds does the request fail, and the
next one dial again: say because the phone has had no working network for
that long, as when WiFi fades on the way out before the phone moves to mobile
data, or because the back end can be reached neither directly nor through a
relay from the new network. Such a request used to get its reply if the
network came back within the idle timeout. This is what noticing a crashed
back end within seconds costs.

A back end behind a gateway notices from the silence on its own connection,
within 5 to 6 seconds, that the gateway crashed and came back, and registers
again. Until it has, the gateway answers requests for its apps with the fault
`unavailable`. It sends a keep-alive every second and gives up on the
connection after 4 seconds of silence, which suits a back end on the
gateway's own network. Only the connection it serves on is given up that
soon: those the same node makes with `Node::connect`, to the gateway or to
any peer, last through 30 seconds of silence, as a device's do. A back end
that reaches its gateway through a relay, or over WiFi that drops out,
registers again whenever nothing passes for 3 to 4 seconds, with
`unavailable` meanwhile. It dials again a second after each such loss,
however short the registration held. While the gateway cannot be reached, the
waits between tries double, up to 30 seconds; when the back end's own network
changes, as when its WiFi comes back, it dials at once. A gateway whose own
network comes back is found at the next try.

`client.path()` reports the path requests use now, `LinkRoute.direct` or
`LinkRoute.relay`, with its round-trip time; it is `null` in process and while
there is no connection. The **Measure** button in `examples/app` logs it once
a second, which is a quick way to see how an app behaves on a real network.

## Not yet

- **A device away when the home's IP changes.** If the ISP gives the home a
  new public IP while a device is away from home and not connected, the device
  cannot reach the back end until it is back on the home network. Nothing
  inside the home can reach it elsewhere to tell it, and nothing outside the
  home knows.
- **No typed Dart clients.** Dart calls methods by name with CBOR bytes.
- **No Windows builds, and no iOS device has run the app**, as above.
