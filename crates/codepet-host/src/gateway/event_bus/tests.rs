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
        .prune(std::time::Instant::now() + blocks::DEFAULT_TTL + Duration::from_secs(1));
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
    let bus = GatewayEventBus::with_disk_config(
        1,
        blocks::DiskCacheConfig {
            root_dir: None,
            segment_bytes: 256 * 1024,
            max_bytes: 1024 * 1024,
            ttl: blocks::DEFAULT_TTL,
        },
    );
    let mut chunk = business();
    if let gateway::ProtocolEvent::TurnOutputDelta { params, .. } = &mut chunk {
        params.payload.delta = "x".repeat(30 * 1024);
    }
    for _ in 0..60 {
        bus.publish(chunk.clone()).unwrap();
    }
    assert!(bus.page(0, None).unwrap().refresh_required);
    let recent = bus.page(58, None).unwrap();
    assert!(!recent.refresh_required && recent.has_more);
    assert_eq!(recent.through_cursor, event_cursor(59));
}

#[test]
fn disk_segments_roll_across_files_evict_oldest_and_clean_up_on_drop() {
    let run_dir = {
        let bus = GatewayEventBus::with_disk_config(
            2,
            blocks::DiskCacheConfig {
                root_dir: None,
                segment_bytes: 4 * 1024,
                max_bytes: 12 * 1024,
                ttl: blocks::DEFAULT_TTL,
            },
        );
        let mut chunk = business();
        if let gateway::ProtocolEvent::TurnOutputDelta { params, .. } = &mut chunk {
            params.payload.delta = "a".repeat(1024);
        }
        for _ in 0..24 {
            bus.publish(chunk.clone()).unwrap();
        }
        let state = bus.state.lock().unwrap();
        let dir = state.blocks.run_dir().expect("disk cache dir created").to_path_buf();
        let segments = state.blocks.segment_paths();
        assert!(segments.len() >= 2, "expected multiple rolled segment files");
        for path in &segments {
            assert!(path.exists(), "active segment file must exist on disk");
        }
        drop(state);

        // Oldest segments evicted by 12 KiB quota; recent tail still replays across segments.
        assert!(bus.page(0, None).unwrap().refresh_required);
        let tail = bus.page(20, None).unwrap();
        assert!(!tail.refresh_required);
        assert_eq!(tail.events.len(), 4);
        dir
    };
    assert!(!run_dir.exists(), "disk cache directory must be cleaned up on drop");
}

#[test]
fn corrupted_disk_segment_crc_triggers_safe_refresh_without_panicking() {
    let bus = GatewayEventBus::new(2);
    for _ in 0..10 {
        bus.publish(business()).unwrap();
    }
    let seg_path = bus.state.lock().unwrap().blocks.segment_paths()[0].clone();
    let mut raw = std::fs::read(&seg_path).unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 0xFF;
    std::fs::write(&seg_path, raw).unwrap();

    let page = bus.page(0, None).unwrap();
    assert!(page.refresh_required && page.events.is_empty());
    assert_eq!(page.through_cursor, event_cursor(10));
}

#[test]
fn page_filtered_skips_superseded_conversation_events_in_one_roundtrip() {
    let bus = GatewayEventBus::new(2);
    let make_for = |conv_id: &str| {
        let mut ev = business();
        if let gateway::ProtocolEvent::TurnOutputDelta { params, .. } = &mut ev {
            params.payload.conversation.native_resource_id = conv_id.into();
        }
        ev
    };
    for _ in 0..15 {
        bus.publish(make_for("conv-a")).unwrap();
    }
    bus.publish(make_for("conv-b")).unwrap();
    for _ in 0..5 {
        bus.publish(make_for("conv-a")).unwrap();
    }

    // Skip conv-a events with seq <= 18 (superseded by native conversation.get snapshot at event-18).
    let page = bus
        .page_filtered(0, None, |event, seq| match event {
            gateway::ProtocolEvent::TurnOutputDelta { params, .. }
                if params.payload.conversation.native_resource_id == "conv-a" && seq <= 18 =>
            {
                false
            }
            _ => true,
        })
        .unwrap();
    assert!(!page.refresh_required);
    assert!(!page.has_more);
    assert_eq!(page.through_cursor, event_cursor(21));
    // Expected: conv-b (seq=16) + conv-a (seq=19, 20, 21) = 4 events in a single roundtrip!
    assert_eq!(page.events.len(), 4);
    assert_eq!(page.events[0]["params"]["eventCursor"], json!(event_cursor(16)));
    assert_eq!(page.events[1]["params"]["eventCursor"], json!(event_cursor(19)));
}
