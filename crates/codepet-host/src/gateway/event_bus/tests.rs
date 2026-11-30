use super::*;
use serde_json::json;
use std::time::Duration;

fn notice() -> gateway::ProtocolEvent {
    serde_json::from_value(json!({
        "jsonrpc": "2.0", "method": "notice.changed",
        "params": {"eventCursor": "event-0", "payload": {"notice": {
            "noticeId": "private", "pluginId": "observation", "sourceId": "source",
            "status": {"value": "running", "label": "Running"}, "content": {"title": "local only"}, "actions": [],
            "revision": 1, "finished": false, "createdAt": 1, "updatedAt": 1
        }}}
    }))
    .unwrap()
}

fn business() -> gateway::ProtocolEvent {
    serde_json::from_value(json!({
        "jsonrpc": "2.0", "method": "turn.outputDelta",
        "params": {"eventCursor": "event-0", "payload": {
            "turn": {"providerId": "a", "nativeResourceId": "t"},
            "conversation": {"providerId": "a", "nativeResourceId": "c"},
            "itemId": "i", "contentId": "text", "kind": "text", "delta": "output"
        }}
    }))
    .unwrap()
}

#[tokio::test]
async fn private_notice_never_becomes_a_remote_snapshot_fence() {
    let bus = GatewayEventBus::new(8);
    let handshake = bus.current_cursor();
    let mut remote = bus.subscribe(Some(&handshake)).unwrap();
    let mut local = bus.subscribe_local(Some(&handshake)).unwrap();
    let private = bus.publish(notice()).unwrap();
    assert_eq!(bus.current_cursor(), handshake);
    assert!(bus.replay(Some(&handshake)).unwrap().is_empty());
    assert_eq!(local.next_event().await.unwrap(), private);
    let public = bus.publish(business()).unwrap();
    assert_eq!(bus.current_cursor(), event_cursor(2));
    assert_eq!(remote.next_event().await.unwrap(), public);
    assert_eq!(local.next_event().await.unwrap(), public);
    assert_eq!(bus.replay(Some(&handshake)).unwrap(), vec![public]);
}

#[tokio::test]
async fn private_flood_cannot_evict_remote_replay_or_lag_remote_subscriber() {
    let bus = GatewayEventBus::new(2);
    let mut remote = bus.subscribe(Some(&event_cursor(0))).unwrap();
    let first = bus.publish(business()).unwrap();
    for _ in 0..32 {
        bus.publish(notice()).unwrap();
    }
    let second = bus.publish(business()).unwrap();
    assert_eq!(
        bus.replay(Some(&event_cursor(0))).unwrap(),
        vec![first.clone(), second.clone()]
    );
    assert_eq!(remote.next_event().await.unwrap(), first);
    assert_eq!(remote.next_event().await.unwrap(), second);
    assert!(
        tokio::time::timeout(Duration::from_millis(10), remote.next_event())
            .await
            .is_err()
    );
}

#[test]
fn private_sequence_holes_do_not_masquerade_as_evicted_public_events() {
    let bus = GatewayEventBus::new(2);
    bus.publish(business()).unwrap(); // The only public event actually evicted.
    for _ in 0..10 {
        bus.publish(notice()).unwrap();
    }
    let second = bus.publish(business()).unwrap();
    let third = bus.publish(business()).unwrap();
    assert_eq!(
        bus.replay(Some(&event_cursor(1))).unwrap(),
        vec![second, third]
    );
    assert_eq!(
        bus.replay(Some(&event_cursor(0))).unwrap_err().code,
        "event_replay_unavailable"
    );
    assert_eq!(
        bus.subscribe_local(Some(&event_cursor(1)))
            .err()
            .unwrap()
            .code,
        "event_replay_unavailable"
    );
    assert_eq!(
        bus.replay(Some(&event_cursor(999))).unwrap_err().code,
        "invalid_event_cursor"
    );
}

#[tokio::test]
async fn local_replay_preserves_private_and_business_commit_order() {
    let bus = GatewayEventBus::new(8);
    let first = bus.publish(notice()).unwrap();
    let second = bus.publish(business()).unwrap();
    let third = bus.publish(notice()).unwrap();
    assert_eq!(bus.current_cursor(), event_cursor(2));
    assert_eq!(bus.current_local_cursor(), event_cursor(3));
    let mut local = bus.subscribe_local(Some(&event_cursor(0))).unwrap();
    for event in [first, second.clone(), third] {
        assert_eq!(local.next_event().await.unwrap(), event);
    }
    assert_eq!(bus.replay(None).unwrap(), vec![second]);
}

