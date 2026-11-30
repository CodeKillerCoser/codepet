//! Provider boundary validation and route helpers.
use super::*;

pub(super) fn validate_negotiated_descriptor(
    catalog: &PluginDescriptor,
    supported: &ProtocolVersionOffer,
    selection: &codepet_provider_sdk::ProtocolVersionSelection,
    reported: &ProviderPluginDescriptor,
) -> HostResult<()> {
    supported
        .validate_selection(selection)
        .map_err(|error| HostError::new("provider_protocol_version_mismatch", error.message))?;
    if selection.offer() != reported.protocol {
        return Err(HostError::new(
            "provider_protocol_version_mismatch",
            "Initialize range differs from Provider descriptor",
        ));
    }
    if reported.plugin_id != catalog.plugin_id {
        return Err(HostError::new(
            "provider_plugin_id_mismatch",
            "Provider initialize response does not match the catalog plugin id",
        )
        .with_detail("catalogPluginId", catalog.plugin_id.clone())
        .with_detail("reportedPluginId", reported.plugin_id.clone()));
    }
    reported.validate_instance_kinds().map_err(HostError::from)
}

pub(super) fn validate_describe_descriptor(
    initialized: &ProviderPluginDescriptor,
    described: &ProviderPluginDescriptor,
) -> HostResult<()> {
    described
        .validate_instance_kinds()
        .map_err(HostError::from)?;
    if initialized != described {
        return Err(HostError::new(
            "provider_descriptor_changed",
            "Provider describe response differs from initialize response",
        ));
    }
    Ok(())
}

pub(super) fn validate_instance_response(
    record: &ProviderInstanceRecord,
    instance: &ProviderInstance,
) -> HostResult<()> {
    validate_route_identity(&instance.route)?;
    if instance.route != record.route()
        || instance.plugin_id != record.plugin_id
        || instance.instance_kind != record.instance_kind
    {
        return Err(HostError::new(
            "provider_instance_response_mismatch",
            "Provider returned an instance for a different route, plugin, or kind",
        )
        .with_detail("expectedPluginId", record.plugin_id.clone())
        .with_detail("expectedInstanceId", record.instance_id.clone()));
    }
    Ok(())
}

pub(super) fn ensure_capability(
    instance: &ProviderInstance,
    method: ProtocolMethod,
) -> HostResult<()> {
    let Some(capability) = method.capability() else {
        return Ok(());
    };
    if instance.capabilities.methods.contains(&capability) {
        return Ok(());
    }
    Err(HostError::new(
        "provider_capability_unsupported",
        format!(
            "Provider instance does not support method: {}",
            method.as_str()
        ),
    )
    .with_detail(
        "providerInstanceId",
        instance.route.provider_instance_id.clone(),
    )
    .with_detail("method", method.as_str().to_string()))
}

pub(super) fn event_provider_id(event: &ProtocolEvent) -> HostResult<&str> {
    let provider_id = match event {
        ProtocolEvent::EventConversationActiveChanged { params, .. } => {
            params.conversation.provider_instance_id.as_str()
        }
        ProtocolEvent::EventConversationUnreadChanged { params, .. } => {
            params.conversation.provider_instance_id.as_str()
        }
        ProtocolEvent::EventConversationDeleted { params, .. } => {
            params.conversation.provider_instance_id.as_str()
        }
        ProtocolEvent::RuntimeInventoryChanged { .. } => {
            return Err(HostError::new(
                "invalid_provider_event",
                "Notification uses a subscription",
            ))
        }
        ProtocolEvent::EventInstanceStatusChanged { .. } => {
            return Err(HostError::new(
                "invalid_provider_event",
                "Instance status events use their explicit Provider route",
            ));
        }
        ProtocolEvent::EventProjectChanged { params, .. } => {
            params.project.provider_instance_id.as_str()
        }
        ProtocolEvent::EventConversationUpserted { params, .. } => {
            params.conversation.resource.provider_id.as_str()
        }
        ProtocolEvent::EventConversationItemUpserted { params, .. } => params
            .item
            .as_ref()
            .and_then(conversation_item_resource)
            .or(params.conversation.as_ref())
            .ok_or_else(|| {
                HostError::new(
                    "invalid_provider_event",
                    "Item invalidation requires a conversation route",
                )
            })?
            .provider_id
            .as_str(),
        ProtocolEvent::EventTurnUpserted { params, .. } => {
            params.turn.resource.provider_id.as_str()
        }
        ProtocolEvent::EventTurnOutputDelta { params, .. } => {
            params.turn.provider_instance_id.as_str()
        }
        ProtocolEvent::EventApprovalRequested { params, .. } => {
            params.approval.resource.provider_id.as_str()
        }
        ProtocolEvent::EventApprovalResolved { params, .. } => {
            params.approval.resource.provider_id.as_str()
        }
    };
    if provider_id.trim().is_empty() {
        return Err(HostError::new(
            "invalid_provider_resource",
            "Provider event resource providerId must not be empty",
        ));
    }
    Ok(provider_id)
}

