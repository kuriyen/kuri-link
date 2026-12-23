# Changelog

Versions are git tags (`vX.Y.Z`). From 0.3.3 on, `kuri-link` is also on
crates.io; `kuri-link-ffi`, the gateway and the Dart package are not
published, so an app with a Flutter front end depends on a tag.

## Compatibility

- **Wire format 1 is where the compatibility promise starts.** From 0.1.0 on,
  changes within version 1 only add: new optional keys, which older peers
  ignore, and new fault codes, which they read as `unknown`. So peers on
  different releases that speak version 1 keep working together, as a phone app
  and a home server updated on different days must. A change that cannot be
  made that way is a new wire version, with its own ALPN
  (`kuri-link/2/<app>`), which a version 1 peer refuses at the handshake
  instead of misreading.
- **The Rust and Dart APIs** follow Cargo's rules for 0.x: a patch release,
  which changes only the last number, does not break them, and a minor
  release, which changes the middle one, may.
- **Text forms** stay readable: a key is 64 hex digits, and a ticket is
  `KURI-LINK:` followed by base32. Peer files and tickets written by 0.1.0 still
  read in later releases.

## Unreleased

- **A gateway in a container can say where it is reached.** It sees only the
  address it has among the containers, and that leads nowhere from another
  machine. `--address ADDR:PORT`, once for each, names the machine's and the
  port it publishes; tickets carry it, and so does what paired devices and back
  ends are told. In Rust, `NodeBuilder::external_addr`.

## 0.9.0 — 2026-12-23

- **A back end's short timeout is its uplink's alone.** A node behind a
  gateway gave up every connection it made after 4 seconds of silence, also
  those to other peers, so a long transfer from a peer that paused broke off.
  Only the connection it registers on does now; the others wait 30 seconds,
  as any node's do. So a back end that also calls through its gateway needs
  one node, not a second one with the same key.
- **A stream can end with an error.** One that broke off used to read as a
  clean end, so half a file looked like a whole one. `Duplex::reset(code)`
  ends a stream with an error on the other side; `SendHalf::reset` and
  `RecvHalf::stop` end one direction of it. A read or a write that fails for
  it says so in `StreamError::of`, with the code. The same holds in process,
  to a peer, and through a gateway both ways, which passes codes on
  unchanged. `SendHalf::closed` waits until the other side reads no more, for
  a method that has nothing to write just then. `Duplex::pipe`, a stream in
  memory that ends the same ways, is public now. In Dart, `LinkStream.reset`
  gives a stream up, and `LinkError.streamCode` is the code one ended with.
- **A method that fails partway ends its stream with an error.** One served
  with `Methods::duplex` that returns an error, or panics, used to end its
  stream cleanly. The caller's reads now fail with `STREAM_FAILED`. A method
  that returned an error after it had sent everything must shut `send` down
  first, or return `Ok`. A `Service` of your own gets the same from
  `open_handler`. Peers from before this release see a failed read where they
  saw an end; see "How a stream ends" in the design document.
- **A device's open streams end when it is unpaired.** They went on until one
  side closed them, and only the next request was refused. The same holds when
  its person is removed from the household, or an application is taken from it
  (`PeerSet::rescope`, on the gateway `scope KEY`): both sides see
  `STREAM_DENIED`, within a tenth of a second at most, and the next request
  says why. When what the caller claims changes, as when a minor comes of age,
  its streams end with `STREAM_CLAIMS_CHANGED`, and the front end opens them
  again. A call under way has five seconds left to be answered. Whoever let
  the request in does this, so behind a gateway it takes only a new gateway.
- **An authorizer of your own can tell when to ask it again,** with
  `Authorizer::changes`. Without it, it is asked once for each request, as
  before; on a node with `pairing`, also when the paired devices change. The
  claims it gives should say who the caller is and not, say, when it asked,
  for a stream ends when they are others than at its start.
- **Calls go through beside many long streams.** A connection carried 100
  requests at once, streams and calls alike, and a back end has only one to its
  gateway: once the devices of a home had 100 streams open with it, every call
  waited. A node now counts streams apart from calls. It runs 100 at once on a
  device's connection, and 1000 on a back end's connection to its gateway, or
  as many as `NodeBuilder::max_streams` says; one more waits until another
  ends. Behind a gateway it takes only a new back end.
- **An application a peer does not serve no longer looks like a peer that is
  off.** Only the text of the error told the two apart. `Error::Connect` has
  the difference as a value, `failure`: `NotServed` when the peer answered and
  turned the application down, `Unreached` when it did not answer. In Dart,
  `LinkError.fault` is the new `FaultCode.notServed` for the first, and null
  for the second, as before. It means "none by that name, or none in this wire
  format", for a refused handshake does not say which. Nothing new is sent, so
  it takes only a new caller, and a peer of any release is read this way.
- **Breaking:** `Error::Connect` has a new field, `failure`, and its fields are
  now `non_exhaustive`, so a pattern for it ends in `..`. A request that had to
  connect again, and could not, fails with the new `CallError::Connect`, which
  holds that error; it was a `CallError::Wire`. In Dart, a `switch` on
  `FaultCode` needs a case for `notServed` or a default.
