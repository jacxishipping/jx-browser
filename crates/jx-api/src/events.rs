//! A tiny in-process event bus for WebSocket subscribers.
//!
//! API operations publish JSON events; each connected WebSocket peer holds a
//! receiver. Slow or closed peers are dropped rather than blocking a request.

use serde_json::Value;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Mutex;

/// Fan-out of JSON events to WebSocket subscribers.
pub struct EventBus {
    subscribers: Mutex<Vec<Sender<Value>>>,
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            subscribers: Mutex::new(Vec::new()),
        }
    }

    /// Register a new subscriber.
    pub fn subscribe(&self) -> Receiver<Value> {
        let (tx, rx) = mpsc::channel();
        self.subscribers.lock().unwrap().push(tx);
        rx
    }

    /// Publish an event to every live subscriber.
    pub fn publish(&self, event: Value) {
        let mut subs = self.subscribers.lock().unwrap();
        subs.retain(|tx| tx.send(event.clone()).is_ok());
    }

    /// Number of connected subscribers.
    pub fn subscriber_count(&self) -> usize {
        self.subscribers.lock().unwrap().len()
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
