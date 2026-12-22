//! A long-term key that signs without giving itself out.

use std::sync::Arc;

use crate::addr::{NodeKey, PeerId};
use crate::BoxFuture;

/// A device's long-term key as something that signs, rather than as bytes: in
/// a web page, a key the browser holds and never gives out (`WebKey`).
///
/// iroh connects only as a key whose bytes it is given, so no node can connect
/// *as* a key like that. A node built with one
/// ([`NodeBuilder::identity`](crate::NodeBuilder::identity)) connects as a key
/// it makes for itself, which is never written down, and shows each back end a
/// short-lived statement, signed by this one, that the other speaks for it.
pub trait Signer: Send + Sync + 'static {
    /// The public half: who the device is to every back end it pairs with.
    fn id(&self) -> PeerId;

    /// The Ed25519 signature over `message`. Every message Kuri Link asks to
    /// have signed starts with a string that says what it is for, so the
    /// signature means nothing anywhere else.
    fn sign<'a>(&'a self, message: &'a [u8]) -> BoxFuture<'a, Result<[u8; 64], SignError>>;
}

/// Why a [`Signer`] could not sign.
#[derive(Debug, Clone, thiserror::Error)]
#[error("signing: {0}")]
pub struct SignError(pub String);

impl Signer for NodeKey {
    fn id(&self) -> PeerId {
        self.public()
    }

    fn sign<'a>(&'a self, message: &'a [u8]) -> BoxFuture<'a, Result<[u8; 64], SignError>> {
        let signature = NodeKey::sign(self, message);
        Box::pin(async move { Ok(signature) })
    }
}

impl<S: Signer + ?Sized> Signer for Arc<S> {
    fn id(&self) -> PeerId {
        (**self).id()
    }

    fn sign<'a>(&'a self, message: &'a [u8]) -> BoxFuture<'a, Result<[u8; 64], SignError>> {
        (**self).sign(message)
    }
}