- **Breaking:** `Duplex`'s halves are `Box<dyn SendHalf>` and
  `Box<dyn RecvHalf>`, which read, write and pass for what they were. Code
  that makes a `Duplex` of a reader and a writer of its own type implements
  the two traits for them; tokio's halves have them, without a way to tell the
  other side of an error.
- **A web page's key can stay in its browser.** Until now a page kept the bytes
  of the key it paired with, and any code that got into the page could take them
  and be that device from then on, anywhere. Now the browser makes the key and
  gives it to no one. The page connects as a key made for the visit, which is
  held in memory and written nowhere, and shows a statement of at most ten
  minutes, signed by the browser, that it speaks for the paired one. It renews
  that while a connection is in use, and streams run on. The key it paired is
  the one everything is asked about: a page that is unpaired loses its open
  streams at once, and its next request is refused, as any device's is.
  - Dart: `pairWebPage`, `LinkNode.startInWebPage`, `webKeyId`, `forgetWebKey`.
  - Rust: `NodeBuilder::identity` takes any `Signer`; `WebKey` is the browser's,
    for `wasm32-unknown-unknown`; `NodeBuilder::statement_time`;
    `Error::Refused`, `PairError::Signing` and `PairError::NoTemporaryKey`.
  - Every node that serves takes such statements, with no setting: on a
    connection they are said by the reserved method `kuri-link.speak`. Nothing
    is admitted that was not before: each request is still asked about, with the
    paired key.
  - The relay a gateway serves itself (`--serve-relay`) carries such pages. An
    `iroh-relay` beside it (`--relay-access`) cannot. A relay of your own asks
    `Statements::carried`.
- **To move a page over,** update the gateway first, then pair the page anew
  with `pairWebPage`, delete the old key's bytes from its storage and unpair the
  old key. That one may have been copied, so it is not brought over. The home
  should put the new pairing in the old one's place, or its list of devices
  grows by one for each page: see "In a web page" in the integration guide. A
  page that goes on with `startWithKey` works as before.

## 0.8.0 — 2026-12-22

- **A program that acts for a person can be paired as an agent.**
  `PairedAs::Agent { name, acts_for }`, on the gateway `pair agent NAME
  --person WHO --app ...`. Its requests claim `{"agent": NAME, "for": WHO,
  "role": "agent"}`, read with `Caller::agent`; never a person, nor what the
  household says of WHO. It is refused whenever WHO's devices are, and while
  the household does not hold WHO. `PairedAs::person` and `PeerSet::person`
  answer `None` for it: it is not the person it acts for. A peers file that
  holds one is refused by an older gateway: unpair the agents before going
  back to it.
- **Breaking:** `PairedAs` has a new variant and is now `non_exhaustive`, so
  a `match` on it needs an arm for what comes later.
- **A held device can be given another scope.** After a start, a gateway
  whose household comes from setup holds every device until it is given the
  household again. `PeerSet::rescope`, on the gateway `scope KEY`, was
  refused until then, so setup could narrow a device only once it was being
  served. It now can before. Pairing is refused while held, as before, and
  so is a removed person's device.

## 0.7.0 — 2026-12-22

**Before upgrading a gateway:**

- **Going back needs a copy of the peers file.** Once 0.7.0 has written it,
  the file can hold `@role:`, `@service:`, `@origin:` and `@scope:` words,
  and 0.6.0 refuses to start on a file that has them. Copy the gateway's
  directory first.
- **Scripts that pair a device must say what it may use:** `pair phone` and
  `pair browser` are refused without `--app`, `--all-apps` or `--nothing`.

- **A device is paired with a role, and a service's client as the service.**
  `Pairing::issue_as` and `issue_with_key_as` take a `PairedAs`: a device
  with a `Role` (`app`, `setup`, `page`, `preview`) and perhaps a person, or
  `PairedAs::Service(NAME)`. Every request then claims its role,
  `{"person": NAME, "role": ROLE}`, or `{"service": NAME, "role": "service"}`
  with no person; back ends read them with `Caller::role` and
  `Caller::service`. What a key is paired as never changes: `PeerSet::insert_as`
  refuses another role or another service, and the ticket is spent. On the
  gateway, `pair phone` and `pair browser` take `--role`, `preview` when it is
  left out, and `pair service NAME` pairs a service's client.
- **Breaking:** a device paired for no one now claims `{"role": "preview"}`,
  not nothing, and one paired before roles is a `preview` device. The peers
  file gains `@role:ROLE` and `@service:NAME`; a node from before this
  release refuses a file that has them rather than read them as persons.
