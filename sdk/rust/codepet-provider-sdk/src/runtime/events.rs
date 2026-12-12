use crate::generated::{ProtocolError, ProtocolEvent, ProviderWireMessage, TurnOutputDeltaEvent};
use crate::message::{codec::serialized_size, error};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};
use tokio::sync::Notify;

const MAX_QUEUED_BATCHES: usize = 256;
const MAX_EVENT_BYTES: usize = 256 * 1024 * 1024;
const MAX_SINGLE_EVENT_BYTES: usize = 128 * 1024 * 1024;
/// Keeps coalesced output deltas safely below the 64 KiB small-lane boundary.
const MAX_COALESCED_DELTA_BYTES: usize = 32 * 1024;

/// Publishes typed Provider notifications without exposing stdout or JSON-RPC framing.
pub trait ProviderEventSink: Send + Sync + 'static {
    /// Invoke a pluginToHost method over this same process connection.
    fn request_host<'a>(
        &'a self,
        _method: crate::ProtocolMethod,
        _params: serde_json::Value,
    ) -> crate::ProtocolFuture<'a, serde_json::Value> {
        Box::pin(async { Err(error("Host RPC is unavailable in this event sink")) })
    }

    fn publish(&self, event: ProtocolEvent) -> Result<(), ProtocolError>;

    /// Ordered batch. The stdio sink admits the complete batch or none of it.
    /// Custom sinks may retain sequential publication semantics.
    fn publish_batch(&self, events: Vec<ProtocolEvent>) -> Result<(), ProtocolError> {
        events.into_iter().try_for_each(|event| self.publish(event))
    }
}

impl<F> ProviderEventSink for F
where
    F: Fn(ProtocolEvent) -> Result<(), ProtocolError> + Send + Sync + 'static,
{
    fn publish(&self, event: ProtocolEvent) -> Result<(), ProtocolError> {
        self(event)
    }
}

pub(super) struct EventPermit {
    inner: Arc<QueueInner>,
    bytes: usize,
}

impl Drop for EventPermit {
    fn drop(&mut self) {
        if self.bytes == 0 {
            return;
        }
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.used_bytes = state.used_bytes.saturating_sub(self.bytes);
    }
}

pub(super) type QueuedEvent = Vec<(ProviderWireMessage, EventPermit)>;

struct QueuedBatch {
    items: Vec<(ProviderWireMessage, usize)>,
    total_bytes: usize,
    pure_delta: bool,
}

#[derive(Default)]
struct QueueState {
    batches: VecDeque<QueuedBatch>,
    used_bytes: usize,
    sender_closed: bool,
    dropped_deltas: u64,
}

struct QueueInner {
    state: Mutex<QueueState>,
    notify: Notify,
    closed: Arc<AtomicBool>,
}

struct QueuedEvents {
    inner: Arc<QueueInner>,
}

impl Drop for QueuedEvents {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.sender_closed = true;
        drop(state);
        self.inner.notify.notify_waiters();
    }
}

pub(super) struct EventReceiver {
    inner: Arc<QueueInner>,
}

impl EventReceiver {
    pub(super) async fn recv(&mut self) -> Option<QueuedEvent> {
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(batch) = state.batches.pop_front() {
                    return Some(
                        batch
                            .items
                            .into_iter()
                            .map(|(message, bytes)| {
                                (
                                    message,
                                    EventPermit {
                                        inner: self.inner.clone(),
                                        bytes,
                                    },
                                )
                            })
                            .collect(),
                    );
                }
                if state.sender_closed {
                    return None;
                }
            }
            notified.await;
        }
    }

    #[cfg(test)]
    pub(super) fn try_recv(&mut self) -> Result<QueuedEvent, ()> {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(batch) = state.batches.pop_front() else {
            return Err(());
        };
        Ok(batch
            .items
            .into_iter()
            .map(|(message, bytes)| {
                (
                    message,
                    EventPermit {
                        inner: self.inner.clone(),
                        bytes,
                    },
                )
            })
            .collect())
    }
}

