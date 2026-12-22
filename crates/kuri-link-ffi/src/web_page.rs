//! A web page's own key: made and kept by its browser, which gives it to no
//! one. Anywhere else there is no such browser, and each of these says so.

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
mod browser {
    use std::time::Duration;

    use kuri_link::{Node, PeerAddr, Signer, Ticket, WebKey};

    use crate::LinkError;

    /// Where a new key is kept until it is paired.
    fn pairing(name: &str) -> String {
        format!("{name} (pairing)")
    }

    pub(crate) async fn pair(name: &str, ticket: &Ticket) -> Result<PeerAddr, LinkError> {
        // Always a new key: other code may have put one there, and hold it
        // elsewhere too. Kept once before the ticket is spent, so that a
        // browser that keeps nothing spends none.
        let key = WebKey::generate().await.map_err(LinkError::other)?;
        let provisional = pairing(name);
        key.keep(&provisional).await.map_err(LinkError::other)?;
        let node = Node::builder()
            .identity(key.clone())
            .bind()
            .await
            .map_err(LinkError::other)?;
        let paired = node.pair(ticket).await;
        node.shutdown().await;
        let kept = match &paired {
            Ok(_) => key.keep(name).await.map_err(LinkError::other),
            Err(_) => Ok(()),
        };
        let _ = WebKey::forget(&provisional).await;
        let addr = paired?;
        kept?;
        Ok(addr)
    }

    pub(crate) async fn start(name: &str, lasts: Option<u32>) -> Result<Node, LinkError> {
        let kept = WebKey::open(name).await.map_err(LinkError::other)?;
        let key = kept.ok_or_else(|| {
            LinkError::other(format!("the browser keeps no key as {name:?}: pair first"))
        })?;
        let mut builder = Node::builder().identity(key);
        if let Some(seconds) = lasts {
            builder = builder.statement_time(Duration::from_secs(seconds.into()));
        }
        builder.bind().await.map_err(LinkError::other)
    }

    pub(crate) async fn key_id(name: &str) -> Result<Option<String>, LinkError> {
        let kept = WebKey::open(name).await.map_err(LinkError::other)?;
        Ok(kept.map(|key| key.id().to_string()))
    }

    pub(crate) async fn forget(name: &str) -> Result<(), LinkError> {
        WebKey::forget(name).await.map_err(LinkError::other)
    }
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod browser {
    use kuri_link::{Node, PeerAddr, Ticket};

    use crate::LinkError;

    fn no_browser<T>() -> Result<T, LinkError> {
        Err(LinkError::other(
            "only a web page has a browser to keep its key; start this node with a key file",
        ))
    }

    pub(crate) async fn pair(_name: &str, _ticket: &Ticket) -> Result<PeerAddr, LinkError> {
        no_browser()
    }

    pub(crate) async fn start(_name: &str, _lasts: Option<u32>) -> Result<Node, LinkError> {
        no_browser()
    }

    pub(crate) async fn key_id(_name: &str) -> Result<Option<String>, LinkError> {
        no_browser()
    }

    pub(crate) async fn forget(_name: &str) -> Result<(), LinkError> {
        no_browser()
    }
}

pub(crate) use browser::{forget, key_id, pair, start};