pub(super) fn validate_item_update(
    params: &codepet_provider_sdk::ConversationItemUpsertedEvent,
    route: &ProviderInstanceRoute,
) -> HostResult<()> {
    if params
        .update_id
        .as_ref()
        .is_some_and(|id| id.trim().is_empty())
    {
        return Err(HostError::new(
            "invalid_provider_event",
            "Content update identity must not be empty",
        ));
    }
    if let Some(conversation) = &params.conversation {
        validate_resource_route(conversation, route)?;
    }
    if let Some(item) = &params.item {
        let Some(item_conversation) = conversation_item_conversation(item) else {
            return Ok(());
        };
        if params
            .conversation
            .as_ref()
            .is_some_and(|conversation| conversation != item_conversation)
        {
            return Err(HostError::new(
                "invalid_provider_event",
                "Item and invalidation conversation routes differ",
            ));
        }
        validate_conversation_items(std::slice::from_ref(item), item_conversation, route)
    } else if params.conversation.is_some() {
        Ok(())
    } else {
        Err(HostError::new(
            "invalid_provider_event",
            "Item invalidation requires a conversation route",
        ))
    }
}

pub(super) fn validate_event_routes(
    event: &ProtocolEvent,
    route: &ProviderInstanceRoute,
    record: &ProviderInstanceRecord,
) -> HostResult<()> {
    match event {
        ProtocolEvent::EventConversationActiveChanged { params, .. } => {
            validate_provider_resource_route(&params.conversation, route)
        }
        ProtocolEvent::EventConversationUnreadChanged { params, .. } => {
            if params.reader_scope.trim().is_empty() {
                return Err(HostError::new(
                    "invalid_provider_event",
                    "Unread event requires a reader scope",
                ));
            }
            validate_provider_resource_route(&params.conversation, route)
        }
        ProtocolEvent::EventConversationDeleted { params, .. } => {
            validate_provider_resource_route(&params.conversation, route)
        }
        ProtocolEvent::RuntimeInventoryChanged { .. } => Err(HostError::new(
            "invalid_provider_event",
            "Notification uses a subscription",
        )),
        ProtocolEvent::EventInstanceStatusChanged { params, .. } => {
            validate_instance_response(record, &params.instance)
        }
        ProtocolEvent::EventProjectChanged { params, .. } => {
            validate_provider_resource_route(&params.project, route)
        }
        ProtocolEvent::EventConversationUpserted { params, .. } => {
            validate_conversation_routes(&params.conversation, route)
        }
        ProtocolEvent::EventConversationItemUpserted { params, .. } => {
            validate_item_update(params, route)
        }
        ProtocolEvent::EventTurnUpserted { params, .. } => {
            validate_turn_routes(&params.turn, route)
        }
        ProtocolEvent::EventTurnOutputDelta { params, .. } => {
            validate_provider_resource_route(&params.turn, route)?;
            validate_provider_resource_route(&params.conversation, route)?;
            if params.item_id.trim().is_empty() || params.content_id.trim().is_empty() {
                return Err(HostError::new(
                    "invalid_turn_output_delta",
                    "Provider output deltas require non-empty item and content identities",
                ));
            }
            Ok(())
        }
        ProtocolEvent::EventApprovalRequested { params, .. } => {
            validate_approval_routes(&params.approval, route)
        }
        ProtocolEvent::EventApprovalResolved { params, .. } => {
            validate_approval_routes(&params.approval, route)
        }
    }
}

