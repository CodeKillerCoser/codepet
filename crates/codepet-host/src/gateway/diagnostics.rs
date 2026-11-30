//! Capture only routing and operation metadata at the authenticated boundary.
use super::*;
use crate::provider_diagnostics::Operation;
use serde_json::json;

pub(super) fn request_operation(
    caller: &str,
    request: &gateway::ProtocolRequest,
) -> Option<Operation> {
    use gateway::ProtocolRequest as R;
    let (conversation, turn) = match request {
        R::TurnSteer { params, .. } => (&params.conversation, Some(&params.turn)),
        R::TurnInterrupt { params, .. } => (&params.conversation, Some(&params.turn)),
        R::ConversationInputQueueSteer { params, .. } => (&params.conversation, Some(&params.turn)),
        R::ConversationReleaseInteraction { params, .. } => (&params.conversation, None),
        _ => return None,
    };
    Some(Operation::start(
        "gateway.control_request",
        json!({
            "callerScope":caller,"requestId":request.id(),"method":request.method().as_str(),
            "instanceId":conversation.provider_id,"conversationId":conversation.native_resource_id,
            "turnId":turn.map(|t| &t.native_resource_id)
        }),
    ))
}
