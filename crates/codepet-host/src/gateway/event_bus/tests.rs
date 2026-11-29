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