pub(super) fn validate_conversation_routes(
    conversation: &codepet_provider_sdk::Conversation,
    route: &ProviderInstanceRoute,
) -> HostResult<()> {
    validate_resource_route(&conversation.resource, route)?;
    if let Some(project) = conversation.project.as_ref() {
        validate_resource_route(project, route)?;
    }
    if let Some(turn) = conversation.active_turn.as_ref() {
        validate_turn_routes(turn, route)?;
        validate_exact_agent_resource(
            &turn.conversation,
            &conversation.resource,
            "conversation active turn",
        )?;
    }
    Ok(())
}

pub(super) fn validate_project_routes(
    project: &codepet_provider_sdk::Project,
    route: &ProviderInstanceRoute,
) -> HostResult<()> {
    validate_resource_route(&project.resource, route)?;
    if project.name.trim().is_empty()
        || project.roots.is_empty()
        || project.roots.iter().any(|root| root.path.trim().is_empty())
        || !(-9_007_199_254_740_991..=9_007_199_254_740_991).contains(&project.position)
        || project.created_at > 9_007_199_254_740_991
        || project.updated_at > 9_007_199_254_740_991
    {
        return Err(HostError::new(
            "provider_response_invalid",
            "Provider returned a project with invalid fields",
        ));
    }
    Ok(())
}

pub(super) fn validate_conversation_items(
    items: &[codepet_provider_sdk::ConversationItem],
    conversation: &RoutedResourceId,
    route: &ProviderInstanceRoute,
) -> HostResult<()> {
    let mut item_ids = BTreeSet::new();
    let mut content_ids = BTreeSet::new();
    for item in items {
        let (Some(resource), Some(turn), Some(item_conversation)) = (
            conversation_item_resource(item),
            conversation_item_turn(item),
            conversation_item_conversation(item),
        ) else {
            continue;
        };
        validate_resource_route(resource, route)?;
        validate_resource_route(turn, route)?;
        validate_resource_route(item_conversation, route)?;
        validate_exact_agent_resource(
            item_conversation,
            conversation,
            "conversation history item",
        )?;
        if !item_ids.insert(resource.native_resource_id.as_str()) {
            return Err(HostError::new(
                "duplicate_conversation_item",
                "Provider conversation history contains a duplicate item identity",
            ));
        }
        for content in conversation_item_contents(item) {
            let Some(content_id) = conversation_content_id(content) else {
                continue;
            };
            if content_id.trim().is_empty() {
                return Err(HostError::new(
                    "invalid_conversation_content",
                    "Provider conversation history contains an empty content identity",
                ));
            }
            if !content_ids.insert(content_id) {
                return Err(HostError::new(
                    "duplicate_conversation_content",
                    "Provider conversation history contains a duplicate content identity",
                ));
            }
        }
        if let Some(related_item) = conversation_item_related_item(item) {
            validate_resource_route(related_item, route)?;
        }
        if let Some(approval) = conversation_item_approval(item) {
            validate_approval_routes(approval, route)?;
            validate_exact_agent_resource(&approval.resource, resource, "history approval")?;
            validate_exact_agent_resource(&approval.turn, turn, "history approval turn")?;
            validate_exact_agent_resource(
                &approval.conversation,
                conversation,
                "history approval conversation",
            )?;
        }
    }
    Ok(())
}

