//! A long-term key that a browser keeps for a web page and gives to no one.
//!
//! WebCrypto makes the key inside the browser, not extractable: the browser
//! signs with it and never says its bytes, to the page neither. IndexedDB
//! keeps it, as the key itself and not as bytes, so the page has it again
//! after a reload.
//!
//! Any code that runs in the page can have it sign, as the page itself can.
//! What such code cannot do is take the key away to sign elsewhere, or later.

use js_sys::{Array, Error as JsError, Function, Object, Reflect, Uint8Array};
use tokio::sync::{mpsc, oneshot};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{
    Crypto, CryptoKey, Event, IdbDatabase, IdbFactory, IdbRequest, IdbTransaction,
    IdbTransactionMode, SubtleCrypto,
};

use crate::addr::PeerId;
use crate::signer::{SignError, Signer};
use crate::BoxFuture;

const ALGORITHM: &str = "Ed25519";
/// The page's database, which may hold several keys by their names.
const DATABASE: &str = "kuri-link";
const KEYS: &str = "keys";

/// A long-term key that the browser keeps: a web page's [`Signer`]. For the
/// `wasm32-unknown-unknown` target only.
///
/// ```ignore
/// let key = match WebKey::open("setup").await? {
///     Some(key) => key,
///     None => {
///         let key = WebKey::generate().await?;
///         let node = Node::builder().identity(key.clone()).bind().await?;
///         node.pair(&ticket).await?;
///         key.keep("setup").await?;
///         key
///     }
/// };
/// ```
///
/// It takes a browser with Ed25519 in WebCrypto, and a page the browser trusts
/// with keys: one on `https://`, or on `localhost`. Each origin has keys of
/// its own. The browser drops them with the rest of a site's data, by its
/// person's hand or, unless the page was granted persistent storage, when it
/// runs out of room; the device is then unpaired in all but name, and pairs
/// anew.
///
/// Make a new key for each pairing, as above. Never pair one that was already
/// there: other code may have put it there, and hold it elsewhere too.
#[derive(Debug, Clone)]
pub struct WebKey {
    id: PeerId,
    /// To the task that holds the browser's key: it belongs to the thread it
    /// was made on, and a [`Signer`] to any.
    jobs: mpsc::UnboundedSender<Job>,
}

enum Job {
    Sign(Vec<u8>, oneshot::Sender<Result<[u8; 64], SignError>>),
    Keep(String, oneshot::Sender<Result<(), WebKeyError>>),
}

/// Why the browser did not make, keep or give back a key. More cases may come,
/// so a `match` on it needs a wildcard arm.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum WebKeyError {
    /// The browser makes no such key for this page.
    #[error(
        "this browser makes no Ed25519 key for this page; it takes a current browser, and a \
         page on https:// or on localhost: {0}"
    )]
    Unsupported(String),
    /// The browser's storage failed: it is full, say, or off in this window.
    #[error("the browser's storage: {0}")]
    Storage(String),
}

impl WebKey {
    /// Makes a new key. It is gone with the page unless it is
    /// [kept](WebKey::keep).
    pub async fn generate() -> Result<WebKey, WebKeyError> {
        let unsupported = |e: JsValue| WebKeyError::Unsupported(text(&e));
        let usages = Array::of2(&"sign".into(), &"verify".into());
        let extractable = false;
        let made = subtle()?
            .generate_key_with_str(ALGORITHM, extractable, &usages)
            .map_err(unsupported)?;
        let pair = JsFuture::from(made).await.map_err(unsupported)?;
        let private = crypto_key(&pair, "privateKey").map_err(unsupported)?;
        let public = crypto_key(&pair, "publicKey").map_err(unsupported)?;
        let exported = subtle()?.export_key("raw", &public).map_err(unsupported)?;
        let raw = JsFuture::from(exported).await.map_err(unsupported)?;
        let id = peer_id(&Uint8Array::new(&raw))
            .ok_or_else(|| WebKeyError::Unsupported("its public key does not read".into()))?;
        // A browser that ignored it would keep nothing to itself.
        if private.extractable() {
            return Err(WebKeyError::Unsupported("it would give the key out".into()));
        }
        Ok(WebKey::holding(id, private))
    }

