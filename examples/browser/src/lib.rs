//! Kuri Link in a web page. A page cannot send UDP, so it reaches its back end
//! through a relay only, and it pairs with a browser ticket: one with a
//! temporary key, which the relay carries while the ticket is live.
//!
//! The order matters. A relay that carries only paired keys refuses a node
//! bound to it before its key is paired. So the page pairs first, with a node
//! that only holds its key ([`pair`]), and binds its node to the relay after
//! ([`connect`]). The page keeps the key and the back end's address in between,
//! wherever it chooses; this example keeps them in memory.
//!
//! Built for `wasm32-unknown-unknown` and loaded through `wasm-bindgen`'s glue;
//! see `README.md`.

use std::cell::RefCell;
use std::rc::Rc;
use std::str::FromStr;

use js_sys::{Array, Promise};
use kuri_link::{Client, Node, NodeKey, PeerAddr, Relays, Ticket, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::future_to_promise;

fn js(e: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&e.to_string())
}

#[wasm_bindgen(start)]
pub fn start() {
    console_error_panic_hook::set_once();
}

/// A new long-term key for this page, as 64 hex digits. It is the page's
/// identity to every back end it pairs with: keep it as a secret.
#[wasm_bindgen(js_name = newKey)]
pub fn new_key() -> String {
    NodeKey::generate()
        .to_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn key_from_hex(hex: &str) -> Result<NodeKey, JsValue> {
    let hex = hex.trim().as_bytes();
    if hex.len() != 64 {
        return Err(js("a key is 64 hex digits"));
    }
    let mut bytes = [0u8; 32];
    for (byte, pair) in bytes.iter_mut().zip(hex.chunks(2)) {
        let text = std::str::from_utf8(pair).map_err(js)?;
        *byte = u8::from_str_radix(text, 16).map_err(js)?;
    }
    Ok(NodeKey::from_bytes(&bytes))
}

/// Redeems a browser ticket for `key` and resolves to the back end's
/// address, as text to keep and pass to [`connect`].
///
/// The node built here binds to no relay: pairing needs only its key, to sign
/// with. [`Node::pair`] reaches the back end through a second, short-lived
/// node bound to the ticket's temporary key and relays.
#[wasm_bindgen]
pub async fn pair(key: String, ticket: String) -> Result<String, JsValue> {
    let ticket = Ticket::from_str(&ticket).map_err(js)?;
    if ticket.key.is_none() {
        return Err(js(
            "this ticket cannot be redeemed through a relay; ask for a browser ticket",
        ));
    }
    if ticket.addr.relays.is_empty() {
        return Err(js(
            "the ticket names no relay, and a page has no other way in",
        ));
    }
    let node = Node::builder()
        .secret_key(key_from_hex(&key)?)
        .bind()
        .await
        .map_err(js)?;
    let paired = node.pair(&ticket).await;
    node.shutdown().await;
    Ok(paired.map_err(js)?.to_string())
}

/// Binds this page's node to the relays in `back_end`, an address [`pair`]
/// returned, and opens `app` on it. Call it after pairing: the relay carries
/// a key only once it is paired, and asks when the node connects.
#[wasm_bindgen]
pub async fn connect(key: String, back_end: String, app: String) -> Result<Session, JsValue> {
    let addr = PeerAddr::from_str(&back_end).map_err(js)?;
    if addr.relays.is_empty() {
        return Err(js(
            "the address names no relay, and a page has no other way in",
        ));
    }
    let node = Node::builder()
        .secret_key(key_from_hex(&key)?)
        .relays(Relays::Custom(addr.relays.iter().cloned().collect()))
        .bind()
        .await
        .map_err(js)?;
    let client = match node.connect(addr, &app).await {
        Ok(client) => client,
        Err(e) => {
            node.shutdown().await;
            return Err(js(e));
        }
    };
    Ok(Session(Rc::new(RefCell::new(Some(Open { node, client })))))
}

struct Open {
    node: Node,
    client: Client,
}

/// An app opened on a paired back end.
#[wasm_bindgen]
pub struct Session(Rc<RefCell<Option<Open>>>);

impl Session {
    fn client(&self) -> Result<Client, JsValue> {
        self.0
            .borrow()
            .as_ref()
            .map(|open| open.client.clone())
            .ok_or_else(|| js("the session is closed"))
    }
}

#[wasm_bindgen]
impl Session {
    /// This page's key, as the back end knows it.
    pub fn id(&self) -> Result<String, JsValue> {
        let open = self.0.borrow();
        let open = open.as_ref().ok_or_else(|| js("the session is closed"))?;
        Ok(open.node.id().to_string())
    }

    /// The path Kuri Link reports for the connection, for display.
    pub fn path(&self) -> Result<String, JsValue> {
        Ok(format!("{:?}", self.client()?.path()))
    }

    /// Calls the example back end's `echo` with `text`.
    pub fn echo(&self, text: String) -> Promise {
        let client = self.client();
        future_to_promise(async move {
            match client?.call("echo", Value::Text(text)).await.map_err(js)? {
                Value::Text(t) => Ok(JsValue::from_str(&t)),
                other => Err(js(format!("unexpected reply {other:?}"))),
            }
        })
    }

    /// Streams `bytes` bytes to the example back end's `upper`, which sends
    /// them back upper-cased once it has them all. Resolves to the
    /// milliseconds until all were sent and until all came back.
    pub fn upper(&self, bytes: f64) -> Promise {
        let client = self.client();
        future_to_promise(async move {
            let want = bytes as u64;
            let start = js_sys::Date::now();
            let mut io = client?.open("upper", Value::Null).await.map_err(js)?;
            let chunk = vec![b'k'; 64 * 1024];
            let mut left = want;
            while left > 0 {
                let n = left.min(chunk.len() as u64) as usize;
                io.send.write_all(&chunk[..n]).await.map_err(js)?;
                left -= n as u64;
            }
            io.send.shutdown().await.map_err(js)?;
            let sent = js_sys::Date::now() - start;
            let mut buf = vec![0u8; 64 * 1024];
            let mut got = 0u64;
            loop {
                let n = io.recv.read(&mut buf).await.map_err(js)?;
                if n == 0 {
                    break;
                }
                if buf[..n].iter().any(|&b| b != b'K') {
                    return Err(js("the stream came back changed"));
                }
                got += n as u64;
            }
            if got != want {
                return Err(js(format!("got {got} bytes back of {want}")));
            }
            let done = js_sys::Date::now() - start;
            Ok(Array::of2(&sent.into(), &done.into()).into())
        })
    }

    /// Shuts the page's node down.
    pub fn close(&self) -> Promise {
        let open = self.0.borrow_mut().take();
        future_to_promise(async move {
            if let Some(open) = open {
                drop(open.client);
                open.node.shutdown().await;
            }
            Ok(JsValue::UNDEFINED)
        })
    }
}