pub(super) fn conversation_item_resource(
    item: &codepet_provider_sdk::ConversationItem,
) -> Option<&RoutedResourceId> {
    match item {
        codepet_provider_sdk::ConversationItem::MessageConversationItem(item) => {
            Some(&item.resource)
        }
        codepet_provider_sdk::ConversationItem::ReasoningConversationItem(item) => {
            Some(&item.resource)
        }
        codepet_provider_sdk::ConversationItem::CommandConversationItem(item) => {
            Some(&item.resource)
        }
        codepet_provider_sdk::ConversationItem::FileChangeConversationItem(item) => {
            Some(&item.resource)
        }
        codepet_provider_sdk::ConversationItem::ToolConversationItem(item) => Some(&item.resource),
        codepet_provider_sdk::ConversationItem::ApprovalConversationItem(item) => {
            Some(&item.resource)
        }
        codepet_provider_sdk::ConversationItem::UnknownConversationItem(item) => {
            Some(&item.resource)
        }
        codepet_provider_sdk::ConversationItem::Unrecognized(_) => None,
    }
}

pub(super) fn conversation_item_turn(
    item: &codepet_provider_sdk::ConversationItem,
) -> Option<&RoutedResourceId> {
    match item {
        codepet_provider_sdk::ConversationItem::MessageConversationItem(item) => Some(&item.turn),
        codepet_provider_sdk::ConversationItem::ReasoningConversationItem(item) => Some(&item.turn),
        codepet_provider_sdk::ConversationItem::CommandConversationItem(item) => Some(&item.turn),
        codepet_provider_sdk::ConversationItem::FileChangeConversationItem(item) => {
            Some(&item.turn)
        }
        codepet_provider_sdk::ConversationItem::ToolConversationItem(item) => Some(&item.turn),
        codepet_provider_sdk::ConversationItem::ApprovalConversationItem(item) => Some(&item.turn),
        codepet_provider_sdk::ConversationItem::UnknownConversationItem(item) => Some(&item.turn),
        codepet_provider_sdk::ConversationItem::Unrecognized(_) => None,
    }
}

pub(super) fn conversation_item_conversation(
    item: &codepet_provider_sdk::ConversationItem,
) -> Option<&RoutedResourceId> {
    match item {
        codepet_provider_sdk::ConversationItem::MessageConversationItem(item) => {
            Some(&item.conversation)
        }
        codepet_provider_sdk::ConversationItem::ReasoningConversationItem(item) => {
            Some(&item.conversation)
        }
        codepet_provider_sdk::ConversationItem::CommandConversationItem(item) => {
            Some(&item.conversation)
        }
        codepet_provider_sdk::ConversationItem::FileChangeConversationItem(item) => {
            Some(&item.conversation)
        }
        codepet_provider_sdk::ConversationItem::ToolConversationItem(item) => {
            Some(&item.conversation)
        }
        codepet_provider_sdk::ConversationItem::ApprovalConversationItem(item) => {
            Some(&item.conversation)
        }
        codepet_provider_sdk::ConversationItem::UnknownConversationItem(item) => {
            Some(&item.conversation)
        }
        codepet_provider_sdk::ConversationItem::Unrecognized(_) => None,
    }
}

pub(super) fn conversation_item_contents(
    item: &codepet_provider_sdk::ConversationItem,
) -> &[codepet_provider_sdk::ContentBlock] {
    match item {
        codepet_provider_sdk::ConversationItem::MessageConversationItem(item) => &item.contents,
        codepet_provider_sdk::ConversationItem::ReasoningConversationItem(item) => &item.contents,
        codepet_provider_sdk::ConversationItem::FileChangeConversationItem(item) => &item.contents,
        codepet_provider_sdk::ConversationItem::CommandConversationItem(item) => {
            tool_outcome_contents(&item.tool)
        }
        codepet_provider_sdk::ConversationItem::ToolConversationItem(item) => {
            tool_outcome_contents(&item.tool)
        }
        codepet_provider_sdk::ConversationItem::ApprovalConversationItem(_)
        | codepet_provider_sdk::ConversationItem::UnknownConversationItem(_)
        | codepet_provider_sdk::ConversationItem::Unrecognized(_) => &[],
    }
}

pub(super) fn tool_outcome_contents(
    tool: &codepet_provider_sdk::ToolInvocation,
) -> &[codepet_provider_sdk::ContentBlock] {
    match tool.outcome.as_ref() {
        Some(codepet_provider_sdk::ToolOutcome::ToolSuccessOutcome(outcome)) => &outcome.content,
        Some(codepet_provider_sdk::ToolOutcome::ToolFailureOutcome(outcome)) => &outcome.content,
        Some(codepet_provider_sdk::ToolOutcome::Unrecognized(_)) | None => &[],
    }
}

