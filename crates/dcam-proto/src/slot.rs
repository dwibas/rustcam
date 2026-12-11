//! A one-slot "latest value wins" mailbox used between pipeline stages.
//!
//! Latency beats completeness for a webcam: if the decoder is slower than the
//! network, we drop old frames instead of queueing them. `Latest` also hands
//! the replaced value back so buffer pools keep working without allocating.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

struct Inner<T> {
    value: Option<T>,
    version: u64,
}

pub struct Latest<T> {
    inner: Mutex<Inner<T>>,
    cv: Condvar,
}

impl<T> Default for Latest<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Latest<T> {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                value: None,
                version: 0,
            }),
            cv: Condvar::new(),
        }
    }

    /// Store `value`, returning whatever it displaced (for buffer reuse).
    pub fn publish(&self, value: T) -> Option<T> {
        let mut inner = self.inner.lock().unwrap();
        inner.version = inner.version.wrapping_add(1);
        let old = inner.value.replace(value);
        drop(inner);
        self.cv.notify_all();
        old
    }

    /// Take the current value without waiting.
    pub fn take(&self) -> Option<T> {
        self.inner.lock().unwrap().value.take()
    }

    /// Block until a value newer than `seen` arrives, then take it.
    ///
    /// Returns `(new_version, value)`. `None` on timeout.
    pub fn take_newer(&self, seen: u64, timeout: Duration) -> Option<(u64, T)> {
        let deadline = Instant::now() + timeout;
        let mut inner = self.inner.lock().unwrap();
        loop {
            if inner.version != seen {
                if let Some(v) = inner.value.take() {
                    return Some((inner.version, v));
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (guard, _) = self
                .cv
                .wait_timeout(inner, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
        }
    }

    pub fn version(&self) -> u64 {
        self.inner.lock().unwrap().version
    }

    pub fn is_empty(&self) -> bool {
        self.inner.lock().unwrap().value.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn keeps_only_latest() {
        let slot = Latest::new();
        assert!(slot.publish(1).is_none());
        assert_eq!(slot.publish(2), Some(1));
        assert_eq!(slot.take(), Some(2));
        assert!(slot.take().is_none());
    }

    #[test]
    fn wakes_consumer() {
        let slot = Arc::new(Latest::new());
        let s2 = slot.clone();
        let seen = slot.version();
        let h = std::thread::spawn(move || s2.take_newer(seen, Duration::from_secs(2)));
        std::thread::sleep(Duration::from_millis(20));
        slot.publish("frame");
        let (v, val) = h.join().unwrap().expect("should receive");
        assert_eq!(val, "frame");
        assert_eq!(v, 1);
    }

    #[test]
    fn times_out_when_idle() {
        let slot: Latest<u8> = Latest::new();
        assert!(slot.take_newer(0, Duration::from_millis(20)).is_none());
    }
}
