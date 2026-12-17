//! One tunnel adapter at a time.
//!
//! spora-vpn makes the Windows adapter under one fixed name and GUID (so
//! Windows keeps one interface profile for it), and the name is exclusive: a
//! second cannot be made while the first is still there. The UI's Stop
//! drops a Connect's stream and its Connect at once, so the stopped
//! session's task lets its adapter go a moment after the new session's task
//! has started; the new one's setup would then fail. So a Connect takes the
//! [`AdapterSlot`] before it makes its adapter and gives it back only once
//! that adapter is gone ([`Held`]): the next Connect waits for that.

use std::sync::Arc;
use std::time::{Duration, Instant};

use log::warn;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// How often [`Held::close`] looks again whether the adapter's other holders
/// have let it go.
const RECHECK: Duration = Duration::from_millis(10);

/// The service's one place for a tunnel adapter.
pub struct AdapterSlot(Arc<Semaphore>);

/// The slot, taken: dropped, the next Connect may make its adapter.
pub struct Slot {
    _permit: OwnedSemaphorePermit,
}

impl AdapterSlot {
    pub fn new() -> Self {
        Self(Arc::new(Semaphore::new(1)))
    }

    /// The slot, once the last adapter is gone; `None` if it is still
    /// there after `bound` (its teardown is stuck: the caller makes its own
    /// adapter anyway, and the setup says whether it could).
    pub async fn take(&self, bound: Duration) -> Option<Slot> {
        tokio::time::timeout(bound, self.0.clone().acquire_owned())
            .await
            .ok()?
            .ok()
            .map(|p| Slot { _permit: p })
    }
}

/// An adapter (spora-vpn's session, whose drop removes it) in the slot it
/// was made in. Dropped, the adapter goes before the slot: fields drop in
/// order. [`Held::close`] also waits for the adapter's other holders.
pub struct Held<T: Send + Sync + 'static> {
    adapter: Option<Arc<T>>,
    _slot: Option<Slot>,
}

impl<T: Send + Sync + 'static> Held<T> {
    /// `slot` is `None` when [`AdapterSlot::take`] gave up waiting.
    pub fn new(adapter: Arc<T>, slot: Option<Slot>) -> Self {
        Self {
            adapter: Some(adapter),
            _slot: slot,
        }
    }

    pub fn get(&self) -> &Arc<T> {
        self.adapter.as_ref().expect("held until closed")
    }

    /// Let the adapter go, then the slot. spora-vpn's MTU and reconnect
    /// hooks hold the session for a moment while they apply a change; this
    /// waits up to `bound` for them to let go, so that the adapter goes here
    /// (off the async threads: that undoes the host's changes and removes
    /// it), and the slot only after it. A holder that keeps it longer than
    /// `bound` removes it when it lets go, and the slot is given back
    /// meanwhile.
    pub async fn close(mut self, bound: Duration) {
        let Some(mut adapter) = self.adapter.take() else {
            return;
        };
        let deadline = Instant::now() + bound;
        let alone = loop {
            match Arc::try_unwrap(adapter) {
                Ok(alone) => break Some(alone),
                Err(shared) if Instant::now() < deadline => {
                    adapter = shared;
                    tokio::time::sleep(RECHECK).await;
                }
                Err(_) => {
                    warn!("the tunnel adapter is still held after {bound:?}; freeing its slot");
                    break None;
                }
            }
        };
        if let Some(alone) = alone {
            let _ = tokio::task::spawn_blocking(move || drop(alone)).await;
        }
        // `self` drops here with the slot.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Stands in for spora-vpn's session: its drop takes a while (undoing
    /// routes, removing the adapter) and says when it has finished.
    struct Adapter(Arc<AtomicBool>);

    impl Drop for Adapter {
        fn drop(&mut self) {
            std::thread::sleep(Duration::from_millis(50));
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn adapter() -> (Arc<Adapter>, Arc<AtomicBool>) {
        let gone = Arc::new(AtomicBool::new(false));
        (Arc::new(Adapter(gone.clone())), gone)
    }

    /// Stop then Connect: the new session's adapter waits until the old
    /// one is gone, even while a hook of the old session still held it
    /// when its task let it go.
    #[tokio::test]
    async fn the_next_adapter_waits_until_the_last_is_gone() {
        let slots = AdapterSlot::new();
        let (a, gone) = adapter();
        let held = Held::new(a, slots.take(Duration::from_secs(1)).await);
        let hook = held.get().clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(hook);
        });
        tokio::spawn(held.close(Duration::from_secs(5)));
        let next = slots.take(Duration::from_secs(5)).await;
        assert!(next.is_some(), "the slot never came back");
        assert!(
            gone.load(Ordering::SeqCst),
            "the slot came back before the adapter was gone"
        );
    }

    /// A task that ends without closing (an early return, the runtime
    /// stopping) still lets the adapter go before the slot.
    #[tokio::test]
    async fn dropped_the_adapter_goes_before_the_slot() {
        let slots = AdapterSlot::new();
        let (a, gone) = adapter();
        let held = Held::new(a, slots.take(Duration::from_secs(1)).await);
        drop(held);
        assert!(gone.load(Ordering::SeqCst));
        assert!(slots.take(Duration::from_millis(10)).await.is_some());
    }

    /// An adapter that never goes holds the next one up only for the bound.
    #[tokio::test]
    async fn the_wait_is_bounded() {
        let slots = AdapterSlot::new();
        let (a, _) = adapter();
        let _held = Held::new(a, slots.take(Duration::from_secs(1)).await);
        let started = Instant::now();
        assert!(slots.take(Duration::from_millis(100)).await.is_none());
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