pub(super) fn conversation_content_id(
    content: &codepet_provider_sdk::ContentBlock,
) -> Option<&str> {
    match content {
        codepet_provider_sdk::ContentBlock::TextContentBlock(content) => Some(&content.content_id),
        codepet_provider_sdk::ContentBlock::ReasoningSummaryContentBlock(content) => {
            Some(&content.content_id)
        }
        codepet_provider_sdk::ContentBlock::OutputContentBlock(content) => {
            Some(&content.content_id)
        }
        codepet_provider_sdk::ContentBlock::ActivitySummaryContentBlock(content) => {
            Some(&content.content_id)
        }
        codepet_provider_sdk::ContentBlock::StructuredJsonContentBlock(content) => {
            Some(&content.content_id)
        }
        codepet_provider_sdk::ContentBlock::ImageContentBlock(content) => Some(&content.content_id),
        codepet_provider_sdk::ContentBlock::AudioContentBlock(content) => Some(&content.content_id),
        codepet_provider_sdk::ContentBlock::ResourceLinkContentBlock(content) => {
            Some(&content.content_id)
        }
        codepet_provider_sdk::ContentBlock::EmbeddedResourceContentBlock(content) => {
            Some(&content.content_id)
        }
        codepet_provider_sdk::ContentBlock::Unrecognized(_) => None,
    }
}

pub(super) fn conversation_item_related_item(
    item: &codepet_provider_sdk::ConversationItem,
) -> Option<&RoutedResourceId> {
    match item {
        codepet_provider_sdk::ConversationItem::ApprovalConversationItem(item) => {
            item.related_item.as_ref()
        }
        _ => None,
    }
}

pub(super) fn conversation_item_approval(
    item: &codepet_provider_sdk::ConversationItem,
) -> Option<&codepet_provider_sdk::Approval> {
    match item {
        codepet_provider_sdk::ConversationItem::ApprovalConversationItem(item) => {
            Some(&item.approval)
        }
        _ => None,
    }
}

pub(super) fn validate_turn_routes(
    turn: &codepet_provider_sdk::TurnTask,
    route: &ProviderInstanceRoute,
) -> HostResult<()> {
    validate_resource_route(&turn.resource, route)?;
    validate_resource_route(&turn.conversation, route)
}

pub(super) fn validate_approval_routes(
    approval: &codepet_provider_sdk::Approval,
    route: &ProviderInstanceRoute,
) -> HostResult<()> {
    validate_resource_route(&approval.resource, route)?;
    validate_resource_route(&approval.conversation, route)?;
    validate_resource_route(&approval.turn, route)
}

pub(super) fn validate_resource_route(
    resource: &RoutedResourceId,
    route: &ProviderInstanceRoute,
) -> HostResult<()> {
    validate_agent_resource_identity(resource)?;
    if resource.provider_id != route.provider_instance_id {
        return Err(HostError::new(
            "provider_resource_route_mismatch",
            "Provider returned a resource owned by a different Provider instance",
        )
        .with_detail("expectedProviderId", route.provider_instance_id.clone())
        .with_detail("actualProviderId", resource.provider_id.clone()));
    }
    Ok(())
}

pub(super) fn validate_provider_resource_route(
    resource: &ProviderResourceId,
    route: &ProviderInstanceRoute,
) -> HostResult<()> {
    validate_provider_resource_identity(resource)?;
    if resource.device_id != route.device_id
        || resource.provider_plugin_id != route.provider_plugin_id
        || resource.provider_instance_id != route.provider_instance_id
    {
        return Err(HostError::new(
            "provider_resource_route_mismatch",
            "Provider request resource targets a different device, plugin, or instance",
        ));
    }
    Ok(())
}

