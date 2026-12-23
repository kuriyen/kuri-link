# Kuri Link design

## Layers

```
front end (Dart or Rust)                    back end (Rust)
        │ Client::call / open                     │ Service (e.g. Methods)
        ▼                                          ▲
   ┌──────────── Kuri Link: one request per stream ────────────┐
   │  in-process: direct call + in-memory pipe                  │
   │  peer:       QUIC bidirectional stream over iroh           │
   └────────────────────────────────────────────────────────────┘
        iroh: dial by key · TLS 1.3 raw public keys · hole punching · relays
```

## Back end location is configuration

A `Client` wraps one of two transports:

| Location | How | Authorization | Typical use |
|---|---|---|---|
| In-process | the app's Rust code calls `register_local(app, service)`; the front end uses `Client::local(app)` | none — the process is the trust boundary | offline mode; a desktop app with its back end linked in |
| Peer | `Node::connect(addr, app)` over iroh | the server's `Authorizer`, per request | a phone reaching a back end at home; two processes on one host (loopback) |

Both satisfy the same contract, enforced by one test suite run against each:
identical results, identical `Fault` codes, `open` streams that end alike,
cleanly or with an error. Two processes on the same host use the peer path over
loopback rather than a local socket, so the key check still applies across a
process or sandbox boundary.

## Wire format (version 1)

- **ALPN** `kuri-link/1/<app>` — one per application and wire version. A peer that
  does not serve the app, or speaks another version, refuses at the handshake,
  with TLS's own alert for it, `no_application_protocol`. The caller reads that
  as *not served* (`ConnectFailure::NotServed`, in Dart the fault `notServed`),
  which is not the silence of a peer that is off. The alert does not say which
  of the two it was: the name is turned down whole. So *not served* has a code
  of its own, on the caller's side only, and is neither `unavailable`, which
  waiting may mend, nor `unsupported_version`. It is also sent before the peer
  has proven its key, so it is a hint for a person, and no ground for a program
  to forget the peer.
- **One request per QUIC bidirectional stream.** No head-of-line blocking
  between requests; concurrency is QUIC's.
- **Frame**: 4-byte big-endian length, then CBOR. Default limit 1 MiB per frame;
  bulk data belongs on an `open` stream.

```
call:  C→S Header{v:1, op:"call", method, args, cred?} [FIN]   S→C Reply [FIN]
open:  C→S Header{v:1, op:"open", method, args, cred?}         S→C Reply
       Reply = {"ok": value} → stream becomes raw bytes both ways
       Reply = {"err": {...}} → server finishes the stream
Reply: {"ok": <value>} | {"err": {"code": <code>, "message": <text>}}
code:  bad_request | unsupported_version | denied | no_such_method | app
       | unavailable (an unknown code decodes as `unknown`)
addr:  C→S Header{v:1, op:"open", method:"kuri-link.addr", cred?} [FIN]
       S→C Reply{"ok": null}, then frames {"id": bytes(32), "ip": ["addr:port", …]?,
       "relay": ["url", …]?}: the back end's address now, then each change
speak: C→S Header{v:1, op:"open", method:"kuri-link.speak", args: statement | null}
       S→C Reply{"ok": {"for": seconds}} | {"ok": {"challenge": bytes(32), "now": seconds}}
       and after a challenge: C→S statement, S→C Reply{"ok": {"for": seconds}}
       statement = {"key": bytes(32), "from": seconds, "until": seconds, "sig": bytes(64)}
```

