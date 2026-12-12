use super::*;

/// A socket retains only the last page boundaries. A lost reply can be retried
/// within its original bounds. Handover starts a new reader in the same Host epoch.
#[derive(Default)]
pub(super) struct PageFence {
    last: Option<(String, String, String)>,
}

impl PageFence {
    pub(super) fn accept(&self, params: &mut gateway::EventReadRequest) -> bool {
        let Some((after, through, until)) = &self.last else {
            return true;
        };
        if &params.after_cursor == through {
            return params
                .until_cursor
                .as_ref()
                .is_none_or(|requested| requested == until);
        }
        if &params.after_cursor == after
            && params
                .until_cursor
                .as_ref()
                .is_none_or(|requested| requested == until)
        {
            params.until_cursor = Some(until.clone());
            return true;
        }
        false
    }

    pub(super) fn is_retry(&self, after_cursor: &str) -> bool {
        self.last
            .as_ref()
            .is_some_and(|(after, through, _)| after == after_cursor && through != after_cursor)
    }
}

pub(super) async fn respond(
    reader: Arc<ProviderGatewayService>,
    request: gateway::ProtocolRequest,
    fence: Arc<Mutex<PageFence>>,
    snapshot_fences: Arc<Mutex<snapshot_fence::SnapshotFences>>,
    links: Arc<Mutex<SessionTraceLinks>>,
    active: Arc<AtomicBool>,
    outbound: mpsc::Sender<GatewayFrame>,
    mut stop: watch::Receiver<bool>,
) -> bool {
    let gateway::ProtocolRequest::EventRead {
        jsonrpc,
        id,
        params,
    } = request
    else {
        return false;
    };
    let after = params.after_cursor.clone();
    let is_retry = fence.lock().unwrap().is_retry(&after);
    if !is_retry {
        if let Ok(mut fences) = snapshot_fences.lock() {
            fences.prune_through(&after);
        }
    }
    let read_result = tokio::select! {
        _ = stop.changed() => return true,
        result = reader.read_events_filtered(params, |event, seq| {
            snapshot_fences
                .lock()
                .ok()
                .is_none_or(|fences| !fences.should_skip(event, seq))
        }) => result,
    };
    let mut response = match read_result {
        Ok(page) => match serde_json::to_value(page) {
            Ok(result) => gateway::JsonRpcResponse {
                jsonrpc,
                id: Some(id),
                response: gateway::JsonRpcResponsePayload::Ok { result },
            },
            Err(error) => json_rpc_error_response(
                jsonrpc,
                Some(id),
                protocol_error("gateway_event_encoding_failed", error.to_string(), false),
            ),
        },
        Err(error) => json_rpc_error_response(jsonrpc, Some(id), error),
    };
    if !active.load(Ordering::SeqCst) {
        response = json_rpc_error_response(
            "2.0".into(),
            response.id,
            protocol_error("channel_not_active", "Channel is no longer active", true),
        );
    } else if let gateway::JsonRpcResponsePayload::Ok { result } = &mut response.response {
        let (Some(through), Some(until)) = (
            result["throughCursor"].as_str(),
            result["untilCursor"].as_str(),
        ) else {
            return false;
        };
        fence.lock().unwrap().last = Some((after, through.to_owned(), until.to_owned()));
        if let Some(events) = result["events"].as_array_mut() {
            if let Ok(mut links) = links.lock() {
                if !links.by_turn.is_empty() || !links.pending_by_conversation.is_empty() {
                    for raw in events {
                        if let Ok(event) = serde_json::from_value(raw.clone()) {
                            if let Some(context) = links.observe_event(&event) {
                                raw["meta"] = serde_json::json!(context);
                            }
                        }
                    }
                }
            }
        }
    }
    match serde_json::to_string(&response) {
        Ok(text) => enqueue_outbound(&outbound, GatewayFrame::text(text)).await,
        Err(_) => false,
    }
}
