use super::*;
use std::time::{Duration, Instant};

const PAGE_EVENTS: usize = 64;

impl GatewayEventBus {
    pub(in crate::gateway) fn prune_expired(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.blocks.prune(Instant::now());
        }
    }

    pub(in crate::gateway) fn invalidate_source(&self) {
        if let Ok(mut state) = self.state.lock() {
            let head = state.remote_sequence;
            state.blocks.invalidate(head);
        }
    }

    pub(in crate::gateway) async fn read(
        &self,
        cursor: &str,
        until: Option<&str>,
    ) -> Result<gateway::EventReadResponse, gateway::ProtocolError> {
        let after = event_cursor_sequence(cursor)?;
        let until = until.map(event_cursor_sequence).transpose()?;
        let mut changes = self.changed.subscribe();
        if until.is_none() && *changes.borrow_and_update() == after {
            // Long poll the public watermark, without retaining a per-phone event queue.
            let _ = tokio::time::timeout(Duration::from_secs(8), changes.changed()).await;
            if *changes.borrow() != after {
                tokio::time::sleep(Duration::from_millis(35)).await;
            }
        }
        self.page(after, until)
    }

    pub(super) fn page(
        &self,
        after: u64,
        until: Option<u64>,
    ) -> Result<gateway::EventReadResponse, gateway::ProtocolError> {
        let mut encoded = Vec::new();
        let mut bytes = 0;
        let (head, hot) = {
            let mut state = self.state.lock().map_err(|_| gateway_state_error())?;
            let latest = state.remote_sequence;
            let head = until.unwrap_or(latest);
            if after > head || head > latest {
                return Err(cursor_error(
                    "invalid_event_cursor",
                    "Cursor ahead of Host",
                    after,
                    latest,
                ));
            }
            state.blocks.prune(Instant::now());
            if after < state.blocks.lost_through {
                return Ok(refresh(latest));
            }
            for (sequence, entry) in state.blocks.after(after) {
                if *sequence > head
                    || encoded.len() == PAGE_EVENTS
                    || bytes + entry.len() > blocks::PAGE_BYTES
                {
                    break;
                }
                bytes += entry.len();
                encoded.push((*sequence, entry.clone()));
            }
            let through = encoded.last().map_or(after, |e| e.0);
            let hot = if through >= state.remote.evicted_through {
                let start = state
                    .remote
                    .events
                    .partition_point(|e| protocol_event_sequence(e).is_ok_and(|s| s <= through));
                state
                    .remote
                    .events
                    .range(start..)
                    .take_while(|e| protocol_event_sequence(e).is_ok_and(|s| s <= head))
                    .take(PAGE_EVENTS - encoded.len())
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            (head, hot)
        };
        for event in hot {
            let Some(entry) = blocks::encode(&event) else {
                if encoded.is_empty() {
                    return Ok(refresh(head));
                }
                break;
            };
            if bytes + entry.len() > blocks::PAGE_BYTES {
                break;
            }
            bytes += entry.len();
            encoded.push((protocol_event_sequence(&event)?, entry));
        }
        let through = encoded.last().map_or(after, |e| e.0);
        if encoded.is_empty() && through < head {
            return Err(cursor_error(
                "invalid_event_cursor",
                "Upper boundary is not a public event",
                head,
                through,
            ));
        }
        let events = encoded
            .into_iter()
            .map(|(_, bytes)| serde_json::from_slice(&bytes).map_err(|_| gateway_state_error()))
            .collect::<Result<_, _>>()?;
        Ok(gateway::EventReadResponse {
            through_cursor: event_cursor(through),
            until_cursor: event_cursor(head),
            events,
            has_more: through < head,
            refresh_required: false,
        })
    }
}
fn refresh(head: u64) -> gateway::EventReadResponse {
    gateway::EventReadResponse {
        through_cursor: event_cursor(head),
        until_cursor: event_cursor(head),
        events: Vec::new(),
        has_more: true,
        refresh_required: true,
    }
}