pub(super) fn validate_route_identity(route: &ProviderInstanceRoute) -> HostResult<()> {
    if route.device_id.trim().is_empty()
        || route.provider_plugin_id.trim().is_empty()
        || route.provider_instance_id.trim().is_empty()
    {
        return Err(HostError::new(
            "invalid_provider_route",
            "Provider route deviceId, providerPluginId, and providerInstanceId must not be empty",
        )
        .with_detail("deviceId", route.device_id.clone())
        .with_detail("providerPluginId", route.provider_plugin_id.clone())
        .with_detail("providerInstanceId", route.provider_instance_id.clone()));
    }
    Ok(())
}

pub(super) fn validate_provider_resource_identity(resource: &ProviderResourceId) -> HostResult<()> {
    validate_route_identity(&route_from_provider_resource(resource))?;
    if resource.native_resource_id.trim().is_empty() {
        return Err(HostError::new(
            "invalid_provider_resource",
            "Provider nativeResourceId must not be empty",
        )
        .with_detail("deviceId", resource.device_id.clone())
        .with_detail("providerPluginId", resource.provider_plugin_id.clone())
        .with_detail("providerInstanceId", resource.provider_instance_id.clone()));
    }
    Ok(())
}

pub(super) fn validate_agent_resource_identity(resource: &RoutedResourceId) -> HostResult<()> {
    if resource.provider_id.trim().is_empty() || resource.native_resource_id.trim().is_empty() {
        return Err(HostError::new(
            "invalid_provider_resource",
            "Provider response resource requires non-empty providerId and nativeResourceId",
        )
        .with_detail("providerId", resource.provider_id.clone())
        .with_detail("nativeResourceId", resource.native_resource_id.clone()));
    }
    Ok(())
}

pub(super) fn validate_provider_response_resource(
    actual: &RoutedResourceId,
    expected: &ProviderResourceId,
    operation: &str,
) -> HostResult<()> {
    if actual.provider_id == expected.provider_instance_id
        && actual.native_resource_id == expected.native_resource_id
    {
        return Ok(());
    }
    Err(HostError::new(
        "provider_resource_identity_mismatch",
        format!("Provider {operation} response changed the requested resource identity"),
    )
    .with_detail(
        "expectedNativeResourceId",
        expected.native_resource_id.clone(),
    )
    .with_detail("actualNativeResourceId", actual.native_resource_id.clone()))
}

pub(super) fn validate_exact_agent_resource(
    actual: &RoutedResourceId,
    expected: &RoutedResourceId,
    operation: &str,
) -> HostResult<()> {
    if actual == expected {
        return Ok(());
    }
    Err(HostError::new(
        "provider_resource_identity_mismatch",
        format!("Provider {operation} response changed the resource identity"),
    )
    .with_detail(
        "expectedNativeResourceId",
        expected.native_resource_id.clone(),
    )
    .with_detail("actualNativeResourceId", actual.native_resource_id.clone()))
}

pub(super) fn route_from_provider_resource(resource: &ProviderResourceId) -> ProviderInstanceRoute {
    ProviderInstanceRoute {
        device_id: resource.device_id.clone(),
        provider_plugin_id: resource.provider_plugin_id.clone(),
        provider_instance_id: resource.provider_instance_id.clone(),
    }
}

pub(super) fn agent_resource_from_provider(resource: &ProviderResourceId) -> RoutedResourceId {
    RoutedResourceId {
        provider_id: resource.provider_instance_id.clone(),
        native_resource_id: resource.native_resource_id.clone(),
    }
}

pub(super) fn validate_same_provider_resource_route(
    left: &ProviderResourceId,
    right: &ProviderResourceId,
) -> HostResult<()> {
    if left.device_id == right.device_id
        && left.provider_plugin_id == right.provider_plugin_id
        && left.provider_instance_id == right.provider_instance_id
    {
        return Ok(());
    }
    Err(HostError::new(
        "provider_resource_route_mismatch",
        "Provider resources target different device, plugin, or instance routes",
    ))
}

pub(super) fn with_restart_stop_diagnostic(
    error: HostError,
    stop_error: Option<&HostError>,
) -> HostError {
    let Some(stop_error) = stop_error else {
        return error;
    };
    error
        .with_detail("gracefulStopCode", stop_error.code.clone())
        .with_detail("gracefulStopMessage", stop_error.message.clone())
}