fn can_coalesce_delta(existing: &TurnOutputDeltaEvent, incoming: &TurnOutputDeltaEvent) -> bool {
    existing.conversation == incoming.conversation
        && existing.turn == incoming.turn
        && existing.item_id == incoming.item_id
        && existing.content_id == incoming.content_id
        && existing.kind == incoming.kind
        && existing.extension == incoming.extension
        && existing.delta.len().saturating_add(incoming.delta.len()) <= MAX_COALESCED_DELTA_BYTES
}

fn is_delta(message: &ProviderWireMessage) -> bool {
    matches!(
        message,
        ProviderWireMessage::Event(ProtocolEvent::EventTurnOutputDelta { .. })
    )
}

fn delta_mut(message: &mut ProviderWireMessage) -> Option<&mut TurnOutputDeltaEvent> {
    match message {
        ProviderWireMessage::Event(ProtocolEvent::EventTurnOutputDelta { params, .. }) => {
            Some(params)
        }
        _ => None,
    }
}

fn delta_ref(message: &ProviderWireMessage) -> Option<&TurnOutputDeltaEvent> {
    match message {
        ProviderWireMessage::Event(ProtocolEvent::EventTurnOutputDelta { params, .. }) => {
            Some(params)
        }
        _ => None,
    }
}

fn compact_events(events: Vec<ProtocolEvent>) -> Vec<ProtocolEvent> {
    let mut compacted: Vec<ProtocolEvent> = Vec::with_capacity(events.len());
    for event in events {
        if let (
            Some(ProtocolEvent::EventTurnOutputDelta {
                params: existing, ..
            }),
            ProtocolEvent::EventTurnOutputDelta {
                params: incoming, ..
            },
        ) = (compacted.last_mut(), &event)
        {
            if can_coalesce_delta(existing, incoming) {
                existing.delta.push_str(&incoming.delta);
                continue;
            }
        }
        compacted.push(event);
    }
    compacted
}

fn record_dropped_deltas(state: &mut QueueState, count: u64, reason: &str) {
    if count == 0 {
        return;
    }
    let before = state.dropped_deltas;
    state.dropped_deltas = state.dropped_deltas.saturating_add(count);
    if before == 0 || state.dropped_deltas / 100 > before / 100 {
        eprintln!(
            "Provider event queue dropped {} ephemeral turnOutputDelta event(s) ({reason}); total dropped: {}",
            count, state.dropped_deltas
        );
    }
}

fn evict_oldest_delta(state: &mut QueueState) -> bool {
    let Some(index) = state.batches.iter().position(|batch| batch.pure_delta) else {
        return false;
    };
    if let Some(evicted) = state.batches.remove(index) {
        state.used_bytes = state.used_bytes.saturating_sub(evicted.total_bytes);
        record_dropped_deltas(state, evicted.items.len() as u64, "queue pressure");
        return true;
    }
    false
}

impl ProviderEventSink for QueuedEvents {
    fn publish(&self, event: ProtocolEvent) -> Result<(), ProtocolError> {
        self.publish_batch(vec![event])
    }