    /// Keeps the key in this origin's storage as `name`, in place of any that
    /// was there.
    pub async fn keep(&self, name: &str) -> Result<(), WebKeyError> {
        let (done, kept) = oneshot::channel();
        let gone = || WebKeyError::Storage("the task that holds the key is gone".into());
        self.jobs
            .send(Job::Keep(name.to_owned(), done))
            .map_err(|_| gone())?;
        kept.await.map_err(|_| gone())?
    }

    /// The key kept as `name`, or `None` if there is none.
    pub async fn open(name: &str) -> Result<Option<WebKey>, WebKeyError> {
        let storage = |e: JsValue| WebKeyError::Storage(text(&e));
        let db = Database::open().await?;
        let (_, keys) = db.keys(IdbTransactionMode::Readonly)?;
        let kept = done(&keys.get(&name.into()).map_err(storage)?).await?;
        if kept.is_undefined() {
            return Ok(None);
        }
        let private = crypto_key(&kept, "key").map_err(storage)?;
        let id = Reflect::get(&kept, &"id".into()).map_err(storage)?;
        let id = id.dyn_ref::<Uint8Array>().and_then(peer_id);
        match id {
            Some(id) if !private.extractable() => Ok(Some(WebKey::holding(id, private))),
            _ => Err(WebKeyError::Storage(format!(
                "what is kept as {name:?} is not a key made here"
            ))),
        }
    }

    /// Removes the key kept as `name`, if there is one. What still holds it
    /// goes on signing until the page is gone. The back ends it paired with
    /// admit it until it is unpaired there.
    pub async fn forget(name: &str) -> Result<(), WebKeyError> {
        let db = Database::open().await?;
        let (transaction, keys) = db.keys(IdbTransactionMode::Readwrite)?;
        keys.delete(&name.into())
            .map_err(|e| WebKeyError::Storage(text(&e)))?;
        committed(&transaction).await
    }

    /// Starts the task that holds `private`, until the last clone is gone.
    fn holding(id: PeerId, private: CryptoKey) -> WebKey {
        let (jobs, mut todo) = mpsc::unbounded_channel();
        spawn_local(async move {
            while let Some(job) = todo.recv().await {
                // Whoever asked may be gone.
                match job {
                    Job::Sign(message, done) => {
                        let _ = done.send(sign(&private, &message).await);
                    }
                    Job::Keep(name, done) => {
                        let _ = done.send(keep(&id, &private, &name).await);
                    }
                }
            }
        });
        WebKey { id, jobs }
    }
}

impl Signer for WebKey {
    fn id(&self) -> PeerId {
        self.id
    }

    fn sign<'a>(&'a self, message: &'a [u8]) -> BoxFuture<'a, Result<[u8; 64], SignError>> {
        let (done, signed) = oneshot::channel();
        let gone = || SignError("the task that holds the key is gone".into());
        let asked = self.jobs.send(Job::Sign(message.to_vec(), done));
        let asked = asked.map_err(|_| gone());
        Box::pin(async move {
            asked?;
            signed.await.map_err(|_| gone())?
        })
    }
}

async fn sign(private: &CryptoKey, message: &[u8]) -> Result<[u8; 64], SignError> {
    let failed = |e: JsValue| SignError(text(&e));
    let signing = subtle()
        .map_err(|e| SignError(e.to_string()))?
        .sign_with_str_and_u8_array(ALGORITHM, private, message)
        .map_err(failed)?;
    let signature = JsFuture::from(signing).await.map_err(failed)?;
    Uint8Array::new(&signature)
        .to_vec()
        .try_into()
        .map_err(|_| SignError("a signature is 64 bytes".into()))
}

async fn keep(id: &PeerId, private: &CryptoKey, name: &str) -> Result<(), WebKeyError> {
    let storage = |e: JsValue| WebKeyError::Storage(text(&e));
    let kept = Object::new();
    let public = Uint8Array::from(id.as_bytes().as_slice());
    Reflect::set(&kept, &"id".into(), &public).map_err(storage)?;
    Reflect::set(&kept, &"key".into(), private).map_err(storage)?;
    let db = Database::open().await?;
    let (transaction, keys) = db.keys(IdbTransactionMode::Readwrite)?;
    keys.put_with_key(&kept, &name.into()).map_err(storage)?;
    committed(&transaction).await
}

