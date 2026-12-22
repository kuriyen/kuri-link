//! What differs between a native runtime and a browser's.

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) use n0_future::time::{Instant, SystemTime};
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) use std::time::{Instant, SystemTime};

/// Runs `f`, which may block, off the async threads where there are any.
/// A browser has one thread, so there it runs on the spot.
pub(crate) fn spawn_blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> n0_future::task::JoinHandle<T> {
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    {
        tokio::task::spawn_blocking(f)
    }
    #[cfg(all(target_family = "wasm", target_os = "unknown"))]
    {
        n0_future::task::spawn(async move { f() })
    }
}
