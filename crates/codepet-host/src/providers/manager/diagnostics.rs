//! Compact snapshots: never serialize catalog env, stderr or business payloads.
use super::*;
use crate::provider_diagnostics::{emit, termination_cause};
use serde_json::json;

pub(super) fn record_update(update: &HostUpdate) {
    match update {
        HostUpdate::PluginStateChanged {
            snapshot,
            previous_state,
        } => {
            emit(
                "plugin.state_changed",
                json!({"pluginId":snapshot.catalog.plugin_id,
                "generation":snapshot.generation,"previousState":format!("{previous_state:?}"),
                "state":format!("{:?}",snapshot.state),"connectionStatus":snapshot.connection_status,
                "errorCode":snapshot.diagnostic.as_ref().map(|e| &e.code),
                "exitCode":snapshot.process_exit.as_ref().and_then(|e| e.code),
                "exitCause":snapshot.process_exit.as_ref().map(|e| termination_cause(e.reason.as_deref()))}),
            );
        }
        HostUpdate::InstanceChanged {
            snapshot,
            instance_id,
            previous_status,
        } => {
            let instance = snapshot
                .instances
                .iter()
                .find(|i| i.record.instance_id == *instance_id);
            emit(
                "instance.state_changed",
                json!({"pluginId":snapshot.catalog.plugin_id,
                "generation":snapshot.generation,"instanceId":instance_id,"previousStatus":previous_status,
                "status":instance.and_then(|i| i.instance.as_ref()).map(|i| &i.status)}),
            );
        }
        HostUpdate::ProviderEvent {
            plugin_id,
            generation,
            event: ProtocolEvent::EventTurnUpserted { params, .. },
            ..
        } => {
            emit(
                "turn.state_changed",
                json!({"pluginId":plugin_id,"generation":generation,
                "instanceId":params.turn.resource.provider_id,
                "conversationId":params.turn.conversation.native_resource_id,
                "turnId":params.turn.resource.native_resource_id,"status":params.turn.status}),
            );
        }
        HostUpdate::ProviderEvent { .. } => {}
    }
}

impl PluginManager {
    pub(crate) async fn record_lifecycle_request(&self, plugin_id: &str, cause: &'static str) {
        if let Some(entry) = self.inner.plugins.read().await.get(plugin_id) {
            emit(
                "plugin.lifecycle_requested",
                json!({"pluginId":plugin_id,
                "generation":entry.generation,"cause":cause}),
            );
        }
    }
}