pub(super) fn start_cancelled() -> HostError {
    HostError::new(
        "provider_start_cancelled",
        "Provider startup was superseded by shutdown",
    )
    .retryable(true)
}

pub(super) fn provider_manager_shutting_down() -> HostError {
    HostError::new(
        "provider_manager_shutting_down",
        "Provider Manager is shutting down",
    )
    .retryable(true)
}

pub(super) fn provider_plugin_disabled(plugin_id: &str) -> HostError {
    HostError::new(
        "provider_plugin_disabled",
        format!("Provider plugin is disabled: {plugin_id}"),
    )
    .with_detail("pluginId", plugin_id.to_string())
}

pub(super) fn provider_instance_disabled(record: &ProviderInstanceRecord) -> HostError {
    HostError::new(
        "provider_instance_disabled",
        format!("Provider instance is disabled: {}", record.instance_id),
    )
    .with_detail("pluginId", record.plugin_id.clone())
    .with_detail("providerInstanceId", record.instance_id.clone())
}

pub(super) fn unknown_plugin(plugin_id: &str) -> HostError {
    HostError::new(
        "unknown_provider_plugin",
        format!("Provider plugin is not registered: {plugin_id}"),
    )
    .with_detail("pluginId", plugin_id.to_string())
}

pub(super) fn update_channel_error() -> HostError {
    HostError::new(
        "provider_gateway_update_unavailable",
        "Provider Gateway update consumer is unavailable",
    )
    .retryable(true)
}

#[cfg(test)]
mod conversation_item_validation_tests {
    use super::*;
    use serde_json::json;

    fn route() -> ProviderInstanceRoute {
        ProviderInstanceRoute {
            device_id: "device-test".to_string(),
            provider_plugin_id: "dev.codepet.test".to_string(),
            provider_instance_id: "instance-test".to_string(),
        }
    }

    fn resource(native_id: &str) -> serde_json::Value {
        json!({
            "providerId": "instance-test", "nativeResourceId": native_id,
        })
    }

    fn item_values() -> Vec<serde_json::Value> {
        vec![
            json!({"resource": resource("message"), "turn": resource("turn"), "conversation": resource("conversation"), "kind": "message", "status": "completed", "role": "assistant", "contents": [{"contentId": "message:text", "kind": "text", "text": "text"}]}),
            json!({"resource": resource("reasoning"), "turn": resource("turn"), "conversation": resource("conversation"), "kind": "reasoning", "status": "completed", "contents": [{"contentId": "reasoning:summary", "kind": "reasoning-summary", "text": "summary"}]}),
            json!({"resource": resource("command"), "turn": resource("turn"), "conversation": resource("conversation"), "kind": "command", "status": "completed", "tool": {"callId": "call-command", "name": "shell", "category": "command", "origin": {"kind": "builtin"}, "input": {"kind": "command", "command": "pwd"}, "outcome": {"kind": "success", "content": [{"contentId": "command:output", "kind": "output", "text": "out"}]}}}),
            json!({"resource": resource("file"), "turn": resource("turn"), "conversation": resource("conversation"), "kind": "file-change", "status": "completed", "contents": [{"contentId": "file:output", "kind": "output", "text": "diff"}]}),
            json!({"resource": resource("tool"), "turn": resource("turn"), "conversation": resource("conversation"), "kind": "tool", "status": "failed", "tool": {"callId": "call-tool", "name": "lookup", "category": "search", "origin": {"kind": "mcp"}, "input": {"kind": "structured", "value": {"q": "x"}}, "outcome": {"kind": "failure", "content": [{"contentId": "tool:output", "kind": "output", "text": "out"}], "error": {"message": "failed"}}}}),
            json!({"resource": resource("approval"), "turn": resource("turn"), "conversation": resource("conversation"), "kind": "approval", "status": "pending", "approval": {"resource": resource("approval"), "turn": resource("turn"), "conversation": resource("conversation"), "kind": "command", "title": "approve", "status": "pending", "decisions": ["approve", "deny"]}}),
            json!({"resource": resource("unknown"), "turn": resource("turn"), "conversation": resource("conversation"), "kind": "unknown", "status": "unknown"}),
        ]
    }

