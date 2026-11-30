//! Active-turn control; steering never invokes interruption.
use super::*;

impl PluginManager {
    pub async fn conversation_release_interaction(
        &self,
        request: codepet_provider_sdk::ConversationReleaseInteractionRequest,
    ) -> HostResult<codepet_provider_sdk::ConversationReleaseInteractionResponse> {
        validate_provider_resource_identity(&request.conversation)?;
        let route = route_from_provider_resource(&request.conversation);
        self.record_lifecycle_request(&route.provider_plugin_id, "explicit_release_interaction")
            .await;
        let (_, process, instance) = self.instance_context(&route).await?;
        ensure_capability(&instance, ProtocolMethod::ConversationReleaseInteraction)?;
        process
            .client()
            .conversation_release_interaction(request)
            .await
            .map_err(HostError::from)
    }

    pub async fn turn_steer(&self, request: TurnSteerRequest) -> HostResult<TurnSteerResponse> {
        let mut operation = crate::provider_diagnostics::Operation::start(
            "provider.turn_control",
            serde_json::json!({
                "method":"turn.steer","pluginId":request.conversation.provider_plugin_id,
                "instanceId":request.conversation.provider_instance_id,
                "conversationId":request.conversation.native_resource_id,"turnId":request.turn.native_resource_id
            }),
        );
        let result: HostResult<_> = async {
            validate_provider_resource_identity(&request.conversation)?;
            validate_provider_resource_identity(&request.turn)?;
            validate_same_provider_resource_route(&request.conversation, &request.turn)?;
            let expected_conversation = request.conversation.clone();
            let expected_turn = request.turn.clone();
            let route = route_from_provider_resource(&expected_conversation);
            let (_, process, instance) = self.routing_context(&route).await?;
            operation.context("pid", serde_json::json!(process.process_id()));
            ensure_capability(&instance, ProtocolMethod::TurnSteer)?;
            let response = process
                .client()
                .turn_steer(request)
                .await
                .map_err(HostError::from)?;
            validate_turn_routes(&response.turn, &route)?;
            validate_provider_response_resource(
                &response.turn.resource,
                &expected_turn,
                "turn.steer",
            )?;
            validate_provider_response_resource(
                &response.turn.conversation,
                &expected_conversation,
                "turn.steer conversation",
            )?;
            Ok(response)
        }
        .await;
        operation.finish(result.as_ref().err().map(|e| e.code.as_str()));
        result
    }

    pub async fn turn_interrupt(
        &self,
        request: TurnInterruptRequest,
    ) -> HostResult<TurnInterruptResponse> {
        let mut operation = crate::provider_diagnostics::Operation::start(
            "provider.turn_control",
            serde_json::json!({
                "method":"turn.interrupt","pluginId":request.conversation.provider_plugin_id,
                "instanceId":request.conversation.provider_instance_id,
                "conversationId":request.conversation.native_resource_id,"turnId":request.turn.native_resource_id
            }),
        );
        let result: HostResult<_> = async {
            validate_provider_resource_identity(&request.conversation)?;
            validate_provider_resource_identity(&request.turn)?;
            validate_same_provider_resource_route(&request.conversation, &request.turn)?;
            let expected_conversation = request.conversation.clone();
            let expected_turn = request.turn.clone();
            let route = route_from_provider_resource(&expected_conversation);
            let (_, process, instance) = self.routing_context(&route).await?;
            operation.context("pid", serde_json::json!(process.process_id()));
            ensure_capability(&instance, ProtocolMethod::TurnInterrupt)?;
            let response = process
                .client()
                .turn_interrupt(request)
                .await
                .map_err(HostError::from)?;
            validate_turn_routes(&response.turn, &route)?;
            validate_provider_response_resource(
                &response.turn.resource,
                &expected_turn,
                "turn.interrupt",
            )?;
            validate_provider_response_resource(
                &response.turn.conversation,
                &expected_conversation,
                "turn.interrupt conversation",
            )?;
            Ok(response)
        }
        .await;
        operation.finish(result.as_ref().err().map(|e| e.code.as_str()));
        result
    }
}
