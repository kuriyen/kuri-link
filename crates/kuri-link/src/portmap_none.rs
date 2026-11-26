//! A browser cannot ask a router to forward a port: it has no sockets of
//! its own. A node there never has a [`PortMapper`].

use std::net::SocketAddrV4;

use n0_future::time::Instant;

pub(crate) use crate::ip::{is_global, is_public};

/// Never constructed in a browser.
#[derive(Debug)]
pub(crate) enum PortMapper {}

impl PortMapper {
    pub(crate) async fn settled(&self, _deadline: Instant) -> Result<SocketAddrV4, String> {
        match *self {}
    }

    pub(crate) async fn release(self) {
        match self {}
    }
}