    fn publish_batch(&self, events: Vec<ProtocolEvent>) -> Result<(), ProtocolError> {
        if self.inner.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        if events.is_empty() {
            return Ok(());
        }
        let compacted = compact_events(events);
        let mut items = Vec::with_capacity(compacted.len());
        let mut total_bytes = 0usize;
        let mut pure_delta = true;
        for event in compacted {
            let message = ProviderWireMessage::Event(event);
            if !is_delta(&message) {
                pure_delta = false;
            }
            let size = serialized_size(&message, MAX_SINGLE_EVENT_BYTES)?;
            total_bytes = total_bytes.saturating_add(size);
            items.push((message, size));
        }

        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.inner.closed.load(Ordering::SeqCst) {
            return Ok(());
        }

        // Fast path: coalesce a single trailing turnOutputDelta into a matching queued delta
        // without reordering across any durable (non-delta) event.
        if pure_delta && items.len() == 1 {
            if let Some(incoming_delta) = delta_ref(&items[0].0) {
                let mut target_index = None;
                for (offset, batch) in state.batches.iter().rev().enumerate() {
                    if !batch.pure_delta || batch.items.len() != 1 {
                        break;
                    }
                    if let Some(existing_delta) = delta_ref(&batch.items[0].0) {
                        if can_coalesce_delta(existing_delta, incoming_delta) {
                            target_index = Some(state.batches.len() - 1 - offset);
                            break;
                        }
                    }
                }
                if let Some(mut idx) = target_index {
                    let additional = serde_json::to_string(&incoming_delta.delta)
                        .map(|encoded| encoded.len().saturating_sub(2))
                        .unwrap_or(incoming_delta.delta.len());
                    while state.used_bytes.saturating_add(additional) > MAX_EVENT_BYTES {
                        // Never evict the target batch itself while coalescing into it.
                        let Some(evict_idx) = state
                            .batches
                            .iter()
                            .enumerate()
                            .find(|(i, b)| *i != idx && b.pure_delta)
                            .map(|(i, _)| i)
                        else {
                            break;
                        };
                        if let Some(evicted) = state.batches.remove(evict_idx) {
                            if evict_idx < idx {
                                idx -= 1;
                            }
                            state.used_bytes = state.used_bytes.saturating_sub(evicted.total_bytes);
                            record_dropped_deltas(
                                &mut state,
                                evicted.items.len() as u64,
                                "byte budget pressure",
                            );
                        }
                    }
                    if state.used_bytes.saturating_add(additional) <= MAX_EVENT_BYTES {
                        if let Some(batch) = state.batches.get_mut(idx) {
                            if let Some(existing_delta) = delta_mut(&mut batch.items[0].0) {
                                existing_delta.delta.push_str(&incoming_delta.delta);
                                batch.items[0].1 = batch.items[0].1.saturating_add(additional);
                                batch.total_bytes = batch.total_bytes.saturating_add(additional);
                                state.used_bytes = state.used_bytes.saturating_add(additional);
                                return Ok(());
                            }
                        }
                    }
                }
            }
        }

        // Under queue or byte-budget pressure, evict oldest ephemeral deltas before rejecting.
        while state.batches.len() >= MAX_QUEUED_BATCHES
            || state.used_bytes.saturating_add(total_bytes) > MAX_EVENT_BYTES
        {
            if !evict_oldest_delta(&mut state) {
                break;
            }
        }

        if state.used_bytes.saturating_add(total_bytes) > MAX_EVENT_BYTES {
            if pure_delta {
                record_dropped_deltas(&mut state, items.len() as u64, "event byte budget is full");
                return Ok(());
            }
            return Err(error("event byte budget is full"));
        }
        if state.batches.len() >= MAX_QUEUED_BATCHES {
            if pure_delta {
                record_dropped_deltas(&mut state, items.len() as u64, "event queue is full");
                return Ok(());
            }
            return Err(error("event queue is full"));
        }

        state.used_bytes = state.used_bytes.saturating_add(total_bytes);
        state.batches.push_back(QueuedBatch {
            items,
            total_bytes,
            pure_delta,
        });
        drop(state);
        self.inner.notify.notify_one();
        Ok(())
    }
}

