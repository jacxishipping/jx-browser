//! A tiny in-process event bus for WebSocket subscribers.
//!
//! API operations publish JSON events; each connected WebSocket peer holds a
//! receiver. Slow or closed peers are dropped rather than blocking a request.

use serde_json::Value;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::Mutex;

/// Fan-out of JSON events to WebSocket subscribers.
/// Per-subscriber queue bound. A slow WebSocket consumer is dropped
/// rather than buffering events without limit.
const SUBSCRIBER_QUEUE: usize = 256;

pub struct EventBus {
    subscribers: Mutex<Vec<SyncSender<Value>>>,
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            subscribers: Mutex::new(Vec::new()),
        }
    }

    /// Register a new subscriber.
    pub fn subscribe(&self) -> Receiver<Value> {
        let (tx, rx) = mpsc::sync_channel(SUBSCRIBER_QUEUE);
        self.subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tx);
        rx
    }

    /// Publish an event to every live subscriber. Subscribers whose queue
    /// is full (not reading) or closed are dropped.
    pub fn publish(&self, event: Value) {
        let mut subs = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        subs.retain(|tx| match tx.try_send(event.clone()) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => false,
        });
    }

    /// Number of connected subscribers.
    pub fn subscriber_count(&self) -> usize {
        self.subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn delivers_to_all_live_subscribers_and_drops_dead_ones() {
        let bus = EventBus::new();
        let a = bus.subscribe();
        let b = bus.subscribe();
        assert_eq!(bus.subscriber_count(), 2);
        bus.publish(json!({"event": "session.created"}));
        assert_eq!(a.recv().unwrap()["event"], "session.created");
        assert_eq!(b.recv().unwrap()["event"], "session.created");

        drop(a);
        bus.publish(json!({"event": "second"}));
        assert_eq!(b.recv().unwrap()["event"], "second");
        assert_eq!(bus.subscriber_count(), 1, "dead subscriber pruned");
    }
}
