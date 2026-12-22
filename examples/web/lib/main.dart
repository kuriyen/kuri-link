// Kuri Link in a web page, from Flutter: pair once with a browser ticket, then
// call the example back end through the gateway's relay, on this visit and on
// every later one.
//
// The page's key is its browser's: made there, kept there, and given to no
// one, this page included. What the page itself keeps is where its back end
// is, which is no secret.

import 'dart:async';
import 'dart:convert';
import 'dart:js_interop';
import 'dart:js_interop_unsafe';
import 'dart:typed_data';

import 'package:cbor/cbor.dart';
import 'package:flutter/material.dart';
import 'package:kuri_link/kuri_link.dart';
import 'package:web/web.dart' as web;

/// The name the browser keeps this page's key by. An app with several back
/// ends pairs a key with each, under a name of its own.
const keyName = 'echo';

/// Where the back end's address is in the page's local storage.
const backEndItem = 'kuri-link-echo-back-end';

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

void keepBackEnd(PeerAddr addr) => web.window.localStorage.setItem(
  backEndItem,
  jsonEncode({'id': addr.id, 'addrs': addr.addrs, 'relays': addr.relays}),
);

PeerAddr? keptBackEnd() {
  final text = web.window.localStorage.getItem(backEndItem);
  if (text == null) return null;
  final kept = jsonDecode(text) as Map<String, Object?>;
  List<String> list(String key) => (kept[key] as List).cast<String>();
  return PeerAddr(
    id: kept['id'] as String,
    addrs: list('addrs'),
    relays: list('relays'),
  );
}

Uint8List cborOf(CborValue v) => Uint8List.fromList(cbor.encode(v));

double msSince(Stopwatch w) => w.elapsedMicroseconds / 1000;

/// The page's link to its back end.
class Link {
  LinkNode? _node;
  LinkClient? _client;
  Future<LinkError>? _held;

  /// Pairs this page as a new device. Once is enough: its browser keeps the
  /// key, and [open] uses it from then on.
  Future<Map<String, Object?>> pair(String ticket) async {
    if (ticket.isEmpty) throw StateError('no ticket after the #');
    final w = Stopwatch()..start();
    keepBackEnd(await pairWebPage(name: keyName, ticket: ticket));
    return {'id': await webKeyId(name: keyName), 'pair_ms': msSince(w)};
  }

  /// Starts the page's node and connects to the back end's `echo` app.
  /// `statementSeconds` is for the harness; the default suits an app.
  Future<Map<String, Object?>> open({int? statementSeconds}) async {
    final backEnd = keptBackEnd();
    if (backEnd == null) throw StateError('pair this page first');
    await close();
    final w = Stopwatch()..start();
    final node = _node = await LinkNode.startInWebPage(
      name: keyName,
      statementSeconds: statementSeconds,
    );
    final client = _client = await node.connect(peer: backEnd, app: 'echo');
    final path = client.path();
    return {
      'id': node.id(),
      'connect_ms': msSince(w),
      'path': path == null ? null : '${path.route}, ${path.rttMicros} µs',
    };
  }

  LinkClient get client => _client ?? (throw StateError('open it first'));

  Future<Map<String, Object?>> echo(String text) async {
    final w = Stopwatch()..start();
    final reply = await client.call(
      method: 'echo',
      argsCbor: cborOf(CborString(text)),
    );
    return {'echo': cbor.decode(reply).toString(), 'echo_ms': msSince(w)};
  }

