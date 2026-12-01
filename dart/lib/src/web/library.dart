// On a native platform there is no web library to load: an app loads its
// native library with `ExternalLibrary.open` instead.

import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart'
    show ExternalLibrary;

/// Loads Kuri Link's WebAssembly build in a web page, for [KuriLinkLib.init].
/// Only a web build has one; elsewhere this throws [UnsupportedError].
Future<ExternalLibrary> loadWebLibrary({String root = 'pkg/kuri_link_ffi'}) =>
    throw UnsupportedError('only a web page loads the WebAssembly build');
