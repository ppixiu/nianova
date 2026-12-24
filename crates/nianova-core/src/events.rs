//! Lightweight publish-subscribe event bus for core state notifications.

use std::sync::Arc;

use parking_lot::Mutex;

use crate::settings::ThemeId;

/// Domain event published by core services and consumed by UI or observers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreEvent {
    ExtensionsChanged,
    HotkeysChanged,
    ThemeChanged(ThemeId),
    IndexStatusChanged,
    SettingsChanged,
    StatusMessage(String),
    CommandExecuted { command_id: String },
}

/// Token returned by [`EventBus::subscribe`] for later removal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SubscriptionId(u64);

type SharedListener = Arc<dyn Fn(&CoreEvent) + Send + Sync>;

#[derive(Default)]
struct EventBusInner {
    next_id: u64,
    listeners: Vec<(SubscriptionId, SharedListener)>,
}

/// Thread-safe event bus that releases its lock before invoking subscribers.
#[derive(Clone, Default)]
pub struct EventBus {
    inner: Arc<Mutex<EventBusInner>>,
}

impl EventBus {
    /// Creates an empty event bus.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a subscriber callback and returns its [`SubscriptionId`].
    pub fn subscribe<F>(&self, listener: F) -> SubscriptionId
    where
        F: Fn(&CoreEvent) + Send + Sync + 'static,
    {
        let mut inner = self.inner.lock();
        let id = SubscriptionId(inner.next_id);
        inner.next_id = inner.next_id.wrapping_add(1);
        inner.listeners.push((id, Arc::new(listener)));
        id
    }

    /// Removes a previously registered subscriber, returning `true` if it existed.
    pub fn unsubscribe(&self, id: SubscriptionId) -> bool {
        let mut inner = self.inner.lock();
        let before = inner.listeners.len();
        inner
            .listeners
            .retain(|(existing_id, _)| *existing_id != id);
        inner.listeners.len() != before
    }

    /// Publishes an event to all currently subscribed listeners.
    pub fn publish(&self, event: &CoreEvent) {
        let snapshot: Vec<SharedListener> = self
            .inner
            .lock()
            .listeners
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        for listener in snapshot {
            listener(event);
        }
    }
}