fn subtle() -> Result<SubtleCrypto, WebKeyError> {
    let crypto = global("crypto").map(JsCast::unchecked_into::<Crypto>);
    let subtle = crypto
        .as_ref()
        .and_then(|crypto| Reflect::get(crypto, &"subtle".into()).ok())
        .filter(|subtle| !subtle.is_undefined());
    subtle
        .map(JsCast::unchecked_into)
        .ok_or_else(|| WebKeyError::Unsupported("it has no WebCrypto here".into()))
}

/// What a page and a worker both have as `name`.
fn global(name: &str) -> Option<JsValue> {
    Reflect::get(&js_sys::global(), &name.into())
        .ok()
        .filter(|value| !value.is_undefined() && !value.is_null())
}

fn crypto_key(of: &JsValue, name: &str) -> Result<CryptoKey, JsValue> {
    Reflect::get(of, &name.into())?.dyn_into()
}

fn peer_id(raw: &Uint8Array) -> Option<PeerId> {
    let raw: [u8; 32] = raw.to_vec().try_into().ok()?;
    PeerId::from_bytes(&raw).ok()
}

/// What `thrown` says, which is an error by its name and message.
fn text(thrown: &JsValue) -> String {
    match thrown.dyn_ref::<JsError>() {
        Some(e) => format!("{}: {}", e.name(), e.message()),
        None => format!("{thrown:?}"),
    }
}

/// The page's database, closed when it is dropped: an open one would keep the
/// page from deleting it.
struct Database(IdbDatabase);

impl Drop for Database {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl Database {
    async fn open() -> Result<Database, WebKeyError> {
        let storage = |e: JsValue| WebKeyError::Storage(text(&e));
        let factory: IdbFactory = global("indexedDB")
            .ok_or_else(|| WebKeyError::Storage("it has no IndexedDB here".into()))?
            .unchecked_into();
        let opening = factory.open_with_u32(DATABASE, 1).map_err(storage)?;
        // Only while the database is new.
        let making = opening.clone();
        let make = Closure::once_into_js(move || {
            if let Ok(db) = making.result() {
                // A failure aborts the opening, which then says so.
                let _ = db.unchecked_into::<IdbDatabase>().create_object_store(KEYS);
            }
        });
        opening.set_onupgradeneeded(Some(make.unchecked_ref()));
        Ok(Database(done(&opening).await?.unchecked_into()))
    }

    fn keys(
        &self,
        mode: IdbTransactionMode,
    ) -> Result<(IdbTransaction, web_sys::IdbObjectStore), WebKeyError> {
        let storage = |e: JsValue| WebKeyError::Storage(text(&e));
        let transaction = self
            .0
            .transaction_with_str_and_mode(KEYS, mode)
            .map_err(storage)?;
        let keys = transaction.object_store(KEYS).map_err(storage)?;
        Ok((transaction, keys))
    }
}

/// A function that finishes the future beside it with the name of the first
/// event it is called for.
fn event() -> (JsValue, oneshot::Receiver<String>) {
    let (tell, told) = oneshot::channel();
    let tell = Closure::once_into_js(move |event: Event| {
        let _ = tell.send(event.type_());
    });
    (tell, told)
}

/// The result of `request` once there is one.
async fn done(request: &IdbRequest) -> Result<JsValue, WebKeyError> {
    let storage = |e: JsValue| WebKeyError::Storage(text(&e));
    let (tell, told) = event();
    let tell: &Function = tell.unchecked_ref();
    request.set_onsuccess(Some(tell));
    request.set_onerror(Some(tell));
    let _ = told.await;
    match request.error().map_err(storage)? {
        Some(e) => Err(storage(e.into())),
        None => request.result().map_err(storage),
    }
}

/// Waits until what `transaction` changed is stored.
async fn committed(transaction: &IdbTransaction) -> Result<(), WebKeyError> {
    let (tell, told) = event();
    let tell: &Function = tell.unchecked_ref();
    transaction.set_oncomplete(Some(tell));
    transaction.set_onabort(Some(tell));
    match told.await.as_deref() {
        Ok("complete") => Ok(()),
        _ => Err(WebKeyError::Storage(match transaction.error() {
            Some(e) => text(&e.into()),
            None => "the change was undone".into(),
        })),
    }
}
