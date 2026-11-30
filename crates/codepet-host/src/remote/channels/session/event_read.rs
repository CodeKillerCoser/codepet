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
}

pub(super) async fn respond(
    reader: Arc<ProviderGatewayService>,
    request: gateway::ProtocolRequest,
    fence: Arc<Mutex<PageFence>>,
    links: Arc<Mutex<SessionTraceLinks>>,
    active: Arc<AtomicBool>,
    outbound: mpsc::Sender<GatewayFrame>,
    mut stop: watch::Receiver<bool>,
) -> bool {
    let gateway::ProtocolRequest::EventRead { params, .. } = &request else {
        return false;
    };
    let after = params.after_cursor.clone();
    let mut response = tokio::select! {
        _ = stop.changed() => return true,
        response = gateway::dispatch(reader.as_ref(), request) => response,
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
