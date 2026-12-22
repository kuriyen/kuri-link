// Kuri Link in a web page, from Flutter: pair with a browser ticket, then
// call the example back end through the relay.
//
// A web page cannot send UDP, so it reaches its back end only through a
// relay. The order matters: pair first, then connect. A relay that carries
// only paired keys refuses a node bound to it before its key is paired
// (docs/integration.md, "5. Pair").

import 'dart:async';
import 'dart:convert';
import 'dart:js_interop';
import 'dart:js_interop_unsafe';
import 'dart:typed_data';

import 'package:cbor/cbor.dart';
import 'package:flutter/material.dart';
import 'package:kuri_link/kuri_link.dart';
import 'package:web/web.dart' as web;

/// The ticket comes after the '#': a browser never sends that part to the
/// server the page comes from, nor in a Referer. Read it once, then remove it
/// from the address bar and from the history.
String takeTicket() {
  final hash = web.window.location.hash;
  if (hash.isEmpty) return '';
  web.window.history.replaceState(
    null,
    '',
    web.window.location.pathname + web.window.location.search,
  );
  try {
    return Uri.decodeComponent(hash.substring(1)).trim();
  } on ArgumentError {
    return ''; // A damaged ticket is no ticket.
  }
}

Uint8List cborOf(CborValue v) => Uint8List.fromList(cbor.encode(v));

double msSince(Stopwatch w) => w.elapsedMicroseconds / 1000;

/// Pairs with `ticket`, opens the example back end's `echo` app, and measures
/// a call, a stream of each size in `upper`, and a call after `idle`.
///
/// The key and the back end's address are what a page keeps between visits.
/// This example keeps them in memory only, so a reload pairs again.
Future<Map<String, Object?>> run(
  String ticket, {
  List<int> upper = const [],
  Duration idle = Duration.zero,
}) async {
  if (ticket.isEmpty) throw StateError('no ticket after the #');
  final out = <String, Object?>{};
  final key = newKey();

  // Pairing needs only the key, to sign with: this node binds to no relay.
  var w = Stopwatch()..start();
  final pairing = await LinkNode.startWithKey(key: key, relays: const []);
  final backEnd = await pairing.pair(ticket: ticket);
  await pairing.shutdown();
  out['pair_ms'] = msSince(w);

  w = Stopwatch()..start();
  final node = await LinkNode.startWithKey(key: key, relays: backEnd.relays);
  try {
    final client = await node.connect(peer: backEnd, app: 'echo');
    out['connect_ms'] = msSince(w);
    out['id'] = node.id();
    final path = client.path();
    out['path'] = path == null ? null : '${path.route}, ${path.rttMicros} µs';

    w = Stopwatch()..start();
    final reply = await client.call(
      method: 'echo',
      argsCbor: cborOf(CborString('hello from Flutter')),
    );
    out['echo'] = cbor.decode(reply).toString();
    out['echo_ms'] = msSince(w);

    out['upper'] = [
      for (final bytes in upper) await streamUpper(client, bytes),
    ];

    out['failed_stream_code'] = await failedStream(client);

    out['missing_app_fault'] = await missingApp(node, backEnd);

    if (idle > Duration.zero) {
      await Future<void>.delayed(idle);
      w = Stopwatch()..start();
      final again = await client.call(
        method: 'echo',
        argsCbor: cborOf(CborString('still there')),
      );
      out['echo_after_idle'] = cbor.decode(again).toString();
      out['echo_after_idle_ms'] = msSince(w);
    }
  } finally {
    await node.shutdown();
  }
  return out;
}

/// Streams `bytes` bytes to `upper`, which sends them back upper-cased once it
/// has them all, and checks every byte that comes back.
Future<Map<String, Object?>> streamUpper(LinkClient client, int bytes) async {
  final w = Stopwatch()..start();
  final io = await client.open(
    method: 'upper',
    argsCbor: cborOf(const CborNull()),
  );
  final chunk = Uint8List(64 * 1024)..fillRange(0, 64 * 1024, 0x6b); // 'k'
  for (var left = bytes; left > 0; left -= chunk.length) {
    await io.write(data: left < chunk.length ? chunk.sublist(0, left) : chunk);
  }
  await io.finish();
  final sent = msSince(w);
  var got = 0;
  for (;;) {
    final part = await io.read(max: 1 << 20);
    if (part.isEmpty) break;
    if (part.any((b) => b != 0x4b)) {
      throw StateError('the stream came back changed');
    }
    got += part.length;
  }
  if (got != bytes) throw StateError('got $got bytes back of $bytes');
  final total = msSince(w);
  final mib = bytes / 1048576;
  return {
    'bytes': bytes,
    'sent_ms': sent,
    'total_ms': total,
    'up_mib_s': mib / (sent / 1000),
    'down_mib_s': mib / ((total - sent) / 1000),
  };
}

