//! Per-session reconciliation between native `conversation.get`/`conversation.resume`
//! snapshots and unconsumed events in the Host disk-backed event queue.
//!
//! Invariants:
//! - Provider native storage is the sole persistent source of truth.
//! - For a conversation freshly loaded via initial-page `conversation.get` or `conversation.resume`:
//!   1. Unconsumed conversation-body events with `seq <= snapshot_seq` are already reflected in
//!      the native snapshot and are skipped from `event.read` / `event.subscribe`.
//!   2. Overlap events emitted during the native fetch (`snapshot_seq < seq <= response_seq`):
//!      - Idempotent upserts (`itemUpserted`, `turnUpserted`, `conversationUpserted`, approvals)
//!        are kept (unless an `itemUpserted` would regress a terminal item back to non-terminal).
//!      - Non-idempotent `turn.outputDelta` chunks for items already terminal or already carrying
//!        non-empty text in the native snapshot are skipped to avoid duplicate text concatenation.
//!   3. Events with `seq > response_seq` are always delivered normally.
//!   4. Other conversations, approvals, input queue changes, and provider/project events are
//!      never skipped by another conversation's snapshot fence.

use super::*;
use std::collections::HashMap;

const MAX_TRACKED_FENCES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SnapshotItemState {
    terminal: bool,
    has_text: bool,
}

#[derive(Clone, Debug)]
struct ConversationSnapshotFence {
    snapshot_seq: u64,
    response_seq: u64,
    items: HashMap<String, SnapshotItemState>,
}

#[derive(Default, Debug)]
pub(super) struct SnapshotFences {
    by_conversation: HashMap<String, ConversationSnapshotFence>,
}

impl SnapshotFences {
    /// Record a snapshot fence when an initial-page `conversation.get` or `conversation.resume`
    /// completes successfully on this session.
    pub(super) fn observe_response(
        &mut self,
        request: &gateway::ProtocolRequest,
        response: &gateway::JsonRpcResponse,
        response_cursor: &str,
    ) {
        let gateway::JsonRpcResponsePayload::Ok { result } = &response.response else {
            return;
        };
        let (fallback_conversation, history) = match request {
            gateway::ProtocolRequest::ConversationGet { params, .. } if params.cursor.is_none() => {
                (&params.conversation, result)
            }
            gateway::ProtocolRequest::ConversationResume { params, .. } => {
                let Some(history) = result.get("history").filter(|v| v.is_object()) else {
                    return;
                };
                (&params.conversation, history)
            }
            _ => return,
        };
        let Some(snapshot_seq) = history
            .get("snapshotCursor")
            .and_then(serde_json::Value::as_str)
            .and_then(parse_event_seq)
        else {
            return;
        };
        let response_seq = parse_event_seq(response_cursor).unwrap_or(snapshot_seq).max(snapshot_seq);
        let conversation_key = history
            .get("conversation")
            .and_then(|c| c.get("resource"))
            .and_then(|r| {
                Some(format!(
                    "{}\0{}",
                    r.get("providerId")?.as_str()?,
                    r.get("nativeResourceId")?.as_str()?
                ))
            })
            .unwrap_or_else(|| resource_trace_key(fallback_conversation));

        let mut items = HashMap::new();
        if let Some(array) = history.get("items").and_then(serde_json::Value::as_array) {
            for item in array {
                let Some(item_id) = item
                    .get("resource")
                    .and_then(|r| r.get("nativeResourceId"))
                    .and_then(serde_json::Value::as_str)
                else {
                    continue;
                };
                let status = item.get("status").and_then(serde_json::Value::as_str);
                let terminal = status.is_some_and(is_terminal_status_str);
                let has_text = item_has_non_empty_text(item);
                items.insert(item_id.to_owned(), SnapshotItemState { terminal, has_text });
            }
        }

        if let Some(existing) = self.by_conversation.get(&conversation_key) {
            if existing.snapshot_seq > snapshot_seq {
                return;
            }
        }
        if !self.by_conversation.contains_key(&conversation_key)
            && self.by_conversation.len() >= MAX_TRACKED_FENCES
        {
            if let Some(oldest_key) = self
                .by_conversation
                .iter()
                .min_by_key(|(_, fence)| fence.response_seq)
                .map(|(k, _)| k.clone())
            {
                self.by_conversation.remove(&oldest_key);
            }
        }
        self.by_conversation.insert(
            conversation_key,
            ConversationSnapshotFence {
                snapshot_seq,
                response_seq,
                items,
            },
        );
    }

    /// Drop fences once the client's acknowledged cursor has moved past their overlap window.
    pub(super) fn prune_through(&mut self, acknowledged_cursor: &str) {
        let Some(seq) = parse_event_seq(acknowledged_cursor) else {
            return;
        };
        self.by_conversation
            .retain(|_, fence| fence.response_seq > seq);
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.by_conversation.is_empty()
    }

