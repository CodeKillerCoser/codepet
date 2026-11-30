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