/// The code a stream ends with here when its method fails partway, as `upper`
/// does on what is no text. Then gives one up, while waiting to read.
Future<int?> failedStream(LinkClient client) async {
  Future<LinkError> end(LinkStream io) async {
    try {
      await io.readToEnd();
    } on LinkError catch (e) {
      return e;
    }
    throw StateError('a stream that broke off came to a clean end');
  }

  final none = cborOf(const CborNull());
  final failed = await client.open(method: 'upper', argsCbor: none);
  await failed.write(data: const [0xff]);
  await failed.finish();
  final code = (await end(failed)).streamCode;

  final givenUp = await client.open(method: 'upper', argsCbor: none);
  await givenUp.write(data: utf8.encode('not all'));
  final waiting = end(givenUp);
  await givenUp.reset(code: 17);
  await waiting;
  return code;
}

/// How the back end answers for an app it does not serve. No answer would be a
/// back end that is off.
Future<String> missingApp(LinkNode node, PeerAddr backEnd) async {
  try {
    await node.connect(peer: backEnd, app: 'no-such-app');
  } on LinkError catch (e) {
    if (e.fault == FaultCode.notServed) return e.fault!.name;
    rethrow;
  }
  throw StateError('the back end serves an app nobody gave it');
}

/// For the harness: `window.kuriLink.run({upper, idleMs})` resolves to the
/// measurements as JSON text. The ticket is already gone from the address.
void exposeToHarness(String ticket) {
  JSPromise<JSString> runFromJs(JSObject? options) {
    final upper =
        (options?.getProperty<JSArray<JSNumber>?>(
          'upper'.toJS,
        ))?.toDart.map((n) => n.toDartInt).toList() ??
        const <int>[];
    final idleMs =
        options?.getProperty<JSNumber?>('idleMs'.toJS)?.toDartInt ?? 0;
    return run(
      ticket,
      upper: upper,
      idle: Duration(milliseconds: idleMs),
    ).then((out) => jsonEncode(out).toJS).toJS;
  }

  final api = JSObject()
    ..setProperty('run'.toJS, runFromJs.toJS)
    ..setProperty('ticketRead'.toJS, ticket.isNotEmpty.toJS)
    ..setProperty('href'.toJS, (() => web.window.location.href.toJS).toJS);
  web.window.setProperty('kuriLink'.toJS, api);
}

Future<void> main() async {
  final ticket = takeTicket();
  await KuriLinkLib.init(externalLibrary: await loadWebLibrary());
  exposeToHarness(ticket);
  runApp(
    MaterialApp(
      title: 'Kuri Link',
      home: Demo(ticket: ticket),
    ),
  );
}

class Demo extends StatefulWidget {
  const Demo({super.key, required this.ticket});

  final String ticket;

  @override
  State<Demo> createState() => _DemoState();
}

class _DemoState extends State<Demo> {
  String log = '';
  bool running = false;

  Future<void> go() async {
    setState(() => running = true);
    try {
      final out = await run(widget.ticket, upper: const [1 << 20]);
      log = const JsonEncoder.withIndent(' ').convert(out);
    } catch (e) {
      log = 'error: $e';
    }
    setState(() => running = false);
  }

  @override
  Widget build(BuildContext context) => Scaffold(
    appBar: AppBar(title: const Text('Kuri Link in a web page')),
    body: Padding(
      padding: const EdgeInsets.all(16),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          FilledButton(
            onPressed: widget.ticket.isEmpty || running ? null : go,
            child: Text(
              widget.ticket.isEmpty
                  ? 'Open this page with a browser ticket after the #'
                  : 'Pair, call and stream 1 MiB',
            ),
          ),
          const SizedBox(height: 16),
          Expanded(child: SingleChildScrollView(child: SelectableText(log))),
        ],
      ),
    ),
  );
}