  /// Streams `bytes` bytes to `upper`, which sends them back upper-cased once
  /// it has them all, and checks every byte that comes back. With `over`, it
  /// takes that long to send them, a little at a time.
  Future<Map<String, Object?>> upper(
    int bytes, {
    Duration over = Duration.zero,
  }) async {
    final w = Stopwatch()..start();
    final io = await client.open(
      method: 'upper',
      argsCbor: cborOf(const CborNull()),
    );
    const most = 64 * 1024;
    final parts = (bytes / most).ceil();
    final chunk = Uint8List(most)..fillRange(0, most, 0x6b); // 'k'
    for (var left = bytes; left > 0; left -= most) {
      await io.write(data: left < most ? chunk.sublist(0, left) : chunk);
      if (over > Duration.zero) await Future<void>.delayed(over ~/ parts);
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

  /// Checks that a stream which breaks off says so: one whose method fails
  /// partway, as `upper` does on what is no text, and one that this side gives
  /// up while it waits to read. Returns the code that the first one ended with.
  Future<Map<String, Object?>> breakOff() async {
    final none = cborOf(const CborNull());
    final failed = await client.open(method: 'upper', argsCbor: none);
    await failed.write(data: const [0xff]);
    await failed.finish();
    final code = (await _brokenOff(failed)).streamCode;

    final givenUp = await client.open(method: 'upper', argsCbor: none);
    await givenUp.write(data: utf8.encode('not all'));
    final waiting = _brokenOff(givenUp);
    await givenUp.reset(code: 17);
    await waiting;
    return {'failed_stream_code': code};
  }

  /// Opens a stream that neither side ends: see [held].
  Future<Map<String, Object?>> hold() async {
    final io = await client.open(
      method: 'upper',
      argsCbor: cborOf(const CborNull()),
    );
    await io.write(data: utf8.encode('not all'));
    _held = _brokenOff(io);
    return {'holds': true};
  }

  /// Waits until the stream that [hold] opened is broken off, and says with
  /// which code: a page that is unpaired meanwhile hears it here first.
  Future<Map<String, Object?>> held() async {
    final broken = await (_held ?? (throw StateError('hold one first')));
    return {'stream_code': broken.streamCode};
  }

  Future<LinkError> _brokenOff(LinkStream io) async {
    try {
      await io.readToEnd();
    } on LinkError catch (e) {
      return e;
    }
    throw StateError('a stream that broke off came to a clean end');
  }

  /// How the back end answers for an app it does not serve. No answer would be
  /// a back end that is off.
  Future<Map<String, Object?>> missingApp() async {
    final node = _node ?? (throw StateError('open it first'));
    try {
      await node.connect(peer: keptBackEnd()!, app: 'no-such-app');
    } on LinkError catch (e) {
      if (e.fault != FaultCode.notServed) rethrow;
      return {'missing_app_fault': e.fault!.name};
    }
    throw StateError('the back end serves an app nobody gave it');
  }

  /// Undoes [pair] on this side. The back end still lists the device until it
  /// is unpaired there.
  Future<Map<String, Object?>> forget() async {
    await close();
    web.window.localStorage.removeItem(backEndItem);
    await forgetWebKey(name: keyName);
    return {'id': await webKeyId(name: keyName)};
  }

  Future<void> close() async {
    _client?.dispose();
    _client = null;
    final node = _node;
    _node = null;
    await node?.shutdown();
  }
}

/// For the harness: `window.kuriLink`, whose functions resolve to JSON text,
/// `{"error": ...}` for a failure. The ticket is already gone from the address.
void exposeToHarness(Link link, String ticket) {
  JSPromise<JSString> json(Future<Object?> result) => result
      .then((out) => jsonEncode(out).toJS)
      .catchError((Object e) => jsonEncode({'error': '$e'}).toJS)
      .toJS;
  final api = JSObject()
    ..setProperty('pair'.toJS, (() => json(link.pair(ticket))).toJS)
    ..setProperty(
      'open'.toJS,
      ((JSNumber? seconds) => json(
        link.open(statementSeconds: seconds?.toDartInt),
      )).toJS,
    )
    ..setProperty(
      'echo'.toJS,
      ((JSString text) => json(link.echo(text.toDart))).toJS,
    )
    ..setProperty(
      'upper'.toJS,
      ((JSNumber bytes, JSNumber overMs) => json(
        link.upper(
          bytes.toDartInt,
          over: Duration(milliseconds: overMs.toDartInt),
        ),
      )).toJS,
    )
    ..setProperty('breakOff'.toJS, (() => json(link.breakOff())).toJS)
    ..setProperty('hold'.toJS, (() => json(link.hold())).toJS)
    ..setProperty('held'.toJS, (() => json(link.held())).toJS)
    ..setProperty('missingApp'.toJS, (() => json(link.missingApp())).toJS)
    ..setProperty('forget'.toJS, (() => json(link.forget())).toJS)
    ..setProperty('ticketRead'.toJS, ticket.isNotEmpty.toJS)
    ..setProperty('href'.toJS, (() => web.window.location.href.toJS).toJS);
  web.window.setProperty('kuriLink'.toJS, api);
}

Future<void> main() async {
  final ticket = takeTicket();
  await KuriLinkLib.init(externalLibrary: await loadWebLibrary());
  final link = Link();
  exposeToHarness(link, ticket);
  runApp(
    MaterialApp(
      title: 'Kuri Link',
      home: Demo(link: link, ticket: ticket),
    ),
  );
}

class Demo extends StatefulWidget {
  const Demo({super.key, required this.link, required this.ticket});

  final Link link;
  final String ticket;

  @override
  State<Demo> createState() => _DemoState();
}

class _DemoState extends State<Demo> {
  late bool paired = keptBackEnd() != null;
  late bool unspent = widget.ticket.isNotEmpty;
  bool running = false;
  String log = '';

  Future<void> run(Future<Map<String, Object?>> Function() what) async {
    setState(() => running = true);
    try {
      log = const JsonEncoder.withIndent(' ').convert(await what());
    } catch (e) {
      log = 'error: $e';
    }
    if (mounted) setState(() => running = false);
  }

  Future<Map<String, Object?>> go() async {
    final out = <String, Object?>{};
    if (unspent) {
      out.addAll(await widget.link.pair(widget.ticket));
      unspent = false;
      paired = true;
    }
    out.addAll(await widget.link.open());
    out.addAll(await widget.link.echo('hello from Flutter'));
    out['upper'] = await widget.link.upper(1 << 20);
    out.addAll(await widget.link.breakOff());
    out.addAll(await widget.link.missingApp());
    return out;
  }

  Future<Map<String, Object?>> forget() async {
    final out = await widget.link.forget();
    paired = false;
    return out;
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
            onPressed: running || !(unspent || paired) ? null : () => run(go),
            child: Text(
              unspent
                  ? 'Pair, call and stream 1 MiB'
                  : paired
                  ? 'Call and stream 1 MiB'
                  : 'Open this page with a browser ticket after the #',
            ),
          ),
          if (paired)
            TextButton(
              onPressed: running ? null : () => run(forget),
              child: const Text('Forget this pairing'),
            ),
          const SizedBox(height: 16),
          Expanded(child: SingleChildScrollView(child: SelectableText(log))),
        ],
      ),
    ),
  );
}