#[test]
fn acknowledged_pages_span_blocks_and_hot_history_with_private_cursor_holes() {
    let bus = GatewayEventBus::new(2);
    let mut expected = Vec::new();
    for _ in 0..140 {
        bus.publish(notice()).unwrap();
        expected.push(bus.publish(business()).unwrap());
    }
    let mut after = 0;
    let mut actual = Vec::new();
    loop {
        let page = bus.page(after, None).unwrap();
        assert!(!page.refresh_required);
        assert!(page.events.len() <= 64);
        assert_eq!(bus.page(after, None).unwrap(), page); // Lost response, same cumulative ACK.
        actual.extend(page.events.into_iter().map(|raw| {
            serde_json::from_value::<gateway::ProtocolEvent>(serde_json::to_value(raw).unwrap())
                .unwrap()
        }));
        after = event_cursor_sequence(&page.through_cursor).unwrap();
        if !page.has_more {
            break;
        }
    }
    assert_eq!(actual, expected);
    assert_eq!(bus.page(after, None).unwrap().events.len(), 0);
}

#[test]
fn expired_evicted_history_requires_refresh_and_new_checkpoint_resumes() {
    let bus = GatewayEventBus::new(2);
    for _ in 0..6 {
        bus.publish(business()).unwrap();
    }
    assert!(!bus.page(0, None).unwrap().refresh_required);
    bus.state
        .lock()
        .unwrap()
        .blocks
        .prune(std::time::Instant::now() + Duration::from_secs(61));
    let expired = bus.page(0, None).unwrap();
    assert!(expired.refresh_required && expired.has_more && expired.events.is_empty());
    assert_eq!(expired.through_cursor, event_cursor(6));
    assert_eq!(bus.page(4, None).unwrap().events.len(), 2);
    bus.publish(business()).unwrap();
    assert_eq!(bus.page(6, None).unwrap().events.len(), 1);
}

#[test]
fn oversized_public_payload_and_replaced_source_require_business_refresh() {
    let bus = GatewayEventBus::new(2);
    let mut oversized = business();
    if let gateway::ProtocolEvent::TurnOutputDelta { params, .. } = &mut oversized {
        params.payload.delta = "x".repeat(64 * 1024);
    }
    bus.publish(oversized).unwrap();
    assert!(bus.page(0, None).unwrap().refresh_required);
    bus.publish(business()).unwrap();
    bus.publish(business()).unwrap();
    assert!(bus.page(0, None).unwrap().refresh_required);
    assert_eq!(bus.page(1, None).unwrap().events.len(), 2);
    bus.invalidate_source();
    assert!(bus.page(1, None).unwrap().refresh_required);
}

#[test]
fn pinned_second_page_excludes_events_published_after_the_first_read() {
    let bus = GatewayEventBus::new(4);
    for _ in 0..80 {
        bus.publish(business()).unwrap();
    }
    let first = bus.page(0, None).unwrap();
    assert!(first.has_more);
    bus.publish(business()).unwrap();
    let next = bus
        .page(
            event_cursor_sequence(&first.through_cursor).unwrap(),
            Some(event_cursor_sequence(&first.until_cursor).unwrap()),
        )
        .unwrap();
    assert!(!next.has_more);
    assert_eq!(next.through_cursor, event_cursor(80));
    assert_eq!(bus.page(80, None).unwrap().events.len(), 1);
}

#[test]
fn byte_pressure_expires_old_blocks_while_recent_cursors_can_still_replay() {
    let bus = GatewayEventBus::new(1);
    let mut chunk = business();
    if let gateway::ProtocolEvent::TurnOutputDelta { params, .. } = &mut chunk {
        params.payload.delta = "x".repeat(30 * 1024);
    }
    for _ in 0..1200 {
        bus.publish(chunk.clone()).unwrap();
    }
    assert!(bus.page(0, None).unwrap().refresh_required);
    let recent = bus.page(1198, None).unwrap();
    assert!(!recent.refresh_required && recent.has_more);
    assert_eq!(recent.through_cursor, event_cursor(1199));
}
