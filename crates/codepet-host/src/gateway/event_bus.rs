mod blocks;
mod pages;
use super::{
    cursor_error, event_cursor, event_cursor_sequence, gateway_state_error,
    protocol_event_sequence, set_event_cursor,
};
use codepet_gateway_sdk as gateway;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

#[derive(Default)]
struct EventHistory {
    events: VecDeque<Arc<gateway::ProtocolEvent>>,
    evicted_through: u64,
}

impl EventHistory {
    fn push(
        &mut self,
        event: Arc<gateway::ProtocolEvent>,
        capacity: usize,
    ) -> Option<Arc<gateway::ProtocolEvent>> {
        self.events.push_back(event);
        let evicted = if self.events.len() > capacity {
            self.events.pop_front()
        } else {
            None
        };
        if let Some(event) = &evicted {
            self.evicted_through = protocol_event_sequence(event).expect("assigned event cursor");
        }
        evicted
    }
}

#[derive(Default)]
struct GatewayEventState {
    sequence: u64,
    remote_sequence: u64,
    blocks: blocks::Blocks,
    remote: EventHistory,
    local: EventHistory,
}

/// Public and trusted-local consumers have independent replay and live budgets.
/// A local-only notice must never become a remote snapshot fence.
pub(super) struct GatewayEventBus {
    capacity: usize,
    state: Mutex<GatewayEventState>,
    changed: tokio::sync::watch::Sender<u64>,
    remote_sender: broadcast::Sender<Arc<gateway::ProtocolEvent>>,
    local_sender: broadcast::Sender<Arc<gateway::ProtocolEvent>>,
}

impl GatewayEventBus {
    pub(super) fn new(capacity: usize) -> Self {
        Self::with_disk_config(capacity, blocks::DiskCacheConfig::default())
    }

    pub(super) fn with_cache_dir(capacity: usize, cache_dir: std::path::PathBuf) -> Self {
        Self::with_disk_config(
            capacity,
            blocks::DiskCacheConfig {
                root_dir: Some(cache_dir),
                ..blocks::DiskCacheConfig::default()
            },
        )
    }

