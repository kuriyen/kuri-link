//! How many `open` streams run at once on a connection, so that calls always
//! have room beside them.
//!
//! QUIC limits how many streams a connection carries at once, and makes the
//! next one wait until another ends. A call is a stream that ends soon; an
//! `open` stream may last for days, and enough of them would leave calls
//! waiting for as long. So the streams that are open are counted here, where
//! one too many waits its turn, and QUIC's limit is set to leave calls room of
//! their own.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use iroh::endpoint::{Connection, VarInt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// How many `open` streams run at once on a device's connection, unless the
/// application says otherwise.
pub(crate) const PER_DEVICE: u32 = 100;

/// The same for a back end's connection to its gateway, which carries the
/// streams of every device.
pub(crate) const PER_GATEWAY: u32 = 1000;

/// How many calls a connection has room for at least, however few streams it
/// runs: QUIC's own default.
const CALLS: u32 = 100;

/// QUIC's limit on a connection that runs `most` streams at once: room for
/// those, for as many that wait their turn, and for as many calls.
///
/// The other end hears of room that came free only once it is more than an
/// eighth of the limit, so that much may be missing at any time.
pub(crate) fn stream_limit(most: u32) -> VarInt {
    let most = most.max(1);
    let room = 2 * u64::from(most) + u64::from(most.max(CALLS));
    (room * 8 / 7 + 1)
        .try_into()
        .expect("far below what QUIC can count")
}

/// The places for `open` streams on one connection.
pub(crate) struct Places {
    free: Arc<Semaphore>,
    most: u32,
    /// Whether QUIC's limit was set to [`stream_limit`].
    raised: AtomicBool,
    /// Whether the log says that the places ran out.
    told: AtomicBool,
}

/// One stream's place, free again once dropped.
pub(crate) type Place = OwnedSemaphorePermit;

impl Places {
    /// `most` places, and at least one.
    pub(crate) fn new(most: u32) -> Places {
        let most = most.max(1);
        let permits = usize::try_from(most).unwrap_or(usize::MAX);
        Places {
            free: Arc::new(Semaphore::new(permits.min(Semaphore::MAX_PERMITS))),
            most,
            raised: AtomicBool::new(false),
            told: AtomicBool::new(false),
        }
    }

    /// Lets the peer on `conn` make as many requests at once as there is room
    /// for. Called once one was let in: until then it is a stranger, and has
    /// no more than QUIC's own 100.
    pub(crate) fn let_in(&self, conn: &Connection) {
        if !self.raised.swap(true, Ordering::Relaxed) {
            conn.set_max_concurrent_bi_streams(stream_limit(self.most));
        }
    }

    /// Waits for a place.
    pub(crate) async fn take(&self) -> Place {
        if self.free.available_permits() == 0 && !self.told.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                most = self.most,
                "a connection has as many streams open as may be at once, and more wait their \
                 turn; NodeBuilder::max_streams sets how many"
            );
        }
        self.free
            .clone()
            .acquire_owned()
            .await
            .expect("never closed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_other_end_has_not_heard_of_leaves_room_enough() {
        for most in [0, 1, 100, 1000, u32::MAX] {
            let limit = stream_limit(most).into_inner();
            let streams = u64::from(most.max(1));
            let room = 2 * streams + streams.max(100);
            assert!(limit - limit / 8 >= room, "{most}: {limit}");
        }
    }
}