- **A gateway can say who each person is in the home.** A `Household` is a
  gateway's copy of its home's household: each person a minor, an adult or
  an owner, and the names removed since. Attached to a `PeerSet` with
  `with_household`, it puts `household`, `minor` and `owner` in the claims
  of every request a person's device makes; what the copy does not hold
  reads as the narrowest (not in the household, a minor, not an owner).
  Whatever sets the home up brings the copy up to date by number
  (`Household::set`, the gateway's `household set NUMBER WORD...`); until
  it first does, the copy is made by hand as devices are paired, with
  `--person NAME` and `--adult` or `--owner`. A copy setup gave is held when
  the gateway starts again: no device is served, and none is paired for a
  person, until setup has given it again, while services' clients are served
  at once. A removed name is never given again, nor dropped from a later
  copy, and a ticket issued for it before the removal pairs no one. A
  removed person's devices are refused at once, before setup has unpaired
  them (`Household::removed`).
- **A device in a web page can be bound to the page's origin.**
  `PairedAs::Device` gains `origin`, a `WebOrigin` (`PairedAs::device` makes
  one bound to none). `PeerSet::relays` and `Pairing::relays` say whether a
  relay may carry a key on a connection with a given `Origin` header, or
  none: a bound device and its ticket's temporary key only from that origin;
  an unbound one only natively, except `page` and `preview`; a service's
  client only natively. An `app` is never bound. The origin never changes,
  and the peers file keeps it as `@origin:ORIGIN`. On the gateway,
  `pair browser --origin ORIGIN` binds the device, and a setup page's ticket
  must. Since `iroh-relay` does not pass the origin on, `--relay-access`
  never carries a bound device.
- **A ticket has a name.** `Ticket::id` hashes the token into 32 hex
  digits that pair nothing. `Pairing::ticket` says by that name whether a
  ticket is live, being redeemed, which key redeemed it (remembered for a
  day, in memory), or that it is gone, and `Pairing::withdraw` withdraws it. On the gateway,
  `ticket NAME` and `withdraw NAME`, and `pair` prints the name beside the
  ticket.
- **A paired device's scope can change in place.** `PeerSet::rescope`
  gives a device already paired another scope, keeps what it is paired as,
  and refuses a key not paired rather than pair it. On the gateway,
  `scope KEY (--app ... | --all-apps)`.
- **A scope can be nothing.** `Scope::none`, on the gateway `--nothing`,
  keeps a device paired as what it is and refuses it every app, until
  `rescope` gives it one: what a home's setup gives a device whose person
  has no app left. In a peers file it is the word `@scope:none`; a key with
  no rules may still use everything.
- **The gateway can serve the home's relay itself.** `--serve-relay ADDR`
  serves one on ADDR, as plain HTTP for a TLS proxy to front, carrying
  what `--relay-access` would, each key only from where it lives.
- **Breaking, gateway program:** `pair phone` and `pair browser` name what
  the device may use, with `--app APP[/METHOD]` or with `--all-apps` for
  every app behind the gateway. Leaving both out, which used to grant every
  app, is refused, so no device is given more than it needs by default.
  Devices already paired keep their scope; `status` still shows those that
  may use all apps.

## 0.6.0 — 2026-12-15

- **A paired device can belong to a person.** `Person` is a name in the
  home (1 to 64 bytes of `a-z`, `0-9`, `-`). `PeerSet::insert_for` and
  `person`, and `Pairing::issue_for` and `issue_with_key_for`, keep a
  device as someone's; re-pairing without a person keeps whose it was.
  The authorizer then puts `{"person": NAME}` in the claims of each of its
  requests, and `Caller::person` reads it, so a back end behind a gateway
  learns whose device is calling from the gateway alone. The gateway
  program takes `--person NAME` with `pair phone|browser` and shows each
  phone's person in `status`.
- **Peers files mark a person with `@NAME`**, anywhere after the key on its
  line, written last; a line with two is refused. 0.5.0 reads such a line
  as one more app rule, which narrows a key paired for everything and adds
  one rule to a key with rules: a node that goes back a version admits no
  more than before, unless a back end there registered an app named
  `@NAME`.
- **No application name or scope rule may start with `@`**: a gateway
  refuses to register one, and `Scope::only` refuses the rule.

## 0.5.0 — 2026-12-06

- **A paired device can be limited to some apps or methods.** A `Scope` is
  everything, or a list of rules, each `app` or `app/method`. `PeerSet`
  keeps one per peer (`insert_scoped`, `scope`, `allows`, `entries`) and,
  as an authorizer, refuses a request outside it. `Pairing::issue_scoped`
  and `issue_with_key_scoped` issue tickets whose device gets that scope;
  the scope stays on the issuing side and is not in the ticket. A device
  that redeems another ticket gets that ticket's scope in place of its own,
  never a merge; a ticket with no scope gives everything back. The pairing
  door is not governed by a scope, nor are Kuri Link's reserved methods
  (such as following the back end's address) of an app the scope names.
  An app's or method's name holding `/` or whitespace cannot be named.
- **Gateway:** `pair phone|browser --app APP[/METHOD]...` issues such a
  ticket, and `status` shows what each phone may use.
- **Peer files:** a line is a key, optionally followed by its scope's
  rules. A key alone, as every earlier release wrote it, is everything, so
  existing files read as before. A file with scopes is refused by an
  earlier release when it opens it, rather than read as admitting more: to
  go back to one, remove the rules first.

## 0.4.1 — 2026-12-05

### `kuri-link`

- **On Fuchsia, relays work before the system has set its clock.** Fuchsia
  keeps its UTC clock stopped until it learns the time from the network, which
  on a board with no battery for its real-time clock takes up to a day after
  boot. Until then every relay's certificate looked issued in the future, and
  iroh reached no relay. While the system says its clock has not started, the
  certificate chains of the node's relays (its own, and those in its
  gateway's address) are now checked as of when their certificates were
  issued: the chain to a trusted root, the signatures and the name are checked
  as always, but not the date, so a certificate issued after the clock's
  reading is accepted even if it has expired since or is not valid yet. Other
  services iroh reaches over TLS still wait for the clock. Once it starts, new
  handshakes are checked against it; a session resumed from before is not
  checked again. Other platforms are unchanged.
- **On Fuchsia, a node publishes only the addresses it can be dialed at.**
  Fuchsia's netstack sends a UDP reply from the source address its routes
  choose, not from the address the request came to, so a QUIC handshake begun
  on any other address of the same family never completes. A device has such
  addresses when two interfaces share a network, as Ethernet and WiFi on one
  router do, and when an interface has a temporary IPv6 address beside its
  stable one. A node bound to every interface now leaves them out of
  `Node::addr`, and so of tickets, of the address updates a back end sends its
  clients, of the public address `Node::reach` finds, and of what mDNS
  announces: an address of the device's own is kept only if the netstack would
  send from it to that address's own network. Relay addresses, addresses that
  are not the device's own, such as a public address the router forwards, and
  the address of a node bound to one are unchanged, as are other platforms.
  iroh still offers all of a node's addresses to the peers it is connected to,
  as candidates for NAT traversal; a peer that tries one of the others finds
  no path there.

### Examples

- `kuri-link-echo-server` builds and runs on Fuchsia, which has no signals:
  there it serves until component manager stops it, and tokio's signal
  support, which fails to start there, is left out.

## 0.4.0 — 2026-12-01

### `kuri-link`

- **Pairing through a relay, for a device that has no other way in, such as
  a web page.** `Pairing::issue_with_key` issues a ticket with a temporary
  key (`tkey`), good for an hour at most. The device connects as that key,
  which `Pairing::carries` tells a relay to carry while the ticket is live,
  and calls the new method `pair-key` to pair its own long-term key, proven
  by an Ed25519 signature over the issuer, the temporary key, the token and
  the key. The temporary key is admitted to `pair-key` alone, once, and is
  never paired; `pair` refuses it. `Node::pair` redeems such a ticket by
  itself. Ticket text stays version 1: readers before it ignore `tkey` and
  redeem the ticket the ordinary way.
- `NodeKey::sign` and `PeerId::verify`.
- **Breaking, hence 0.4.0:** `Ticket` has a new public field, `key`, and is
  `#[non_exhaustive]`, so later fields will not break code again. Code
  outside the crate gets a ticket from `Pairing::issue`,
  `Pairing::issue_with_key` or parsing its text, and can no longer build one
  with a struct literal; it can still read and set its fields.
- **Builds for a web page (`wasm32-unknown-unknown`).** A page cannot send
  UDP, so there it reaches its peers through a relay only, and leaves out
  port mapping, mDNS and network watching; spawning and timers go through
  `n0-future`. A page pairs first, with a node bound to no relay, then binds
  its node to the relays of the address `pair` returned. Native targets keep
  iroh's default features and behave as before.

### `kuri-link-ffi` and the Dart package

- **Flutter web.** The bindings build for `wasm32-unknown-unknown` on the
  stable toolchain (tokio's threaded runtime is now native-only), and
  `loadWebLibrary` loads that build in a page without evaluating text as
  code. `LinkNode.startWithKey` starts a node with a 32-byte key the caller
  keeps, and `newKey` makes one, for a platform with no file of its own to
  keep it in. Native apps are unchanged.

### `kuri-link-gateway`

- `pair browser` issues a ticket with a temporary key, and the relay access
  check (`--relay-access`) carries that key while the ticket is live. `pair
  phone` is unchanged: a phone still pairs where it reaches the gateway
  without the relay. A paired browser is listed among the phones.

### Examples

- `examples/web`: a Flutter web app that pairs by a browser ticket read from
  after the `#`, then calls and streams through a relay, with a harness that
  runs it end to end in headless Chrome on loopback under a strict
  Content-Security-Policy and fails on any page error.

## 0.3.3 — 2026-11-14

- **`kuri-link` is published to crates.io.** `kuri-link-ffi`, the gateway and
  the Dart package are not: an app with a Flutter front end still takes all of
  them from this tag.

### `kuri-link`

- **Fixed: the first request after an app came back from the background
  waited 8 seconds, then failed.** While the system had the app suspended,
  its connection went quiet, and the back end gave it up after QUIC's
  30-second idle timeout. On waking, the datagrams that had waited in the
  app's socket looked like signs of life, so the request went out on the dead
  connection and failed only after 8 seconds of silence. Now a client looks
  at its connection every 5 seconds, and before a request dials again if the
  connection has heard nothing from its peer for 15 seconds, by the wall
  clock as well as the monotonic one, which stops while some devices sleep.
  On an iPhone back from 5 minutes in the background, the first request took
  9.0 seconds and failed; now it is answered in 31 ms over a new direct
  connection, as it is after 30 seconds away.
- **Fixed: a back end whose WiFi came back took up to 30 seconds more to
  register.** While its network was down, each try to reach the gateway
  failed and doubled the wait before the next, up to 30 seconds, and the
  wait ran on after the network came back. Now a change in the back end's
  own addresses, as when WiFi comes back, dials the gateway at once and
  starts the waits over. After outages of 45 and 90 seconds it registered
  again 0.4 to 1.4 seconds after its address came back, where it took 7 to 8
  and 30 seconds.
- `Node::closed()` finishes once the node's endpoint has closed: after
  `Node::shutdown`, or on its own when iroh gave up on the network under it.
  iroh does that for good when the one address a node is bound to goes away
  and there is no relay to fall back on, and the node stays unreachable after
  the address comes back. Only a node that serves notices by itself.

### `kuri-link-gateway`

- **Changed: the gateway exits with an error when its endpoint closes by
  itself.** Bound with `--bind` to one address and given no `--relay`, a
  gateway whose address went away, as when WiFi drops and the address lapses,
  stayed unreachable after the address came back and ran on without a word.
  Now it says why and exits, so that whatever runs it starts it again.

### Examples

- `kuri-link-echo-server` exits with an error, too, when its endpoint closes
  by itself.
- The example app's integration test waits 60 seconds for pairing on iOS,
  where the first pairing waits on the local network prompt, and a wait that
  times out says what the app shows instead, such as a pairing error.

### Documentation

- `--bind` with a specific address, for the gateway and the echo server, and
  `NodeBuilder::bind_addr` say to give a relay too, or to bind every address;
  `0.0.0.0` and loopback addresses need none. The gateway's says to run it
  under a supervisor that starts it again a few seconds later, without
  giving up, since a gateway started while its address is still gone exits
  at once: with systemd, `Restart=on-failure` and `RestartSec=5s`.
- The example app's README covers an iPhone: the local network prompt, a free
  personal team's 7 days and the device's trust in it, signing outside the
  desktop session, `--no-uninstall` for the test, and copying the Measure log
  out with `devicectl`.

## 0.3.2 — 2026-10-25

Upgrade to recover sooner when a connection goes quiet: a request to a back
end that crashed fails after 8 seconds rather than 30, and a back end behind a
gateway registers again within seconds of the gateway crashing or the path to
it dropping out, where it took 15 seconds or more. This was tested on a phone,
at home and over mobile data, and with a back end at home behind its gateway.

One thing to check before upgrading: a request now fails when nothing at all
is heard for 8 seconds while it waits, so a caller that counted on a reply
after a longer outage should try again. The Rust and Dart APIs, wire format 1
and the text forms are as in 0.3.1. The example app now runs on macOS and on
the iOS simulator as well.

### `kuri-link`

- **Changed: connecting to a peer that does not serve the app says so.** The
  error reads `it answered, but does not serve that app in wire format 1`,
  where it gave TLS's `error 120: peer doesn't support any known protocol`.
  Nor does it add any more that only a device on the peer's network can reach
  it: the peer answered.
- **Fixed: a request to a back end that crashed waited about 30 seconds.** A
  back end that crashes or loses power closes nothing, and back on the same
  address it does not know the old connection, so a client's next request
  waited out QUIC's idle timeout before failing. Now a request that hears
  nothing at all from its back end for 8 seconds, not even an acknowledgement,
  fails, and the next request dials again. A slow reply still arrives: the
  keep-alives on the way show the back end is there. So does the reply to a
  request made while the device changes networks, which waits for a path on
  the new network as before: the back end answers iroh's tries of the paths
  there. The cost: a request also fails if no path at all answers for 8
  seconds while it waits, as when WiFi fades on the way out before the phone
  moves to mobile data, where it used to get its reply if the network came
  back within the idle timeout. The connection closes with it, and every
  stream open on it ends too.
- **Fixed: after its gateway crashed, a back end took about 15 seconds to
  register again.** A gateway started in place of one that crashed does not
  know the old connections, so a back end behind it found out only when its
  connection timed out, and until then the gateway answered every request for
  its apps `unavailable`. A back end now sends its gateway a keep-alive every
  second, not every 5, and takes the connection for lost after 4 seconds of
  silence, not 10, so it registers again 5 to 6 seconds after a crash. The
  timeout is the gateway's too: it takes a back end that stops without a word
  for gone after 4 seconds of silence, where it took 10. Both suit a back end
  on the gateway's own network; one that reaches it through a relay, or over
  WiFi that drops out, registers again whenever nothing passes for 3 to 4
  seconds.
- **Fixed: a back end whose connection to its gateway kept going silent
  waited ever longer to register again.** A registration that held less than
  30 seconds counts as a failure, which doubles the wait before the next try,
  up to 30 seconds, so that two back ends sharing a key take the registration
  from each other ever more slowly. It counted a registration whose
  connection went silent too, as on a path through a relay or over WiFi that
  drops out, or when the gateway crashed. Now the back end dials again a
  second after such a loss, however short the registration held. Two back
  ends sharing a key still slow down: the gateway closes the connection of
  the one it took the registration from.

### Dart package

- The tests run on macOS too, against the `.dylib` Cargo builds there.

### Examples

- The example app runs on macOS and on the iOS simulator, and builds for iOS
  devices. A build phase in each Xcode project runs
  `darwin/build_library.sh`, which builds the library with Cargo for the
  architectures Xcode builds, puts it in the app's Frameworks, as a framework
  on iOS, and signs it. The macOS app is sandboxed, with the entitlements to
  dial and to be reached. On iOS the app does not look its back end up by
  mDNS, which needs an entitlement Apple grants on request.
- `Cargo.lock` keeps libc at 0.2.189: netdev, which iroh uses to list network
  interfaces, does not build for iOS against later versions. An app built for
  iOS needs the same pin until a release of netdev builds.

### Documentation

- `docs/integration.md` covers macOS and iOS: building, placing and signing
  the library, the entitlements and the local network permission, and the
  libc pin.

## 0.3.1 — 2026-10-24

Upgrade if a home runs its own relay next to the gateway: the gateway can now
tell the relay whom to carry, so pairing a phone at home is all it takes for
the relay to carry it outside. This was tested on a phone, at home and over
mobile data, through a relay that asked the gateway.

Nothing to check before upgrading. Only the gateway program changes; the Rust
and Dart APIs, wire format 1 and the text forms are as in 0.3.0.

### `kuri-link-gateway`

- `--relay-access ADDR` lets an `iroh-relay` on the same machine ask the
  gateway whom to carry (its `access.http.url`): the gateway, and the phones
  and back ends paired with it, and no one else. Pairing a phone is then all
  it takes for the relay to carry it away from home, and unpairing it stops
  the relay carrying it from its next connection, with no list of keys to
  keep in the relay's config. ADDR must be a loopback address. The relay
  sees a key, never a ticket, so a phone pairs over the home network.
- Fixed: when accepting a connection fails, on the control socket or for the
  relay's check, the gateway waits a second before it tries again, instead
  of trying at once and logging a warning each time round.

## 0.3.0 — 2026-10-23

Upgrade if a home runs more than one back end: one gateway now pairs the
phones once and forwards each request to the back end that serves its app, so
a phone reaches every back end at home through one key. A back end behind the
gateway dials out to it and needs no port, mapping or relay of its own. This
was tested on a phone, at home and over mobile data, with the gateway reached
through a relay.

Two changes can break an app on 0.2.x, so check both before upgrading:

- `FaultCode` has a new code, `Unavailable`, and in Rust it is
  `#[non_exhaustive]`. A Rust `match` on it needs a wildcard arm, and a Dart
  `switch` on it needs a case for `FaultCode.unavailable` or a default.
- In Rust, the error enums `Error`, `CallError`, `PairError` and `WireError`
  are `#[non_exhaustive]` too, so a `match` on one needs a wildcard arm; and
  so is `AuthRequest`, which code outside Kuri Link can no longer build from
  its fields, as a test of an authorizer might have. Dart is not affected.

Peers still speak wire format 1, so peers from earlier releases keep working
with 0.3.0; they read `Unavailable` as `unknown`. A phone app built before
this release reached the back ends through the gateway unchanged.

### `kuri-link`

- **Changed: `FaultCode` is `#[non_exhaustive]`, and has a new code,
  `Unavailable`.** A `match` on it needs a wildcard arm. A peer from before
  this release reads the new code as `unknown`.
- **Changed: the error enums `Error`, `CallError`, `PairError` and
  `WireError` are `#[non_exhaustive]`, and so is `AuthRequest`.** A `match` on
  one of the enums needs a wildcard arm. Outside Kuri Link, an `AuthRequest`
  can no longer be built from its fields, or taken apart without `..`; an
  authorizer reads its fields as before. Later releases can then add errors
  and fields without breaking anyone.
- One gateway for a home: a node built with `NodeBuilder::gateway` pairs the
  phones once, and forwards each request to the back end that registered its
  application there, so a phone reaches every back end at home through one
  key. A back end built with `NodeBuilder::behind_gateway` dials out to the
  gateway, registers its applications, and listens for nothing; it pairs with
  the gateway once, with `Node::pair_gateway` and a ticket from
  `Gateway::pairing`. `Node::registration` says whether the gateway forwards
  to it, and `Node::gateway_addr` follows the gateway's address.
- At the gateway, an application's name belongs to the first back end that
  registered it, until that back end is unpaired; `Gateway::open` keeps the
  owners in a file. Unpairing a back end releases its names, at once or, if
  the gateway is down, when it next starts: the gateway stops accepting them,
  as it does a name no back end registered. A front end is authorized at the
  gateway, and the back end sees it as the caller. While no back end serves an
  application, the gateway answers its requests with
  `FaultCode::Unavailable`. A back end that stops without closing its
  connection is taken for gone after 10 seconds of silence, and one that
  registers again replaces its old connection at once.
  A back end dials the gateway through the relays in the gateway's address
  even with `Relays::None`, so a gateway that moved is found by its key.
- `PeerAddr` has a text form (`Display` and `FromStr`) for keeping an address
  in a file: the key, then each direct address and relay, separated by
  spaces.

### `kuri-link-gateway`

- A new program: a home's gateway on its own. It keeps its key, its port, the
  paired phones and back ends, and who serves each app in one directory.
  `kuri-link-gateway pair phone` and `pair back-end` print a one-time ticket,
  as a QR code on a terminal; `status` lists the apps, phones and back ends,
  and `unpair` removes one. The commands reach the running gateway through a
  socket only its user can open; it refuses a directory that other users can
  open. It listens on every interface unless `--bind` names one address.

### Dart package

- `FaultCode.unavailable`: a gateway answered, and no back end serves the app
  there now.

### Examples

- `kuri-link-echo-server --gateway FILE` serves through a gateway instead of
  listening, and issues no ticket. Given `--gateway-ticket` too, it pairs with
  the gateway first; it keeps the gateway's address in FILE.

## 0.2.0 — 2026-10-22

Upgrade if your app reaches a back end from outside its home: a back end can
now keep its public address across restarts, and tells its front ends that
address and each change of it, so a phone away from home keeps finding it.
Both were tested on a phone, over mobile data and at home.

Two changes in behavior can break an app on 0.1.x, so check both before
upgrading from it:

- No node asks the router for a port mapping unless told to. An app that
  relied on iroh's mapping for direct paths from outside turns it on with
  `NodeBuilder::port_mapping(true)`, or uses a relay.
- Method names starting with `kuri-link.` are reserved. `NodeBuilder::bind`
  refuses a service that lists one, and a request for one no longer reaches
  the service.

Peers still speak wire format 1, so 0.1.x and 0.2.0 peers keep working
together.

### `kuri-link`

- **Changed: no node asks the router for a port mapping unless told to.**
  Through 0.1.2, iroh asked the home router by itself, on every node, to
  forward the node's port from outside. Now no node sends the router a
  NAT-PMP, UPnP or PCP request until `NodeBuilder::port_mapping(true)` turns it
  on, because a forwarded port is an inbound port into the home. A node that
  relied on iroh's mapping for direct paths from outside turns it on, or uses a
  relay.
- Turned on, a back end asks the home router itself to forward its port, by
  NAT-PMP or else UPnP, and asks for the outside port to equal its own. iroh's
  mapping, which it replaces on a node that serves an application, let the
  router choose a new outside port at every start, so each restart changed the
  back end's public address. The mapping is renewed every two minutes, which
  also picks up a new public IP from the ISP; `Node::shutdown` releases it. A
  router that grants only permanent mappings, which would outlive the node, is
  not used.
- `NodeBuilder::port(port)` binds the node's sockets, both address families,
  on a port of your choice. A back end that keeps its port keeps its public
  address across restarts.
- `Node::reach(timeout)` says whether devices outside the node's network can
  reach it: `Reach::Public(addr)`, `Reach::BehindNat(addr)` (carrier-grade
  NAT, or a second router) or `Reach::Unmapped(reason)`. `Reach` is
  `#[non_exhaustive]`.
- A back end tells its front ends its address, and each change of it, over a
  reserved method, `ADDR_METHOD` (`kuri-link.addr`), which every application
  it serves answers without its service seeing it. A remote `Client` asks once
  it makes its first request, and dials what it learns from then on.
  `Client::peer_addr()` is the address as the client knows it, and
  `Client::peer_addr_updates()` follows its changes, so an app can keep it. A
  back end from before this release refuses the method, and nothing changes.
- **Changed: method names starting with `RESERVED_PREFIX` (`kuri-link.`) are
  kept for Kuri Link.** A request for one never reaches an application's
  `Service`, and `NodeBuilder::bind` refuses a service that lists one among its
  `Service::method_names()`, a new method whose default lists none; `Methods`
  lists its own.
- With `NodeBuilder::local_discovery(true)`, nodes announce and look each
  other up on the local network by mDNS, so a device at home finds its back
  end even after the back end's address there changed. Only a node that
  serves an application announces itself, and everyone on that network then
  sees its key and addresses. Off by default: off, a node sends no mDNS
  packet.
- Connecting to a back end whose every address is on its own network, with
  no relay, gives up after five seconds instead of thirty, and the error says
  that only a device on that network can reach it.

### Dart package

- `LinkClient.backEnd()` and `LinkClient.backEndUpdates()`: the back end's
  address as the client knows it, and its changes, to store in place of the
  one kept from pairing.
- `LinkNode.start(..., localDiscovery: true)` looks back ends up on the local
  network by mDNS. Off when not given.

### Examples

- `kuri-link-echo-server` announces itself on the local network by mDNS, and
  the example app looks it up there; both say that everyone on that network
  can see them. On Android the app takes a multicast lock for it.
- `kuri-link-echo-server --port-mapping` asks the router to forward its port,
  and waits up to five seconds for the answer before it issues its ticket, so
  the ticket carries the public address. Either way, the server says whether
  devices outside can reach it. `--port` keeps the port across restarts.
- Without `--bind`, the server listens on both address families, so its
  ticket lists its IPv6 addresses too.
- The app stores the back end's address whenever the back end reports a
  change, and closes a client it no longer uses. On Android it holds a
  multicast lock, so that it hears the back end announce itself at home.

## 0.1.2 — 2026-10-20

Upgrade if your app talks to a back end on another device: a client whose
connection is lost now dials again by itself, and an Android app can tell its
node that the network changed. Both were tested on a phone, over WiFi, mobile
data and the switch between them. The rest only adds to the API.

### `kuri-link`

- Fixed: once a remote `Client` loses its connection, as a phone out of signal
  for longer than QUIC's idle timeout does, it dials again before its next
  request. Before, every later request failed until the app connected anew. A
  request under way when the connection is lost still fails and is not sent
  again. `Client::path()` is `None` for a lost connection.
- `Node::network_change()` tells a node that the device's network may have
  changed, so that it looks for paths over the new one at once. Android does
  not let native code see network changes, so there an app calls it from the
  platform's network callback; without it, a switch between WiFi and mobile
  data stalled requests for 15 seconds or more.

### Dart package

- A `LinkClient` dials again once its connection is lost, as `Client` does,
  and its `path()` is `null` meanwhile.
- `LinkNode.networkChanged()`, the same as `Node::network_change()`.

### Examples

- On Android, the app watches the default network in `MainActivity` and calls
  `networkChanged()` when it changes.

### Documentation

- `docs/integration.md`, a step-by-step guide to using Kuri Link in an app.

## 0.1.1 — 2026-10-17

Upgrade if you set `NodeBuilder::bind_addr` to keep a node off some
interfaces: in 0.1.0 a node bound to `127.0.0.1` also listened on `[::]`, so
it was reachable on every IPv6 interface. The rest of this release only adds
to the API.

### `kuri-link`

- `Client::path()` reports the path a remote client's requests use now,
  `Route::Direct(addr)` or `Route::Relay(url)`, with its round-trip time.
  `Route` and `PathInfo` are `#[non_exhaustive]`, so later 0.1.x releases can
  add kinds of path and fields without breaking code that matches on them.
- Fixed: `NodeBuilder::bind_addr` binds only the socket it names. Before, iroh
  still bound the unspecified address of the other family, so a node bound to
  `127.0.0.1` also listened on `[::]`.

### Examples

- `examples/desktop` is now `examples/app`, and runs on Android as well as
  Linux. Its Gradle build runs Cargo through cargo-ndk for arm64-v8a and
  x86_64, as its CMake build does on Linux.
- Pairing by QR code: `kuri-link-echo-server` draws its ticket as a QR code
  on a terminal, and the app on a phone scans it, decoding on the device with
  zxing-cpp and sending nothing to a third party.
- `kuri-link-echo-server --relay URL` keeps the server reachable through a
  relay you run, such as `iroh-relay`, and names it in the ticket, so a front
  end on another network can reach the server when no direct path exists.
- The app starts its node with the relays its back end names: from the ticket
  when it pairs, from the stored address on later launches.
- With a remote back end, the app's **Measure** button makes one call a second
  and logs each one's round-trip time and path as CSV, for testing on real
  networks.

### Dart package

- `ticketBackEnd(ticket)` reads the back end a ticket names without redeeming
  it, so an app can start its node with the back end's relays before pairing.
- `LinkNode.relays()` lists the relays a node started with, and
  `LinkNode.shutdown()` closes it.
- `LinkClient.path()` reports the path a remote client's requests use now,
  `LinkRoute.direct(addr)` or `LinkRoute.relay(url)`, with its round-trip time.

## 0.1.0 — 2026-10-16

The first tagged release.

### `kuri-link`

- `Node` and `NodeBuilder`: an iroh endpoint that serves apps by name. The key
  comes from a file (`load_or_create_key`). Relays are off unless named
  (`Relays`). Every request passes an `Authorizer`: by default `DenyAll`, or,
  with pairing, the devices paired so far. Optional `Waker` and frame limit.
- `Client`: `call`, `call_typed` and `open`, alike for a back end on another
  device and one in this process: `Client::in_process` for a service in hand,
  or `Client::local` for one registered with `register_local`.
- `Methods`: `unary`, `typed` and `duplex` methods.
- Pairing: `Pairing` issues one-time, short-lived `Ticket`s as text for a QR
  code, `Node::pair` redeems one, and `PeerSet` is the paired set: shared,
  mutable, and optionally kept in a file across restarts.
- Its own key and address types: `PeerId`, `PeerAddr`, `NodeKey`, `RelayUrl`.
  No iroh type is in the public API.
- Wire format 1: ALPN `kuri-link/1/<app>`, one request per QUIC stream, CBOR
  frames. See `docs/design.md`.

### `kuri-link-ffi`

- The plain-typed surface for front ends in other languages: `LinkNode`,
  `LinkClient`, `LinkStream`, `Backend`, `PeerAddr`, and `LinkError` with a
  `FaultCode`.

### Dart (`dart/`)

- The package `kuri_link`, generated from `kuri-link-ffi` by
  flutter_rust_bridge 2.13.0. An app ships one native library that holds both
  the bindings and its local back ends; `dart/README.md` explains why.

### Examples

- `examples/echo`: a back end that links into an app, or runs as
  `kuri-link-echo-server` and prints a pairing ticket.
- `examples/desktop`: a Flutter app for Linux on that back end, in-process or
  remote, with the same code either way.