pub(super) fn queued_events(
    output_closed: Arc<AtomicBool>,
) -> (Arc<dyn ProviderEventSink>, EventReceiver) {
    let inner = Arc::new(QueueInner {
        state: Mutex::new(QueueState::default()),
        notify: Notify::new(),
        closed: output_closed,
    });
    let sink: Arc<dyn ProviderEventSink> = Arc::new(QueuedEvents {
        inner: inner.clone(),
    });
    (sink, EventReceiver { inner })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: usize) -> ProtocolEvent {
        ProtocolEvent::EventConversationDeleted {
            jsonrpc: "2.0".into(),
            params: crate::ConversationDeletedEvent {
                conversation: crate::ProviderResourceId {
                    device_id: "d".into(),
                    provider_plugin_id: "p".into(),
                    provider_instance_id: "i".into(),
                    native_resource_id: id.to_string(),
                },
            },
        }
    }

    fn delta_event(conv_id: &str, text: &str) -> ProtocolEvent {
        ProtocolEvent::EventTurnOutputDelta {
            jsonrpc: "2.0".into(),
            params: TurnOutputDeltaEvent {
                turn: crate::ProviderResourceId {
                    device_id: "d".into(),
                    provider_plugin_id: "p".into(),
                    provider_instance_id: "i".into(),
                    native_resource_id: format!("{conv_id}-turn"),
                },
                conversation: crate::ProviderResourceId {
                    device_id: "d".into(),
                    provider_plugin_id: "p".into(),
                    provider_instance_id: "i".into(),
                    native_resource_id: conv_id.into(),
                },
                item_id: "item-1".into(),
                content_id: "content-1".into(),
                kind: crate::ConversationContentKind::Text,
                delta: text.into(),
                extension: None,
            },
        }
    }

    #[test]
    fn first_scan_over_256_events_is_admitted_without_partial_publication() {
        let (sink, mut receiver) = queued_events(Arc::new(AtomicBool::new(false)));
        sink.publish_batch((0..600).map(event).collect()).unwrap();
        let batch = receiver.try_recv().unwrap();
        assert_eq!(batch.len(), 600);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn full_queue_rejects_whole_batch_and_allows_retry_after_drain() {
        let (sink, mut receiver) = queued_events(Arc::new(AtomicBool::new(false)));
        for id in 0..256 {
            sink.publish(event(id)).unwrap();
        }
        assert!(sink.publish_batch((256..856).map(event).collect()).is_err());
        for _ in 0..256 {
            assert_eq!(receiver.try_recv().unwrap().len(), 1);
        }
        assert!(receiver.try_recv().is_err());
        sink.publish_batch((256..856).map(event).collect()).unwrap();
        assert_eq!(receiver.try_recv().unwrap().len(), 600);
    }

    #[test]
    fn interleaved_turn_output_deltas_coalesce_without_crossing_durable_barriers() {
        let (sink, mut receiver) = queued_events(Arc::new(AtomicBool::new(false)));
        sink.publish(delta_event("conv-a", "hel")).unwrap();
        sink.publish(delta_event("conv-b", "foo")).unwrap();
        sink.publish(delta_event("conv-a", "lo")).unwrap();
        sink.publish(delta_event("conv-b", "bar")).unwrap();
        sink.publish(event(1)).unwrap();
        sink.publish(delta_event("conv-a", "!")).unwrap();

        let first = receiver.try_recv().unwrap();
        let second = receiver.try_recv().unwrap();
        let third = receiver.try_recv().unwrap();
        let fourth = receiver.try_recv().unwrap();
        assert!(receiver.try_recv().is_err());

        let extract_delta = |batch: QueuedEvent| match &batch[0].0 {
            ProviderWireMessage::Event(ProtocolEvent::EventTurnOutputDelta { params, .. }) => {
                (params.conversation.native_resource_id.clone(), params.delta.clone())
            }
            other => panic!("expected delta, got {other:?}"),
        };
        assert_eq!(extract_delta(first), ("conv-a".into(), "hello".into()));
        assert_eq!(extract_delta(second), ("conv-b".into(), "foobar".into()));
        assert!(matches!(
            third[0].0,
            ProviderWireMessage::Event(ProtocolEvent::EventConversationDeleted { .. })
        ));
        assert_eq!(extract_delta(fourth), ("conv-a".into(), "!".into()));
    }

    #[test]
    fn ephemeral_deltas_evict_under_pressure_so_durable_events_still_succeed() {
        let (sink, mut receiver) = queued_events(Arc::new(AtomicBool::new(false)));
        // Fill all 256 slots with distinct-conversation deltas so they don't coalesce into one.
        for id in 0..256 {
            sink.publish(delta_event(&format!("conv-{id}"), "chunk")).unwrap();
        }
        // Durable event must succeed by evicting the oldest ephemeral delta.
        sink.publish(event(999)).unwrap();
        // Fill remaining 255 slots with durable events (evicting all remaining ephemeral deltas).
        for id in 0..255 {
            sink.publish(event(id)).unwrap();
        }
        // Additional ephemeral deltas when full with durable events drop without error.
        sink.publish(delta_event("conv-overflow", "drop-me")).unwrap();

        let mut durable_count = 0;
        while let Ok(batch) = receiver.try_recv() {
            if matches!(
                batch[0].0,
                ProviderWireMessage::Event(ProtocolEvent::EventConversationDeleted { .. })
            ) {
                durable_count += 1;
            }
        }
        assert_eq!(durable_count, 256);
    }
}