    /// Returns `true` when `event` at `seq` is already superseded by a native snapshot fetched
    /// on this session and should be skipped from the unconsumed queue.
    pub(super) fn should_skip(&self, event: &gateway::ProtocolEvent, seq: u64) -> bool {
        if self.by_conversation.is_empty() {
            return false;
        }
        let Some((conversation, kind)) = classify_fenced_event(event) else {
            return false;
        };
        let key = resource_trace_key(conversation);
        let Some(fence) = self.by_conversation.get(&key) else {
            return false;
        };
        // Interval A: strictly before or at pre-read snapshot watermark -> fully covered by snapshot.
        if seq <= fence.snapshot_seq {
            return true;
        }
        // Interval C: strictly after native response completed -> definitely newer than snapshot.
        if seq > fence.response_seq {
            return false;
        }
        // Interval B: overlap window (snapshot_seq < seq <= response_seq).
        match kind {
            FencedEventKind::OutputDelta { item_id } => fence
                .items
                .get(item_id)
                .is_some_and(|state| state.terminal || state.has_text),
            FencedEventKind::ItemUpsert {
                item_id,
                non_terminal,
            } => non_terminal
                && fence
                    .items
                    .get(item_id)
                    .is_some_and(|state| state.terminal),
            FencedEventKind::IdempotentState => false,
        }
    }
}

