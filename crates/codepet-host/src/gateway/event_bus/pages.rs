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
        self.read_filtered_opt(cursor, until, None).await
    }

    pub(in crate::gateway) async fn read_filtered<F>(
        &self,
        cursor: &str,
        until: Option<&str>,
        keep: F,
    ) -> Result<gateway::EventReadResponse, gateway::ProtocolError>
    where
        F: Fn(&gateway::ProtocolEvent, u64) -> bool + Sync,
    {
        self.read_filtered_opt(cursor, until, Some(&keep)).await
    }

    async fn read_filtered_opt(
        &self,
        cursor: &str,
        until: Option<&str>,
        keep: Option<&(dyn Fn(&gateway::ProtocolEvent, u64) -> bool + Sync)>,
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
        self.page_filtered_opt(after, until, keep)
    }

    #[cfg(test)]
    pub(super) fn page(
        &self,
        after: u64,
        until: Option<u64>,
    ) -> Result<gateway::EventReadResponse, gateway::ProtocolError> {
        self.page_filtered_opt(after, until, None)
    }

    #[cfg(test)]
    pub(super) fn page_filtered<F>(
        &self,
        after: u64,
        until: Option<u64>,
        keep: F,
    ) -> Result<gateway::EventReadResponse, gateway::ProtocolError>
    where
        F: Fn(&gateway::ProtocolEvent, u64) -> bool + Sync,
    {
        self.page_filtered_opt(after, until, Some(&keep))
    }

    fn page_filtered_opt(
        &self,
        after: u64,
        until: Option<u64>,
        keep: Option<&(dyn Fn(&gateway::ProtocolEvent, u64) -> bool + Sync)>,
    ) -> Result<gateway::EventReadResponse, gateway::ProtocolError> {
        let mut encoded: Vec<Box<[u8]>> = Vec::new();
        let mut bytes = 0usize;
        let mut scanned_through = after;
        let mut page_full = false;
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
            let mut decode_failed = false;
            let read_outcome = state.blocks.read_after(after, head, |sequence, entry| {
                if let Some(predicate) = keep {
                    let Ok(event) = serde_json::from_slice::<gateway::ProtocolEvent>(&entry) else {
                        decode_failed = true;
                        return blocks::Visit::Stop;
                    };
                    if !predicate(&event, sequence) {
                        scanned_through = sequence;
                        return blocks::Visit::Continue;
                    }
                }
                if encoded.len() == PAGE_EVENTS || bytes + entry.len() > blocks::PAGE_BYTES {
                    page_full = true;
                    return blocks::Visit::Stop;
                }
                bytes += entry.len();
                scanned_through = sequence;
                encoded.push(entry);
                blocks::Visit::Continue
            });
            if read_outcome == blocks::ReadOutcome::Corrupted || decode_failed {
                state.blocks.invalidate(latest);
                return Ok(refresh(latest));
            }
            let hot = if !page_full && scanned_through >= state.remote.evicted_through {
                let start = state.remote.events.partition_point(|e| {
                    protocol_event_sequence(e).is_ok_and(|s| s <= scanned_through)
                });
                state
                    .remote
                    .events
                    .range(start..)
                    .take_while(|e| protocol_event_sequence(e).is_ok_and(|s| s <= head))
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            (head, hot)
        };
        for event in hot {
            let sequence = protocol_event_sequence(&event)?;
            if let Some(predicate) = keep {
                if !predicate(&event, sequence) {
                    scanned_through = sequence;
                    continue;
                }
            }
            if encoded.len() == PAGE_EVENTS {
                break;
            }
            let Some(entry) = blocks::encode(&event) else {
                if encoded.is_empty() && scanned_through == after {
                    return Ok(refresh(head));
                }
                break;
            };
            if bytes + entry.len() > blocks::PAGE_BYTES {
                break;
            }
            bytes += entry.len();
            scanned_through = sequence;
            encoded.push(entry);
        }
        let through = scanned_through;
        if encoded.is_empty() && through == after && after < head {
            return Err(cursor_error(
                "invalid_event_cursor",
                "Upper boundary is not a public event",
                head,
                through,
            ));
        }
        let events = encoded
            .into_iter()
            .map(|bytes| serde_json::from_slice(&bytes).map_err(|_| gateway_state_error()))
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
