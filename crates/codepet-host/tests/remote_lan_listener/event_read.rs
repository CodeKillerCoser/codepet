use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_phone_reads_public_events_while_business_and_ping_remain_available() {
    let host = TestHost::start().await;
    let server = RemoteLanServer::start(
        RemoteLanServerConfig::loopback(),
        host.remote_access.clone(),
        host.gateway.clone(),
    )
    .await
    .unwrap();
    let client = PinnedTlsClient::new(
        server.local_addr(),
        host.remote_access.tls_identity().certificate_der().to_vec(),
    );
    let pairing = pair_client(&host.remote_access, &client, "reader").await;
    let mut socket = client.connect_websocket(&pairing.credential).await.unwrap();
    let mut offer = handshake_request("hs", "reader");
    if let gateway::ProtocolRequest::ProtocolHandshake { params, .. } = &mut offer {
        params.event_read = Some(true);
    }
    send_request(&mut socket, offer).await;
    let hs: gateway::HandshakeResponse = response_result(next_response(&mut socket, "hs").await);
    assert_eq!(hs.event_read, Some(true));
    // The provider performs business work while the phone sends no event ACKs.
    let baseline = host.gateway.current_event_cursor();
    send_request(
        &mut socket,
        gateway::ProtocolRequest::ConversationGet {
            jsonrpc: "2.0".into(),
            id: "get".into(),
            params: gateway::ConversationGetRequest {
                conversation: conversation_resource("event-first"),
                cursor: None,
                limit: None,
            },
        },
    )
    .await;
    let _: gateway::ConversationGetResponse =
        response_result(next_response(&mut socket, "get").await);
    assert!(timeout(Duration::from_millis(150), socket.next())
        .await
        .is_err());
    let read = |id: &str, after: String| gateway::ProtocolRequest::EventRead {
        jsonrpc: "2.0".into(),
        id: id.into(),
        params: gateway::EventReadRequest {
            after_cursor: after,
            until_cursor: None,
            inventory_epoch: hs.inventory_epoch.clone().unwrap(),
        },
    };
    send_request(&mut socket, read("page", baseline.clone())).await;
    let page: gateway::EventReadResponse =
        response_result(next_response(&mut socket, "page").await);
    assert!(!page.events.is_empty() && !page.refresh_required);
    send_request(&mut socket, read("retry", baseline)).await;
    let retried: gateway::EventReadResponse =
        response_result(next_response(&mut socket, "retry").await);
    assert_eq!(retried.events.first(), page.events.first());
    send_request(&mut socket, read("unknown-ack", "event-99999".into())).await;
    assert_eq!(
        response_error_code(next_response(&mut socket, "unknown-ack").await),
        "event_ack_invalid"
    );
    send_request(&mut socket, read("pending", retried.through_cursor)).await;
    send_request(
        &mut socket,
        gateway::ProtocolRequest::ProtocolPing {
            jsonrpc: "2.0".into(),
            id: "ping".into(),
            params: gateway::PingRequest { sequence: 1 },
        },
    )
    .await;
    let pong: gateway::PingResponse = response_result(next_response(&mut socket, "ping").await);
    assert_eq!(pong.sequence, 1);
    socket.close(None).await.unwrap();
    server.shutdown().await.unwrap();
    host.manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conversation_get_skips_older_unconsumed_events_for_that_conversation_in_event_read() {
    let host = TestHost::start().await;
    let server = RemoteLanServer::start(
        RemoteLanServerConfig::loopback(),
        host.remote_access.clone(),
        host.gateway.clone(),
    )
    .await
    .unwrap();
    let client = PinnedTlsClient::new(
        server.local_addr(),
        host.remote_access.tls_identity().certificate_der().to_vec(),
    );
    let pairing = pair_client(&host.remote_access, &client, "reader-fence").await;
    let mut socket = client.connect_websocket(&pairing.credential).await.unwrap();
    let mut offer = handshake_request("hs", "reader-fence");
    if let gateway::ProtocolRequest::ProtocolHandshake { params, .. } = &mut offer {
        params.event_read = Some(true);
    }
    send_request(&mut socket, offer).await;
    let hs: gateway::HandshakeResponse = response_result(next_response(&mut socket, "hs").await);

    // Client cursor starts before any events for "event-first".
    let baseline = host.gateway.current_event_cursor();
    // Trigger events for "event-first" directly on the Host (simulating unconsumed backlog
    // accumulated while the phone hadn't called event.read yet).
    let _ = gateway::ProtocolServer::conversation_get(
        host.gateway.as_ref(),
        gateway::ConversationGetRequest {
            conversation: conversation_resource("event-first"),
            cursor: None,
            limit: None,
        },
    )
    .await
    .unwrap();
    // Wait briefly until those events have entered the Gateway event bus.
    tokio::time::timeout(Duration::from_secs(2), async {
        while host.gateway.current_event_cursor() == baseline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // Now the phone opens "event-first" via native conversation.get (using an id that does not emit new events?
    // "event-first" emits during get, so instead open a fresh conversation "snapshot-only" — wait: "event-first"
    // already emitted its events BEFORE this second conversation.get, so its earlier seq <= snapshot_cursor!).
    let before_second_get = host.gateway.current_event_cursor();
    send_request(
        &mut socket,
        gateway::ProtocolRequest::ConversationGet {
            jsonrpc: "2.0".into(),
            id: "get-native".into(),
            params: gateway::ConversationGetRequest {
                conversation: conversation_resource("event-first"),
                cursor: None,
                limit: None,
            },
        },
    )
    .await;
    let snap: gateway::ConversationGetResponse =
        response_result(next_response(&mut socket, "get-native").await);
    assert_eq!(snap.snapshot_cursor, before_second_get);

    // Now the phone reads from `baseline`, pinned up to `before_second_get`:
    // all stale "event-first" events at seq <= snapshot_cursor must be skipped while
    // `through_cursor` still advances to `before_second_get`!
    send_request(
        &mut socket,
        gateway::ProtocolRequest::EventRead {
            jsonrpc: "2.0".into(),
            id: "read-fenced".into(),
            params: gateway::EventReadRequest {
                after_cursor: baseline,
                until_cursor: Some(before_second_get.clone()),
                inventory_epoch: hs.inventory_epoch.clone().unwrap(),
            },
        },
    )
    .await;
    let page: gateway::EventReadResponse =
        response_result(next_response(&mut socket, "read-fenced").await);
    assert!(!page.refresh_required);
    assert_eq!(page.through_cursor, before_second_get);
    let has_stale_event_first = page.events.iter().any(|raw| {
        let Ok(ev) = serde_json::from_value::<gateway::ProtocolEvent>(
            serde_json::to_value(raw).unwrap(),
        ) else {
            return false;
        };
        matches!(
            &ev,
            gateway::ProtocolEvent::ConversationUpserted { params, .. }
                if params.payload.conversation.resource.native_resource_id == "event-first"
        ) || matches!(
            &ev,
            gateway::ProtocolEvent::TurnOutputDelta { params, .. }
                if params.payload.conversation.native_resource_id == "event-first"
        )
    });
    assert!(
        !has_stale_event_first,
        "stale <= snapshot_cursor events for event-first must be skipped: {:?}",
        page.events
    );

    socket.close(None).await.unwrap();
    server.shutdown().await.unwrap();
    host.manager.shutdown().await;
}