enum FencedEventKind<'a> {
    OutputDelta { item_id: &'a str },
    ItemUpsert { item_id: &'a str, non_terminal: bool },
    IdempotentState,
}

fn classify_fenced_event(
    event: &gateway::ProtocolEvent,
) -> Option<(&gateway::RoutedResourceId, FencedEventKind<'_>)> {
    match event {
        gateway::ProtocolEvent::TurnOutputDelta { params, .. } => Some((
            &params.payload.conversation,
            FencedEventKind::OutputDelta {
                item_id: params.payload.item_id.as_str(),
            },
        )),
        gateway::ProtocolEvent::ConversationItemUpserted { params, .. } => {
            let conversation = params
                .payload
                .item
                .as_ref()
                .and_then(gateway_item_conversation)
                .or(params.payload.conversation.as_ref())?;
            if let Some(item) = params.payload.item.as_ref() {
                if let Some((item_id, non_terminal)) = gateway_item_id_and_non_terminal(item) {
                    return Some((
                        conversation,
                        FencedEventKind::ItemUpsert {
                            item_id,
                            non_terminal,
                        },
                    ));
                }
            }
            Some((conversation, FencedEventKind::IdempotentState))
        }
        gateway::ProtocolEvent::TurnUpserted { params, .. } => {
            Some((&params.payload.turn.conversation, FencedEventKind::IdempotentState))
        }
        gateway::ProtocolEvent::ConversationUpserted { params, .. } => Some((
            &params.payload.conversation.resource,
            FencedEventKind::IdempotentState,
        )),
        gateway::ProtocolEvent::ConversationActivityChanged { params, .. } => Some((
            &params.payload.conversation,
            FencedEventKind::IdempotentState,
        )),
        // Never suppress approvals, input queue updates, recent/provider/project/notice events.
        _ => None,
    }
}

fn gateway_item_id_and_non_terminal(item: &gateway::ConversationItem) -> Option<(&str, bool)> {
    let (id, status) = match item {
        gateway::ConversationItem::MessageConversationItem(v) => {
            (v.resource.native_resource_id.as_str(), &v.status)
        }
        gateway::ConversationItem::ReasoningConversationItem(v) => {
            (v.resource.native_resource_id.as_str(), &v.status)
        }
        gateway::ConversationItem::CommandConversationItem(v) => {
            (v.resource.native_resource_id.as_str(), &v.status)
        }
        gateway::ConversationItem::FileChangeConversationItem(v) => {
            (v.resource.native_resource_id.as_str(), &v.status)
        }
        gateway::ConversationItem::ToolConversationItem(v) => {
            (v.resource.native_resource_id.as_str(), &v.status)
        }
        gateway::ConversationItem::ApprovalConversationItem(v) => {
            (v.resource.native_resource_id.as_str(), &v.status)
        }
        gateway::ConversationItem::UnknownConversationItem(v) => {
            (v.resource.native_resource_id.as_str(), &v.status)
        }
        gateway::ConversationItem::Unrecognized(_) => return None,
    };
    let non_terminal = matches!(
        status,
        gateway::ConversationItemStatus::Pending | gateway::ConversationItemStatus::Running
    );
    Some((id, non_terminal))
}

fn is_terminal_status_str(status: &str) -> bool {
    matches!(
        status,
        "completed" | "failed" | "interrupted" | "declined" | "approved" | "denied" | "expired"
    )
}

fn item_has_non_empty_text(item: &serde_json::Value) -> bool {
    let Some(contents) = item.get("contents").and_then(serde_json::Value::as_array) else {
        return false;
    };
    contents.iter().any(|block| {
        ["text", "output", "summary", "body"]
            .iter()
            .any(|field| block.get(field).and_then(serde_json::Value::as_str).is_some_and(|s| !s.is_empty()))
    })
}

pub(super) fn parse_event_seq(cursor: &str) -> Option<u64> {
    cursor.strip_prefix("event-")?.parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn delta_event(conv_id: &str, item_id: &str, seq: u64, delta: &str) -> gateway::ProtocolEvent {
        serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "method": "turn.outputDelta",
            "params": {
                "eventCursor": format!("event-{seq}"),
                "payload": {
                    "turn": {"providerId": "p", "nativeResourceId": "t1"},
                    "conversation": {"providerId": "p", "nativeResourceId": conv_id},
                    "itemId": item_id,
                    "contentId": "text",
                    "kind": "text",
                    "delta": delta
                }
            }
        }))
        .unwrap()
    }

    fn item_event(conv_id: &str, item_id: &str, status: &str, seq: u64) -> gateway::ProtocolEvent {
        serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "method": "conversation.itemUpserted",
            "params": {
                "eventCursor": format!("event-{seq}"),
                "payload": {
                    "item": {
                        "kind": "message",
                        "resource": {"providerId": "p", "nativeResourceId": item_id},
                        "turn": {"providerId": "p", "nativeResourceId": "t1"},
                        "conversation": {"providerId": "p", "nativeResourceId": conv_id},
                        "status": status,
                        "role": "assistant",
                        "contents": [{"kind": "text", "contentId": "c1", "text": "hello"}]
                    }
                }
            }
        }))
        .unwrap()
    }

    #[test]
    fn snapshot_fence_skips_pre_snapshot_and_overlapping_text_deltas_but_keeps_other_conversations_and_new_events() {
        let mut fences = SnapshotFences::default();
        let req = gateway::ProtocolRequest::ConversationGet {
            jsonrpc: "2.0".into(),
            id: "1".into(),
            params: gateway::ConversationGetRequest {
                conversation: gateway::RoutedResourceId {
                    provider_id: "p".into(),
                    native_resource_id: "conv-a".into(),
                },
                cursor: None,
                limit: None,
            },
        };
        let resp = gateway::JsonRpcResponse {
            jsonrpc: "2.0".into(),
            id: Some("1".into()),
            response: gateway::JsonRpcResponsePayload::Ok {
                result: json!({
                    "snapshotCursor": "event-130",
                    "conversation": {"resource": {"providerId": "p", "nativeResourceId": "conv-a"}},
                    "items": [
                        {
                            "kind": "message",
                            "resource": {"providerId": "p", "nativeResourceId": "item-partial"},
                            "status": "running",
                            "contents": [{"kind": "text", "text": "Hello wor"}]
                        },
                        {
                            "kind": "message",
                            "resource": {"providerId": "p", "nativeResourceId": "item-done"},
                            "status": "completed",
                            "contents": [{"kind": "text", "text": "done"}]
                        }
                    ]
                }),
            },
        };
        fences.observe_response(&req, &resp, "event-150");

        // Interval A (<= 130): conv-a skipped, conv-b kept.
        assert!(fences.should_skip(&delta_event("conv-a", "item-new", 120, "old"), 120));
        assert!(fences.should_skip(&item_event("conv-a", "item-done", "completed", 130), 130));
        assert!(!fences.should_skip(&delta_event("conv-b", "item-1", 120, "other"), 120));

        // Interval B (131..=150): overlap delta skipped for partial/done items, kept for absent item.
        assert!(fences.should_skip(&delta_event("conv-a", "item-partial", 140, "wor"), 140));
        assert!(fences.should_skip(&delta_event("conv-a", "item-done", 141, "late"), 141));
        assert!(!fences.should_skip(&delta_event("conv-a", "item-unflushed", 142, "fresh"), 142));
        // Overlap item upsert: running regresses completed -> skip; completed upsert -> keep.
        assert!(fences.should_skip(&item_event("conv-a", "item-done", "running", 145), 145));
        assert!(!fences.should_skip(&item_event("conv-a", "item-partial", "completed", 146), 146));

        // Interval C (> 150): all delivered.
        assert!(!fences.should_skip(&delta_event("conv-a", "item-partial", 151, "ld!"), 151));

        // Pruning after ACK >= 150 cleans up the fence.
        fences.prune_through("event-150");
        assert!(fences.is_empty());
    }
}