    #[test]
    fn item_invalidations_require_routing_and_reject_conflicting_ownership() {
        let expected = route();
        let mut event = codepet_provider_sdk::ConversationItemUpsertedEvent {
            item: None,
            conversation: None,
            update_id: Some("hook-1".into()),
        };
        assert!(validate_item_update(&event, &expected).is_err());
        event.conversation = Some(serde_json::from_value(resource("conversation")).unwrap());
        assert!(validate_item_update(&event, &expected).is_ok());
        event.item = Some(serde_json::from_value(item_values().remove(0)).unwrap());
        assert!(validate_item_update(&event, &expected).is_ok());
        event.conversation.as_mut().unwrap().native_resource_id = "another-thread".into();
        assert!(validate_item_update(&event, &expected).is_err());
        event.item = None;
        event.conversation.as_mut().unwrap().provider_id = "foreign-provider".into();
        assert!(validate_item_update(&event, &expected).is_err());
    }

    #[test]
    fn validates_routes_for_every_item_variant() {
        let expected_route = route();
        let conversation: RoutedResourceId =
            serde_json::from_value(resource("conversation")).unwrap();
        let valid: Vec<codepet_provider_sdk::ConversationItem> = item_values()
            .into_iter()
            .map(|item| serde_json::from_value(item).unwrap())
            .collect();
        validate_conversation_items(&valid, &conversation, &expected_route).unwrap();

        for mut value in item_values() {
            value["turn"]["providerId"] = json!("wrong-provider");
            let item = serde_json::from_value(value).unwrap();
            assert_eq!(
                validate_conversation_items(&[item], &conversation, &expected_route)
                    .unwrap_err()
                    .code,
                "provider_resource_route_mismatch"
            );
        }
    }

    #[test]
    fn validates_canonical_content_ids_inside_tool_outcomes() {
        let expected_route = route();
        let conversation: RoutedResourceId =
            serde_json::from_value(resource("conversation")).unwrap();
        let mut values = item_values();
        values[4]["tool"]["outcome"]["content"][0]["contentId"] = json!("message:text");
        let items = values
            .into_iter()
            .map(|item| serde_json::from_value(item).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            validate_conversation_items(&items, &conversation, &expected_route)
                .unwrap_err()
                .code,
            "duplicate_conversation_content"
        );

        let mut values = item_values();
        values[2]["tool"]["outcome"]["content"][0]["contentId"] = json!("");
        let items = values
            .into_iter()
            .map(|item| serde_json::from_value(item).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            validate_conversation_items(&items, &conversation, &expected_route)
                .unwrap_err()
                .code,
            "invalid_conversation_content"
        );
    }
}

// Starting is an intermediate notification; any different terminal/Ready snapshot
// observed during this RPC is more recent than its initial response snapshot.
pub(super) fn preserve_observed_start(
    before: &ProviderInstance,
    current: &ProviderInstance,
) -> bool {
    before != current && current.status != InstanceStatus::Starting
}

#[cfg(test)]
mod startup_snapshot_tests {
    use super::*;
    #[test]
    fn late_start_response_preserves_observed_metadata_and_stop() {
        let before: ProviderInstance = serde_json::from_value(serde_json::json!({
            "route":{"deviceId":"device","providerPluginId":"plugin","providerInstanceId":"instance"},
            "pluginId":"plugin","instanceKind":"fixture","displayName":"Fixture",
            "harness":{"id":"fixture","displayName":"Fixture"},"status":"created",
            "capabilities":{"revision":"pending","methods":[],"extensions":[]}
        })).unwrap();
        let mut current = before.clone();
        assert!(!preserve_observed_start(&before, &current));
        current.status = InstanceStatus::Starting;
        assert!(!preserve_observed_start(&before, &current));
        current.status = InstanceStatus::Ready;
        current.harness.version = Some("discovered".into());
        assert!(preserve_observed_start(&before, &current));
        current.status = InstanceStatus::Stopped;
        assert!(preserve_observed_start(&before, &current));
    }
}