    fn with_disk_config(capacity: usize, disk_config: blocks::DiskCacheConfig) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            state: Mutex::new(GatewayEventState {
                blocks: blocks::Blocks::new(disk_config),
                ..GatewayEventState::default()
            }),
            changed: tokio::sync::watch::channel(0).0,
            remote_sender: broadcast::channel(capacity).0,
            local_sender: broadcast::channel(capacity).0,
        }
    }

    pub(super) fn current_cursor(&self) -> gateway::EventCursor {
        self.state
            .lock()
            .map(|state| event_cursor(state.remote_sequence))
            .unwrap_or_else(|_| event_cursor(0))
    }

    pub(super) fn current_local_cursor(&self) -> gateway::EventCursor {
        self.state
            .lock()
            .map(|state| event_cursor(state.sequence))
            .unwrap_or_else(|_| event_cursor(0))
    }

    pub(super) fn publish(
        &self,
        mut event: gateway::ProtocolEvent,
    ) -> Result<gateway::ProtocolEvent, gateway::ProtocolError> {
        let (assigned, evicted) = {
            let mut state = self.state.lock().map_err(|_| gateway_state_error())?;
            let sequence = state
                .sequence
                .checked_add(1)
                .ok_or_else(|| gateway::ProtocolError {
                    code: "gateway_event_cursor_exhausted".into(),
                    message: "Gateway event cursor is exhausted".into(),
                    retryable: false,
                    details: None,
                })?;
            set_event_cursor(&mut event, event_cursor(sequence));
            state.sequence = sequence;
            let local_only = matches!(event, gateway::ProtocolEvent::NoticeChanged { .. });
            let assigned = Arc::new(event);
            let local_evicted = state.local.push(assigned.clone(), self.capacity);
            let _ = self.local_sender.send(assigned.clone());
            let remote_evicted = if local_only {
                None
            } else {
                state.remote_sequence = sequence;
                let evicted = state.remote.push(assigned.clone(), self.capacity);
                if let Some(entry) = &evicted { state.blocks.insert(entry, std::time::Instant::now()); }
                self.changed.send_replace(sequence);
                let _ = self.remote_sender.send(assigned.clone());
                evicted
            };
            (assigned, [local_evicted, remote_evicted])
        };
        drop(evicted); // Payload destruction stays outside the cursor commit lock.
        Ok((*assigned).clone())
    }

    pub(super) fn replay(
        &self,
        after_cursor: Option<&str>,
    ) -> Result<Vec<gateway::ProtocolEvent>, gateway::ProtocolError> {
        Ok(self
            .replay_shared(after_cursor, false)?
            .into_iter()
            .map(|event| (*event).clone())
            .collect())
    }

    fn replay_shared(
        &self,
        after_cursor: Option<&str>,
        local: bool,
    ) -> Result<Vec<Arc<gateway::ProtocolEvent>>, gateway::ProtocolError> {
        let state = self.state.lock().map_err(|_| gateway_state_error())?;
        let after_sequence = after_cursor.map(event_cursor_sequence).transpose()?;
        let history = if local { &state.local } else { &state.remote };
        if let Some(after) = after_sequence {
            if after > state.sequence {
                return Err(cursor_error(
                    "invalid_event_cursor",
                    "requested event cursor is ahead of the Gateway",
                    after,
                    state.sequence,
                ));
            }
            // Sequence holes can be private events, so oldest - 1 is not a
            // valid eviction boundary. Track actual evictions for this scope.
            if after < history.evicted_through {
                return Err(cursor_error(
                    "event_replay_unavailable",
                    "requested events are outside the in-memory replay window",
                    after,
                    state.sequence,
                ));
            }
        }
        Ok(history
            .events
            .iter()
            .filter(|event| {
                after_sequence.map_or(true, |after| {
                    protocol_event_sequence(event)
                        .map(|sequence| sequence > after)
                        .unwrap_or(false)
                })
            })
            .cloned()
            .collect())
    }

    pub(super) fn subscribe(
        &self,
        after_cursor: Option<&str>,
    ) -> Result<GatewayEventSubscription, gateway::ProtocolError> {
        self.subscribe_scoped(after_cursor, false)
    }

    pub(super) fn subscribe_local(
        &self,
        after_cursor: Option<&str>,
    ) -> Result<GatewayEventSubscription, gateway::ProtocolError> {
        self.subscribe_scoped(after_cursor, true)
    }

    fn subscribe_scoped(
        &self,
        after_cursor: Option<&str>,
        local: bool,
    ) -> Result<GatewayEventSubscription, gateway::ProtocolError> {
        let receiver = if local {
            self.local_sender.subscribe()
        } else {
            self.remote_sender.subscribe()
        };
        let replay = self.replay_shared(after_cursor, local)?;
        Ok(GatewayEventSubscription {
            replay: replay.into(),
            receiver,
            last_sequence: after_cursor
                .map(event_cursor_sequence)
                .transpose()?
                .unwrap_or(0),
        })
    }
}

pub struct GatewayEventSubscription {
    replay: VecDeque<Arc<gateway::ProtocolEvent>>,
    receiver: broadcast::Receiver<Arc<gateway::ProtocolEvent>>,
    last_sequence: u64,
}

impl GatewayEventSubscription {
    pub async fn next_event(&mut self) -> Result<gateway::ProtocolEvent, gateway::ProtocolError> {
        loop {
            let event = match self.replay.pop_front() {
                Some(event) => event,
                None => match self.receiver.recv().await {
                    Ok(event) => event,
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        return Err(gateway::ProtocolError {
                            code: "gateway_event_subscription_lagged".into(),
                            message: format!("Gateway event subscriber skipped {skipped} messages"),
                            retryable: true,
                            details: None,
                        })
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        return Err(gateway::ProtocolError {
                            code: "gateway_event_subscription_closed".into(),
                            message: "Gateway event subscription is closed".into(),
                            retryable: true,
                            details: None,
                        })
                    }
                },
            };
            let sequence = protocol_event_sequence(&event)?;
            if sequence > self.last_sequence {
                self.last_sequence = sequence;
                return Ok((*event).clone());
            }
        }
    }
}

#[cfg(test)]
mod tests;