- **Reserved method names.** Names starting with `kuri-link.` belong to the
  library, not to applications: a request for one never reaches a service,
  and a node refuses at `bind` a service that lists one. Every application a
  back end serves answers two of them itself.
  - `kuri-link.addr`, an `open` whose stream carries the back end's own
    address, then each change of it, at most one a second. A client asks once
    it makes its first request, with that request's credential, so the
    authorizer decides as for any method, and decides again before each change
    is sent. A back end from before this method answers `no_such_method`, and
    the client stops asking.
  - `kuri-link.speak`, by which a connection's key says that it speaks for
    another: see [Web pages: a key that only signs](#web-pages-a-key-that-only-signs).
    The authorizer is not asked about it, as it is not about a handshake: it
    decides nothing but who is calling.

### How a stream ends

Each direction of an `open` stream ends on its own, and the end that reads can
tell a stream that is whole from one that was cut short:

- **Cleanly**, with QUIC's FIN: the sender shut it down, and what was read is
  everything.
- **With an error**, with QUIC's RESET_STREAM and a code: the sender gave up.
  Reads fail, and so does every later one. What was sent before may be lost.
- **From the reading side**, with QUIC's STOP_SENDING and a code: the reader
  wants no more, and writes fail.

A method that fails partway, or panics, resets what it was sending and stops
what it was reading, so its caller never takes half a file for a whole one. A
gateway passes each end on as it came, with the same code; in process, the
in-memory pipe ends the same three ways.

```
code  0  dropped   the reader let go of its half; no reason given
      1  failed    what served the stream failed
      2  broken    the gateway lost the connection to the other end
      3  denied    the caller may no longer have the stream
      4  claims    what the caller claims has changed; it may open it again
  5..15            Kuri Link's own, for later
  16..             the application's
```

A code says why; that the stream did not end cleanly is what counts, and any
peer sees that much, since these are QUIC's own frames and no wire change:

| | sees |
|---|---|
| a client from before the codes, of a method that fails | a failed read, where a back end of its own age ends cleanly |
| a client, of a back end from before the codes that fails | a clean end, as before: that back end sends one |
| either end, through a gateway from before the codes | an error with code 2 whatever the code was, and a reader's stop only once there is more to write to it |

A reset can overtake what was sent before it, also the frame that accepted the
stream. A client that asked for a stream and is told only that it was reset
takes it for one that was accepted and failed, as it does in process, unless
the code is 2: a gateway that lost the back end cannot know.

### How many streams at once

QUIC limits how many streams a connection carries at once, and the next one
waits until another ends. A call is a stream that ends soon, but an `open`
stream may last for days, and enough of those would keep every call waiting. A
back end has one connection to its gateway for all of a home's devices, so
there a few from each device are enough.

A node therefore counts the `open` streams it runs on each connection, and does
not answer one too many until another ends. It tells QUIC to let through three
times as many: those that run, as many that wait, and as many calls beside
them, 100 at least. Nothing is refused, for a front end would have to try again
without knowing when, and the log says once when streams begin to wait.

The number is `NodeBuilder::max_streams`. Without it, it is 100 on a device's
connection, and 1000 on a back end's connection to its gateway, where many
devices meet. The number is what bounds a node's memory: a stream costs little
by itself, but holds up to 1.25 MB of what its caller sent while its method
does not read.

### Why CBOR maps with named keys

- **Evolution.** Unknown keys are ignored and missing optional keys default, so
  front ends and back ends can be upgraded independently — the normal case when
  a phone app and a home server update on different schedules.
- **Untyped front ends.** A UI described as data holds string-keyed maps; those
  map straight onto CBOR maps, so a front end with no generated code can still
  call any method.
- **Not postcard.** It is compact but not self-describing: adding a field breaks
  older readers.
- **Not integer keys.** They would save bytes, but cost the second point above.

## Security model

- **Identity.** A node's key is its address. The QUIC/TLS handshake authenticates
  both ends by key (raw public keys), end to end — a relay forwards ciphertext
  and cannot impersonate either side. A web page's node is the one exception: it
  connects as a key of the moment, and its long-term key signs that this one
  speaks for it (see [Web pages](#web-pages-a-key-that-only-signs)).
- **Authorization.** `Authorizer::authorize` runs for every request, with the
  proven peer key, app, method, and an opaque credential. Per request, so a
  revoked or expired credential stops working on the next call; and again for
  the requests under way whenever the authorizer tells of a change (see
  [When access is taken back](#when-access-is-taken-back)).
- **Holder-bound credentials need no extra challenge.** If a credential names
  the key it is issued to, the authorizer only checks that this key equals the
  request's peer key. The handshake, or the signature by which the connection
  speaks for that key, has already proven possession of it.
- **Defaults are closed.** The `DenyAll` authorizer is the default, and relays
  are off unless chosen. Relay operators see metadata (who, when, how much) but
  never content.

### When access is taken back

An `open` stream can run for days, so asking about it once, when it is opened,
is not enough. A node asks its authorizer again about every request under way,
each time the authorizer tells of a change (`Authorizer::changes`). A
`PeerSet` tells of each device paired, unpaired or given another scope, and of
each change of its household. On a node with pairing, a change of the paired
devices counts even if an authorizer of the application's own does not tell of
it. Whoever let the request in asks: a gateway for what it forwards, a node
that serves devices itself for the rest, and a back end behind a gateway for
its own authorizer, if it has one.

- **A stream whose caller is refused by now is reset,** with code 3, on both
  sides: the device's reads and writes fail, and so do those of the method
  that serves it, also behind a gateway. What was sent and has not arrived is
  dropped. The next request is refused, and says why.
- **So is one whose caller's claims are others,** with code 4. The caller may
  open it again, and the method then gets the claims as they are. A method
  decides by the claims it is given at the start: it leaves out what is not
  for a minor, say, for as long as the stream runs. To go on quietly would be
  to go on by claims that no longer hold. Telling the method instead would
  take a message that no back end knows yet, and those that do not know it
  would go on. A stream that ends is what every back end and front end
  handles already, and it is right whichever way the claims changed. It
  happens rarely: a device never changes its role, so a gateway's claims
  change only when the household says something else of its person, or it
  becomes someone else's.
- **A call has five seconds left to be answered,** and is refused after that.
  A person who unpairs their own device does it with a call, which should not
  fail for having worked; and one that waits for news must not bring them to
  a device that was unpaired long ago. A call is a single answer to whoever
  asked, so a change of claims leaves it alone. Its method runs to its end
  either way.
- **A request whose answer is what it was notices nothing.**

This happens as soon as the change is made. After a change that ends nothing,
a request is not asked about again for a tenth of a second, so when one change
follows another, the second takes up to that long. Many changes with many
streams open therefore cost ten questions a second for each stream at most.

## Pairing

A back end usually admits the devices in a `PeerSet`. Opened on a file, the set
is written through on every change (one key per line, the file replaced
atomically, mode 0600), so pairings survive restarts. Devices join it by
redeeming a ticket:

1. **Issue.** The back end calls `Pairing::issue(addr, ttl)`. A ticket is the
   back end's address (key, sockets, relay) plus a random 128-bit token that
   works once, before `ttl` runs out (at most a day). Tokens live only in the
   back end's memory, so a restart withdraws them all.
2. **Carry.** The ticket travels out of band, normally as a QR code on a screen
   next to the back end. Its text stays within a QR code's alphanumeric set.
   Reading it back accepts lower case and ignores whitespace.
3. **Redeem.** The front end dials the key in the ticket, so the handshake
   proves it reached that back end and not an impostor. It then calls `pair`
   on the reserved application `pair` with the token as its credential
   (`Node::pair`).
4. **Admit.** The back end spends the token and adds the key the handshake
   proved. From the next request on, that key is admitted like any paired peer.

```
ticket = "KURI-LINK:" base32(CBOR map)     base32: RFC 4648 alphabet, no padding
map    = {"v": 1, "id": bytes(32), "ip": ["addr:port", …]?, "relay": ["url", …]?,
          "token": bytes(16)}
```

What keeps it tight:

- **One door.** The token admits its holder to method `pair` of application
  `pair` and nothing else. Presented anywhere else, it is refused and stays
  unspent.
- **One use.** Presented at that door, the token is spent whether or not the
  pairing then succeeds, so a ticket admits one device at most.
- **A secret until used.** Whoever presents the ticket first gets in. Keep the
  TTL short (a minute or two), show the code only when asked, and withdraw it
  (`revoke`, `revoke_all`) when the code is dismissed.
- **Unpairing is immediate.** Remove the key from the `PeerSet`. The device's
  open streams end as soon as that is done, at most a tenth of a second later
  if another change came just before, and every request it makes from then on
  is refused, even on a connection already open (see
  [When access is taken back](#when-access-is-taken-back)).
- **It composes.** `NodeBuilder::pairing` guards the pairing door itself. The
  node's other applications admit the paired set, unless
  `NodeBuilder::authorizer` names an authorizer of its own, which may consult
  the set (`Pairing::peers`) or ignore it.
- **One way.** The back end learns the front end's key; the front end keeps the
  address `Node::pair` returns. Two nodes that serve each other pair twice.

### Pairing through a relay: tickets with a temporary key

A device that reaches the back end only through a relay, such as a web page,
cannot redeem an ordinary ticket where the relay carries only paired keys (see
[One gateway for a home](#one-gateway-for-a-home)): it is refused before it
gets to the door. For such a device the back end issues a ticket with a
temporary key, `Pairing::issue_with_key(addr, ttl)`:

1. **Issue.** The back end makes a one-time key pair for the ticket and puts
   its secret half in the ticket as `tkey`. It keeps only the public half,
   with the token, in memory. While the ticket is live, `Pairing::carries`
   says yes to that key, so a relay that asks the back end carries it. The
   TTL is capped at an hour.
2. **Redeem.** The device binds a short-lived node to the temporary key and
   the ticket's relays, dials the back end, and calls `pair-key` on the
   application `pair`, with the token as its credential and its own
   long-term key and signature as arguments. `Node::pair` does this by
   itself for a ticket with a key, and shuts that node down after.
3. **Admit.** The back end adds the long-term key. The temporary key is void
   from then on: never paired, no longer carried, its token spent.

```
map       = {… as above …, "tkey": bytes(32)?}     the temporary secret key
pair-key  = args {"key": bytes(32), "sig": bytes(64)}, credential = token
signed    = "kuri-link/pair-key/v1" 0x00 ‖ issuer id (32) ‖ temporary public key (32)
            ‖ token (16) ‖ long-term public key (32)      Ed25519, by the long-term key
```

- **Compatible.** `v` stays 1. A reader before `tkey` ignores it and redeems
  the ticket the ordinary way, with its own key, where it can reach the back
  end; that too spends the ticket and voids the temporary key.
- **The temporary key opens one door, once.** It is admitted to `pair-key`
  alone, with its own ticket's token, and never to `pair`, which would make
  it a lasting identity. Every other application, here and on any other
  node, refuses it as it refuses any key not paired with it.
- **The signature means one thing.** It names the issuer, so it is worthless
  at another back end; the temporary key and the token, so it is worthless
  with another ticket; and the key it proves. A refused signature still spends
  the ticket.
- **A relay asks on connect.** A temporary key already connected to the relay
  keeps that connection after its ticket is spent or expires, until it
  reconnects. Every node refuses its requests meanwhile, as they refuse an
  unpaired device's.
- **A live ticket is worth more.** It pairs from anywhere the relay reaches,
  not only next to the screen that shows it, so whoever sees it first can
  pair. Keep it short-lived and pass it as a secret. **In a link, the ticket
  goes after the `#`**, which a browser never sends to the server that serves
  the page, so it stays out of that server's logs and out of `Referer`; the
  page reads it and removes it from the address bar and the history with
  `history.replaceState`. After it is redeemed, the ticket is worth nothing.

### Web pages: a key that only signs

Bytes that a web page can read, any code that gets into the page can read too,
wherever the page keeps them: it takes them away once, and is that device from
then on, anywhere, until someone thinks of unpairing it. A browser can keep a
key from the page. WebCrypto makes an Ed25519 key that signs for the page and is
never given out, and IndexedDB keeps it from one visit to the next. But iroh
connects only as a key whose bytes it is given. So a page's node has two:

- its **identity**, the browser's key, which the back end pairs and which only
  signs;
- a **transport key**, which it connects as: made by the page for itself, held
  in memory, written nowhere, and gone with the page. The next visit has
  another, and so has each back end the page connects to.

The identity signs short-lived statements that the transport key speaks for it.
`NodeBuilder::identity` makes such a node from any `Signer`; `WebKey` is the
browser's, for WebAssembly. It pairs with a ticket that has a temporary key, as
above, and the identity is what the back end admits.

```
speak = "kuri-link/speak/v1" 0x00 ‖ to (32) ‖ identity (32) ‖ transport key (32)
        ‖ from (8) ‖ until (8) ‖ challenge (32)
carry = "kuri-link/carry/v1" 0x00 ‖ to (32) ‖ identity (32) ‖ transport key (32)
        ‖ from (8) ‖ until (8)
to          the key of the gateway, or of the back end the page connects to
from, until seconds since 1970 (UTC), big-endian
token       base64url(0x01 ‖ identity ‖ from ‖ until ‖ signature of carry), no padding
```

- **It speaks on each connection.** The first thing a page does on a connection
  is to open `kuri-link.speak` with a statement. The challenge in it is drawn
  from that connection's own TLS session (an exporter, RFC 8446, section 7.5),
  so it costs one round trip and no second one. From then on every request on
  the connection is the identity's, as if the handshake had proved it: the
  authorizer is asked about that key, with its scope, person and role, and a
  back end behind the gateway sees it as the caller. A connection never speaks
  for a second key. At the applications `pair` and `gateway`, where a key is
  paired or registers itself, none speaks for another.
- **It says nothing before the node has proven its key.** The page speaks once
  the handshake is done. That an application is not served comes earlier, from
  whatever has the address (see `ConnectFailure::NotServed`). The page has said
  nothing by then, reports it as any device does, and forgets nothing for it:
  neither its pairing nor the transport key, which it goes on with.
- **It is carried by a statement too.** A relay that carries only paired keys
  knows a page by its transport key alone. So the page shows it a second kind
  of statement, as the token an iroh relay is given, and whoever answers for
  the relay asks `Statements::carried`: is it signed for this gateway and this
  transport key, does it hold now, and is the identity one that the relay
  carries from this origin. The relay a gateway serves itself does. This
  statement opens nothing but the relay: each request still needs the first.
- **What makes a statement good.** The node puts its own key, the transport key
  that the handshake proved and the challenge into what it verifies, and never
  reads them from the page. So a statement for another gateway, another
  transport key or another connection does not verify. It has to hold now, by
  the node's clock, for no more than ten minutes in all, or a day at a relay. It
  may start up to a minute ahead, and not before the node itself started. A page
  whose clock is wrong is told the node's time with a challenge, and signs that.
- **Unpairing is as immediate as for any device.** A statement says who is
  calling, and nothing of whether they may. That is asked about the identity, at
  each request and again of those under way (see
  [When access is taken back](#when-access-is-taken-back)). So an unpaired page's
  open streams end at once, whatever its statement says, its next request is
  refused, and its relay does not carry it again.
- **It goes on while the connection does.** Halfway through a statement the
  page asks for a challenge on the same connection, beside its streams and not
  counted with them, and signs that. Nothing in flight notices. When a statement ends and no other was
  said, the page is gone, or the thief is: the node closes the connection, and
  the streams on it end.
- **None can be signed ahead for a connection.** Its challenge does not exist
  until the connection does, or until the node makes it. So what code in a page
  can carry off, the transport key and a connection's keys, is worth something
  for ten minutes after the page last signed, and a minute more for clocks. A
  relay's statement can be signed ahead, as a relay gives nothing to sign, and
  lasts a day because a node cannot show another without a new transport key.
  It is of use only with the transport key's secret, until the identity is
  unpaired, and only to be carried.
- **Why ten minutes.** Shorter leaves a thief less. But a browser runs the
  timers of a page in the background once a minute or less often, so a
  statement has to last a few of those with room for one that fails. Saying one
  is a signature and a small request, so ten minutes cost nothing to speak of.
  `NodeBuilder::statement_time` makes it shorter, never longer.
- **Old and new.** A page that connects as a key it keeps in bytes is served as
  before. A page with a browser's key needs a gateway or back end that knows
  statements. An older one refuses its transport key, at the relay or at the
  first request, as it refuses any key it never paired, and the page is told
  what that means.
- **A key that was ever bytes is not brought over.** It may have been copied
  already, and a browser's key made from it would be no safer. Such a page pairs
  a new key, and the old one is unpaired.

What it does not solve:

- **Code in the page is the page.** While the page is open, whatever runs in it
  can make requests, and have the browser sign new statements. It can do no more
  once the page is closed, and nothing from another machine beyond the times
  above. So who serves the page, and from which origin, stays part of the
  security model, not only of deployment: the origin should serve that page
  alone, with a strict content security policy.
- **The browser has to keep the key somewhere.** It is in its profile on disk.
  Whoever can read that can read the key, as they can read the passwords and
  sessions in it.
- **The browser may drop it,** with the rest of a site's data: when its person
  clears it, or when the browser runs short of room, unless the page was granted
  persistent storage. The page then pairs anew.

## Reaching a back end from outside

A home back end is behind the home router's NAT, and its public IP is not
fixed. By default it opens nothing: every connection is dialled out, so a
device away from home reaches it only through a relay. A port forwarded by the
router is an optimisation on top, a direct path with no relay in between, and
it is the owner's choice, because it is an inbound port into the home: with
`NodeBuilder::port_mapping(true)`, the router holds a port that leads to the
back end's machine for as long as the node runs. Off, no node sends the router
a NAT-PMP, UPnP or PCP request, iroh's own port mapping included.

Turned on:

- **The back end asks the router to forward its port**, by NAT-PMP (RFC 6886)
  or else UPnP, renewing every two minutes. Home routers grant this in their
  default settings. The outside address joins the node's own addresses, so
  tickets carry it, and a front end on mobile data dials it directly.
- **Only mappings that lapse.** Each is asked for two hours and renewed;
  `Node::shutdown` drops it, and one left by a crash lapses on its own. A
  router that grants only permanent mappings is not used: such a mapping
  outlives the node, until the router restarts, and by then the local address
  it leads to may belong to another device.
- **It asks for the outside port to equal its own.** iroh can map a port by
  itself, but it lets the router choose the outside port, and a router
  chooses a new one each time the node starts: measured on a home router, six
  starts on one local port gave six outside ports. Asked for its own port, the
  same router granted it, and granted it again after a restart. With a kept
  port (`NodeBuilder::port`), a restart no longer changes the back end's
  public address. iroh's own mapping is therefore off on a node that serves
  an application; a node that only calls uses it.
- **It says when it cannot be reached.** `Node::reach` reports `Public`,
  `BehindNat` (the router's own outside address is not public: carrier-grade
  NAT, or a second router) or `Unmapped` with the reason (mapping is off, or
  no router forwards the port). In the last two cases no direct path from
  outside exists; that is the network's shape, not a fault, and only a relay
  closes it. A front end holding only such addresses gives up after five
  seconds instead of iroh's thirty, and says that only a device on the back
  end's network can reach it.
- **Its front ends learn where it is.** A back end's address still changes
  when the ISP gives the home a new IP, or the router gives the back end a new
  address on the home network. Its front ends learn the new address over
  `kuri-link.addr` (see the wire format) while they are connected, and as soon
  as they connect again; `Client::peer_addr` is what they dial from then on,
  and what the app keeps.
- **At home, if the owner chooses, it announces itself.** Sharing a network
  is not consent to be seen on it, so mDNS is off by default: a node then
  sends no mDNS packet. With `local_discovery(true)`, a back end announces its
  key and addresses on the local network (service `kuri-link`), and every node
  with it on looks peers up that way when it dials. So a device back on the
  home network finds the back end whatever its address there has become.
  Everyone on that network sees the key and addresses, though only paired
  devices get further. Front ends look up without announcing themselves.
- **What remains.** Without mDNS, a back end whose address changed is found
  again only through what `kuri-link.addr` pushed before the change, or
  through a relay. A device that is away from home, and not connected, while
  the home's public IP changes does not learn the new one until it is back on
  the home network, and then only with mDNS on.

## One gateway for a home

Without a gateway, each back end is a node of its own: its own key, its own
way in, and its own pairing, so a phone pairs once per back end. A home with
a camera service, a media server and a thermostat, each a separate program,
pairs three times and has three nodes facing outside. The gateway makes it
one of each: a phone pairs once with the home, and reaches every back end in
it.

Arrows point away from the side that dials:

```
phone ─── relay or direct ───▶ gateway ◀─── home network ─── back end "camera"
                                       ◀──────────────────── back end "media"
dials the gateway's key        the home's key,              dial out to the gateway
with ALPN kuri-link/1/<app>    pairing and authorizer       and register their apps
```

- **The gateway** runs on the home's always-on machine, holds the home's key,
  pairs the phones, and is the only node that uses a relay or a forwarded
  port. To a phone it is an ordinary back end serving every registered app:
  the phone dials its key with the app's ALPN, as it dials a back end today,
  and `kuri-link.addr` gives the gateway's own address. Nothing changes on
  the phone side.
- **Back ends dial out to the gateway and listen for nothing.** A back end,
  on any machine at home, connects to the gateway and registers the apps it
  serves; the gateway then opens a stream on that connection for each
  request it forwards. A back end therefore accepts no connection at all,
  needs no relay, mapping or mDNS of its own, and its address does not
  matter. When it stops, its connection ends, and so does its registration.
- **Back ends pair with the gateway once,** as phones do, through a second
  pairing whose door is the reserved application `gateway`. Its tickets admit
  a key to the gateway's set of back ends, never to its set of phones, and
  the reverse: a phone cannot register an app, and a back end cannot call
  one. Unpairing a back end ends its registration.
- **The home's relay carries the home alone.** A relay the home runs next to
  the gateway asks the gateway whom to carry, each time a device connects to
  it: the gateway, and the phones and back ends paired with it then. So
  pairing a phone at home is all it takes for the relay to carry it outside,
  and nobody keeps a list of keys. The relay sees only a key, not a ticket,
  so a phone not yet paired is not carried: it pairs over the home network,
  next to the code it scans. A device that has no other way in, such as a web
  page, gets a ticket with a temporary key, which the relay carries while the
  ticket is live (see [Pairing through a relay](#pairing-through-a-relay-tickets-with-a-temporary-key)).
  A page whose key only signs connects as a key that is not paired, and shows a
  statement in which the paired one speaks for it. Only the relay that the
  gateway serves itself sees that: an `iroh-relay` beside it passes the
  gateway's answer on a key, and not what the key was shown with.
- **A back end that calls others does so on the same node.** It is then
  paired twice under one key: with the gateway's back ends, to serve, and
  with the devices, as a service's client, to call. The two are separate
  connections, each let in by its own set, so neither gives what the other
  does not.
- **An app name belongs to one back end.** The gateway records which back end
  key first registered each app. A restarted back end, same key, replaces its
  own registration; another key is refused that name until the owner unpairs
  the first. Unpairing a back end releases its names: the gateway stops
  accepting them, as it does a name no back end registered.
- **Forwarding is per request, and a whole stream.** The gateway reads the
  phone's header, authorizes the request, and opens a stream to the back end
  with the same header plus the app, the phone's key and the authorizer's
  claims. It then copies both directions until both finish, so `call` and
  `open` work unchanged. QUIC flow control on both legs bounds what the
  gateway buffers.
- **Authorization happens at the gateway.** Its authorizer sees the phone's
  key as its connection proved it, the app, the method and the credential, as a
  back end's does today; by default it admits the paired phones. Unpairing a
  phone there ends its open streams to every back end, and refuses it
  everywhere from its next request. The gateway is
  the one place where access is decided: an authorizer added on top, such as
  one that checks grants, goes on the gateway, and the back ends do not check
  grants again.
- **A back end trusts the gateway's word.** Its `Caller` is the phone, as the
  gateway vouches, with the gateway's claims, so a service sees which phone
  calls and needs no change. Its own authorizer may narrow further; by
  default it admits what the gateway admitted, for as long as the gateway
  does. It takes requests only over
  its own connection to the gateway it paired with, whose key the handshake
  proved, and sees no proof of the phone's key: a gateway that is
  compromised can act as any phone towards every back end. That is the price
  of one door, and why nothing but the gateway holds the home's key.
- **A missing back end is a fault, not a refused connection.** The gateway
  keeps accepting an app's ALPN while its back end is down, and answers each
  request with a new fault code, `unavailable`, which a front end from
  before it reads as `unknown`. Waking moves to the gateway too: before
  answering `unavailable`, it can call a `Waker` for the back end and wait
  for it to register. (Waking at the gateway is not built yet.)
- **A back end gone without a word is noticed soon.** A back end that
  crashes, or loses power, sends no goodbye, and requests forwarded to it wait
  until its connection times out. A back end therefore sets that timeout to
  4 seconds, instead of the 30 that suit a phone on a weak network, and sends
  a keep-alive every second, so that a quiet connection stays up; the shorter
  of the two ends' timeouts applies. It sets this on its connection to the
  gateway and on no other: what else the node dials may be quiet for as long
  as any peer. When it registers again on a new connection, as after a
  restart, the gateway closes the old one at once, and requests still on it
  fail instead of waiting.
- **So is a gateway that crashed.** A gateway started in place of one that
  crashed does not know the old connections, and until a back end registers
  again, the gateway answers requests for its apps `unavailable`. The same
  timeout tells the back end: it registers again 5 to 6 seconds after the
  crash.
- **These timers suit a back end on the gateway's network,** the usual case
  at home. One that reaches the gateway through a relay, or over WiFi that
  drops out, registers again whenever nothing passes for 3 to 4 seconds, and
  its apps answer `unavailable` until it has; it dials again a second after
  each such loss. A registration that held less than 30 seconds makes the
  next wait longer, so that two back ends sharing a key take it from each
  other ever more slowly, unless its connection went silent: the gateway
  closes the connection of the one it took the registration from. A change
  in the back end's own network, as when its WiFi comes back, dials at once
  and starts the waits over, since failures on the old network say nothing
  about the new one.

Wire additions, all within version 1:

```
register: B→G on ALPN kuri-link/1/gateway
          Header{v:1, op:"open", method:"kuri-link.register", args:{"apps": [name, …]}}
          G→B Reply, then frames as for kuri-link.addr: the gateway's
          address, then each change. The apps stay registered while this
          stream is open.
forward:  G→B a stream the gateway opens on the same connection:
          Header{…the phone's header…, "app": name, "caller": bytes(32),
                 "claims"?: value}
          then as for call or open
code:     unavailable (no back end serves the app now)
```

In the API, a `Gateway` holds the back ends' pairing and who owns each app
name, kept in a file with `Gateway::open`; `NodeBuilder::gateway` makes a node
serve it. A back end is built with `NodeBuilder::behind_gateway(addr)`, pairs
once with `Node::pair_gateway(ticket)`, and keeps the gateway's address as
`Node::gateway_addr` reports it. `Node::registration` says whether the
gateway forwards to it now, or refused it and why.

Choices made, and why:

- **Pairing, not discovery, connects a back end to the gateway.** Registering
  an app hands a program every phone's requests for it. That is the owner's
  decision, not something a program on the home network gets by finding the
  gateway. mDNS, when the owner turns it on, only finds a gateway whose
  address changed.
- **No way around the gateway, at home or away, in this version.** If the
  gateway is down, every app is. A second way in, phones dialling back ends
  directly at home, would need each back end to listen and to know the paired
  phones, and an unpairing would have to reach every back end: two doors, and
  two locks to keep in step. The gateway runs on the machine that is always
  on anyway, its supervisor restarts it, and a phone reports that the home
  gateway is not answering rather than a generic failure.

  The direction after that: at home, heavy traffic such as a camera's video
  or a media stream goes straight between the phone and the back end, and
  the gateway only introduces them and authorizes. It decides who may talk; the
  bytes do not pass through it, and connections it set up keep working while
  it restarts. Nothing in version 1 closes that off. The credential in a
  header is opaque, so a phone can carry one the gateway issued, which a back
  end checks against the gateway's key without asking it; a method under the
  reserved `kuri-link.` prefix can hand such a credential out; and a field a
  peer does not know is ignored, so the header can grow.
- **The gateway is a role of the library, run by a small program of its
  own.** `kuri-link` gets a gateway builder, and a standalone program hosts
  it by default. An always-on hub may embed the same code, but by default it
  is a process of its own, so that restarting or updating an app, its UI
  included, never cuts the phones off.
- **Not end to end.** A gateway that only introduced phones to back ends, and
  passed on their encrypted traffic, would stay out of the plaintext. But
  every back end would then face outside, and every one would have to hear of
  each pairing and unpairing. One door is the point.

A gateway whose address changed needs no new pairing. A back end knows the
gateway by its key, and dials the address it last heard and the relays in it:
a ticket the gateway issues names its relays, and a back end dials through
them even when it uses no relay of its own. With a relay, a back end that was
off while the gateway moved finds it wherever it went; mDNS only finds it
sooner at home. What remains: with neither a relay nor mDNS, that back end
does not find the gateway until its address is given again.

## Hooks

| Hook | Default | Purpose |
|---|---|---|
| key (`secret_key`, `load_or_create_key`) | ephemeral key | the node's identity |
| `Signer` (`identity`) | none | a long-term key that signs without giving itself out, as a web page's `WebKey` |
| `Authorizer` | `DenyAll`, or the paired set with pairing on | who may call what |
| `Pairing` | off | let devices join by one-time ticket |
| `Relays` | `None` | which relays may carry traffic |
| `port` | random | the port a back end keeps, so its public address survives restarts |
| `external_addr` | none | an address others reach the node at and it cannot see, as that of the machine its container runs on |
| `port_mapping` | off | ask the home router to forward the port: an inbound port into the home |
| `local_discovery` | off | announce and look up nodes on the local network (mDNS): seen by everyone on it |
| `Waker` | none | wake a sleeping back end before one retry |
| `gateway` | off | be the home's gateway: pair phones once, forward to the back ends behind it |
| `behind_gateway` | off | serve through a gateway: dial out to it and listen for nothing |
| `max_streams` | 100 for a device, 1000 from the gateway | how many `open` streams one connection runs at once; calls have room beside them |

## Not yet

- Waking a back end from the gateway. Today a phone hears `unavailable`
  until the back end registers again.

- Typed Dart clients generated from Rust service definitions. Today the Dart
  side calls by method name with CBOR bytes.
- A server-streaming helper. Today it is built on `open`.
- Web pages in browsers other than Chrome. By their documentation, Firefox has
  had Ed25519 in WebCrypto since 129 and Safari since 17, but no one has tried a
  page there, nor whether an iPhone's Safari keeps the key from one visit to the
  next.
- Device names in pairing, so a list of paired devices or an unpair screen can
  show more than a key prefix. A paired browser is listed among the phones and
  looks like one, which is one more reason for them.
