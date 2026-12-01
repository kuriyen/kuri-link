// The web half of `library.dart`, chosen by a conditional export.

import 'dart:js_interop';
import 'dart:js_interop_unsafe';

// The web build's own type: the one `KuriLinkLib.init` takes in a web page.
// ignore: implementation_imports
import 'package:flutter_rust_bridge/src/platform_types/_web.dart'
    show ExternalLibrary;

/// Loads Kuri Link's WebAssembly build in a web page, for [KuriLinkLib.init].
///
/// `root` is where the build's two files are served, relative to the page:
/// `<root>.js`, the ES module `wasm-bindgen --target web` writes, and
/// `<root>_bg.wasm`. The module is imported as a script of the page's own
/// origin, and the bindings find its exports under `window.wasm_bindgen`, so
/// a Content-Security-Policy of `script-src 'self' 'wasm-unsafe-eval'` is
/// enough: nothing here evaluates text as code.
Future<ExternalLibrary> loadWebLibrary({
  String root = 'pkg/kuri_link_ffi',
}) async {
  final base = Uri.base;
  final module = await importModule(
    base.resolve('$root.js').toString().toJS,
  ).toDart;
  final init = module.getProperty<JSFunction>('default'.toJS);
  final options = JSObject()
    ..setProperty(
      'module_or_path'.toJS,
      base.resolve('${root}_bg.wasm').toString().toJS,
    );
  await (init.callAsFunction(null, options) as JSPromise).toDart;
  globalContext.setProperty('wasm_bindgen'.toJS, module);
  return ExternalLibrary(debugInfo: 'web build at $root');
}
