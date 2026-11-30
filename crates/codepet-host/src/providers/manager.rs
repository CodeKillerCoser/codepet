use crate::providers::catalog::{CatalogDiagnostic, PluginCatalog, PluginDescriptor};
use crate::{
    DeviceRegistry, HostError, HostResult, PluginProcess, PluginProcessExit, PluginProcessOptions,
    ProviderInstanceRecord, ProviderInstanceRegistry, StderrDiagnostic,
};
use codepet_provider_sdk::{
    ApprovalResolveRequest, ApprovalResolveResponse, ClientId,
    ConversationAcquireInteractionRequest, ConversationAcquireInteractionResponse,
    ConversationCreateRequest, ConversationCreateResponse, ConversationGetRequest,
    ConversationGetResponse, ConversationListRequest, ConversationListResponse,
    ConversationSearchRequest, ConversationSearchResponse, InstanceCapabilitiesRequest,
    InstanceCapabilitiesResponse, InstanceCreateRequest, InstanceStartRequest, InstanceStatus,
    InstanceStopRequest, ProjectCreateRequest, ProjectCreateResponse, ProjectDeleteRequest,
    ProjectDeleteResponse, ProjectGetRequest, ProjectGetResponse, ProjectListRequest,
    ProjectListResponse, ProjectUpdateRequest, ProjectUpdateResponse, ProtocolEvent,
    ProtocolMethod, ProviderDescribeRequest, ProviderInitializeRequest, ProviderInstance,
    ProviderInstanceRoute, ProviderPluginDescriptor, ProviderResourceId, ProviderWireMessage,
    RoutedResourceId, RuntimeGetInstalledRequest, RuntimeGetInstalledResponse,
    RuntimeSelectRequest, RuntimeSelectResponse, TurnInterruptRequest, TurnInterruptResponse,
    TurnStartRequest, TurnStartResponse, TurnSteerRequest, TurnSteerResponse, ProtocolVersionOffer,
    PROTOCOL_VERSION,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{mpsc, Mutex, RwLock};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PluginRuntimeState {
    Starting,
    Ready,
    Stopped,
    Crashed,
}

#[derive(Clone, Debug)]
pub struct ProviderInstanceRuntimeSnapshot {
    pub record: ProviderInstanceRecord,
    pub instance: Option<ProviderInstance>,
}

#[derive(Clone, Debug)]
pub struct PluginRuntimeSnapshot {
    pub runtime_inventory: Option<RuntimeGetInstalledResponse>,
    pub runtime_inventory_diagnostic: Option<HostError>,
    pub catalog: PluginDescriptor,
    pub reported: Option<ProviderPluginDescriptor>,
    pub state: PluginRuntimeState,
    pub diagnostic: Option<HostError>,
    pub generation: u64,
    pub connection_status: codepet_provider_sdk::ConnectionStatus,
    pub process_exit: Option<PluginProcessExit>,
    pub stderr_diagnostics: Vec<StderrDiagnostic>,
    pub instances: Vec<ProviderInstanceRuntimeSnapshot>,
}

#[derive(Clone, Debug)]
pub(crate) enum HostUpdate {
    PluginStateChanged {
        snapshot: PluginRuntimeSnapshot,
        previous_state: PluginRuntimeState,
    },
    InstanceChanged {
        snapshot: PluginRuntimeSnapshot,
        instance_id: String,
        previous_status: Option<InstanceStatus>,
    },
    ProviderEvent {
        plugin_id: String,
        generation: u64,
        event: ProtocolEvent,
        permit: Arc<codepet_transport::transport::mux::MessagePermit>,
    },
}

pub(crate) const UPDATE_CAPACITY: usize = 64;
pub(crate) struct AdmittedUpdate {
    pub plugin_id: String,
    pub update: HostUpdate,
    pub permit: tokio::sync::OwnedSemaphorePermit,
}

#[derive(Clone, Debug)]
pub struct PluginManagerConfig {
    pub provider_data_root: Option<std::path::PathBuf>,
    pub provider_logs_root: Option<std::path::PathBuf>,
    pub host_client_id: ClientId,
    pub host_version: String,
    pub protocol: ProtocolVersionOffer,
    pub process: PluginProcessOptions,
    pub event_capacity: usize,
    /// Continuous business-idle requirement, enforced by capable Providers at admission.
    pub release_control_idle_timeout: Duration,
}

impl Default for PluginManagerConfig {
    fn default() -> Self {
        Self {
            provider_data_root: None,
            provider_logs_root: None,
            host_client_id: format!("client-host-{}", Uuid::new_v4()),
            host_version: env!("CARGO_PKG_VERSION").to_string(),
            protocol: ProtocolVersionOffer {
                min_version: codepet_provider_sdk::MIN_PROTOCOL_VERSION,
                version: PROTOCOL_VERSION,
            },
            process: PluginProcessOptions::default(),
            event_capacity: 256,
            release_control_idle_timeout: Duration::from_secs(300),
        }
    }
}

#[derive(Clone, Debug)]
struct ManagedInstance {
    record: ProviderInstanceRecord,
    instance: Option<ProviderInstance>,
    diagnostic: Option<HostError>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HistoricalRouteRecovery {
    Plugin,
    Instance,
}

struct PluginEntry {
    runtime_inventory: Option<RuntimeGetInstalledResponse>,
    runtime_inventory_diagnostic: Option<HostError>,
    runtime_inventory_revision: u64,
    catalog: PluginDescriptor,
    reported: Option<ProviderPluginDescriptor>,
    state: PluginRuntimeState,
    diagnostic: Option<HostError>,
    generation: u64,
    connection_status: codepet_provider_sdk::ConnectionStatus,
    process: Option<Arc<PluginProcess>>,
    process_exit: Option<PluginProcessExit>,
    stderr_diagnostics: Vec<StderrDiagnostic>,
    instances: BTreeMap<String, ManagedInstance>,
}

impl PluginEntry {
    fn snapshot(&self) -> PluginRuntimeSnapshot {
        PluginRuntimeSnapshot {
            runtime_inventory: self.runtime_inventory.clone(),
            runtime_inventory_diagnostic: self.runtime_inventory_diagnostic.clone(),
            catalog: self.catalog.clone(),
            reported: self.reported.clone(),
            state: self.state,
            diagnostic: self.diagnostic.clone(),
            generation: self.generation,
            connection_status: match self.state {
                PluginRuntimeState::Stopped | PluginRuntimeState::Crashed => codepet_provider_sdk::ConnectionStatus::Offline,
                PluginRuntimeState::Starting => codepet_provider_sdk::ConnectionStatus::Connecting,
                PluginRuntimeState::Ready => self.connection_status.clone(),
            },
            process_exit: self.process_exit.clone(),
            stderr_diagnostics: self.stderr_diagnostics.clone(),
            instances: self
                .instances
                .values()
                .map(|instance| ProviderInstanceRuntimeSnapshot {
                    record: instance.record.clone(),
                    instance: instance.instance.clone(),
                })
                .collect(),
        }
    }
}

struct PluginManagerInner {
    notices: Arc<crate::notices::NoticeStore>,
    notice_observation_started: AtomicBool,
    notice_sources: StdMutex<BTreeMap<String, notices::SourceState>>,
    conversation_state_path: StdMutex<Option<std::path::PathBuf>>,
    event_journal: StdMutex<Option<Arc<crate::event_journal::EventJournal>>>,
    device: Arc<DeviceRegistry>,
    instances: ProviderInstanceRegistry,
    plugins: RwLock<BTreeMap<String, PluginEntry>>,
    plugin_operations: StdMutex<BTreeMap<String, Arc<Mutex<()>>>>,
    registry_operation: Mutex<()>,
    update_slots: events::UpdateSlots,
    updates: mpsc::Sender<AdmittedUpdate>,
    update_receiver: StdMutex<Option<mpsc::Receiver<AdmittedUpdate>>>,
    shutting_down: AtomicBool,
    remote_connections: Arc<crate::RemoteConnections>,
    status_changes: tokio::sync::watch::Sender<u64>,
    runtime_changes: tokio::sync::watch::Sender<u64>,
    heartbeat_enabled: AtomicBool,
    config: PluginManagerConfig,
    catalog_diagnostics: Vec<CatalogDiagnostic>,
}

#[derive(Clone)]
pub struct PluginManager {
    inner: Arc<PluginManagerInner>,
}

mod diagnostics;
mod turn_control;
mod events;
mod lifecycle;
mod validation;
use validation::*;
mod heartbeat;
mod notices;
mod registry;
mod release_control;
mod runtime_inventory;
pub use registry::ProviderImportResult;

impl PluginManager {
    pub fn new(
        device: DeviceRegistry,
        catalog: PluginCatalog,
        instances: ProviderInstanceRegistry,
        config: PluginManagerConfig,
    ) -> HostResult<Self> {
        Self::with_device_registry(Arc::new(device), catalog, instances, config)
    }

    /// Builds a Provider Manager around the App's shared device identity registry.
    pub fn with_device_registry(
        device: Arc<DeviceRegistry>,
        catalog: PluginCatalog,
        instances: ProviderInstanceRegistry,
        config: PluginManagerConfig,
    ) -> HostResult<Self> {
        if !(1..=86400).contains(&config.release_control_idle_timeout.as_secs())
            || config.release_control_idle_timeout.subsec_nanos() != 0 {
            return Err(HostError::new("invalid_release_control_window", "release_control_idle_timeout must be 1..86400 whole seconds"));
        }
        if device.identity().device_id != instances.device_id() {
            return Err(HostError::new(
                "provider_host_device_mismatch",
                "device identity and Provider instance registry do not match",
            )
            .with_detail("identityDeviceId", device.identity().device_id.clone())
            .with_detail("registryDeviceId", instances.device_id().to_string()));
        }
        let synchronized = instances.synchronize_catalog(&catalog)?;
        let mut instances_by_plugin = BTreeMap::<String, Vec<ProviderInstanceRecord>>::new();
        for record in synchronized {
            instances_by_plugin
                .entry(record.plugin_id.clone())
                .or_default()
                .push(record);
        }
        let mut plugins = BTreeMap::new();
        for descriptor in catalog.descriptors() {
            let managed_instances = instances_by_plugin
                .remove(&descriptor.plugin_id)
                .unwrap_or_default()
                .into_iter()
                .map(|record| {
                    (
                        record.instance_id.clone(),
                        ManagedInstance {
                            record,
                            instance: None,
                            diagnostic: None,
                        },
                    )
                })
                .collect();
            plugins.insert(
                descriptor.plugin_id.clone(),
                PluginEntry {
                    runtime_inventory: None,
                    runtime_inventory_diagnostic: None,
                    runtime_inventory_revision: 0,
                    catalog: descriptor.clone(),
                    reported: None,
                    state: PluginRuntimeState::Stopped,
                    diagnostic: None,
                    generation: 0,
                    connection_status: codepet_provider_sdk::ConnectionStatus::Offline,
                    process: None,
                    process_exit: None,
                    stderr_diagnostics: Vec::new(),
                    instances: managed_instances,
                },
            );
        }
        let plugin_operations = plugins
            .keys()
            .map(|plugin_id| (plugin_id.clone(), Arc::new(Mutex::new(()))))
            .collect();
        let (updates, update_receiver) = mpsc::channel(config.event_capacity.max(1));
        Ok(Self {
            inner: Arc::new(PluginManagerInner {
                notices: crate::notices::NoticeStore::open(instances.database_path())?,
                notice_observation_started: AtomicBool::new(false),
                notice_sources: StdMutex::new(BTreeMap::new()),
                conversation_state_path: StdMutex::new(None),
                event_journal: StdMutex::new(None),
                device,
                instances,
                plugins: RwLock::new(plugins),
                plugin_operations: StdMutex::new(plugin_operations),
                registry_operation: Mutex::new(()),
                update_slots: events::UpdateSlots::default(),
                updates,
                update_receiver: StdMutex::new(Some(update_receiver)),
                shutting_down: AtomicBool::new(false),
                remote_connections: Arc::new(crate::RemoteConnections::default()),
                status_changes: tokio::sync::watch::channel(0).0,
                runtime_changes: tokio::sync::watch::channel(0).0,
                heartbeat_enabled: AtomicBool::new(false),
                catalog_diagnostics: catalog.diagnostics().to_vec(),
                config,
            }),
        })
    }

    pub fn set_event_journal(&self, journal: Arc<crate::event_journal::EventJournal>) {
        *self.inner.event_journal.lock().unwrap() = Some(journal);
    }

    /// Called while constructing the Gateway, before starting Provider processes.
    /// Every participant uses the same metadata database; a late path switch is rejected.
    pub(crate) fn set_conversation_state_path(&self, path: &std::path::Path) -> HostResult<()> {
        if !path.is_absolute() {
            return Err(HostError::new("conversation_state_unavailable", "Shared state path must be absolute"));
        }
        if path != self.inner.instances.database_path() {
            return Err(HostError::new("conversation_state_unavailable", "Conversation state and Provider registry must share one metadata database"));
        }
        let plugins = self.inner.plugins.try_read().map_err(|_| HostError::new(
            "conversation_state_unavailable", "Configure shared state before starting Providers"))?;
        if plugins.values().any(|plugin| plugin.generation != 0) {
            return Err(HostError::new("conversation_state_unavailable", "Cannot change shared state after Provider startup"));
        }
        let mut configured = self.inner.conversation_state_path.lock().map_err(|_| HostError::new(
            "conversation_state_unavailable", "Shared state configuration lock is poisoned"))?;
        if configured.as_deref().is_some_and(|old| old != path) {
            return Err(HostError::new("conversation_state_unavailable", "Shared state path was already configured"));
        }
        *configured = Some(path.to_owned());
        Ok(())
    }

    pub fn subscribe_runtime_changes(&self) -> tokio::sync::watch::Receiver<u64> { self.inner.runtime_changes.subscribe() }
    pub fn subscribe_status_changes(&self) -> tokio::sync::watch::Receiver<u64> { self.inner.status_changes.subscribe() }

    pub fn remote_connections(&self) -> Arc<crate::RemoteConnections> {
        self.inner.remote_connections.clone()
    }

    pub fn enable_connection_heartbeats(&self) {
        self.inner.heartbeat_enabled.store(true, Ordering::SeqCst);
    }

    pub(crate) fn device(&self) -> &DeviceRegistry {
        &self.inner.device
    }

    pub fn device_registry(&self) -> Arc<DeviceRegistry> {
        self.inner.device.clone()
    }

    pub fn catalog_diagnostics(&self) -> &[CatalogDiagnostic] {
        &self.inner.catalog_diagnostics
    }

    pub fn shutdown_timeout(&self) -> Duration {
        self.inner.config.process.shutdown_timeout
    }

    pub(crate) fn event_capacity(&self) -> usize {
        self.inner.config.event_capacity
    }

    pub(crate) fn take_updates(&self) -> HostResult<mpsc::Receiver<AdmittedUpdate>> {
        self.inner
            .update_receiver
            .lock()
            .map_err(|_| update_channel_error())?
            .take()
            .ok_or_else(|| {
                HostError::new(
                    "provider_update_consumer_exists",
                    "Provider Manager updates already have a Gateway consumer",
                )
            })
    }

    pub async fn start_enabled(&self) -> Vec<(String, HostResult<()>)> {
        let plugin_ids = self
            .inner
            .plugins
            .read()
            .await
            .values()
            .filter(|entry| entry.catalog.enabled)
            .map(|entry| entry.catalog.plugin_id.clone())
            .collect::<Vec<_>>();
        futures_util::future::join_all(plugin_ids.into_iter().map(|plugin_id| async move {
            let outcome = match self.plugin_operation(&plugin_id) {
                Ok(operation) => {
                    let _operation = operation.lock().await;
                    async {
                        self.start_plugin(&plugin_id).await?;
                        self.start_manifest_instances(&plugin_id).await
                    }
                    .await
                }
                Err(error) => Err(error),
            };
            (plugin_id, outcome)
        }))
        .await
    }

    pub async fn replace_instance_setting(
        &self,
        plugin_id: &str,
        instance_kind: &str,
        key: &str,
        value: Option<Value>,
    ) -> HostResult<usize> {
        let records = self.inner.instances.replace_setting_for_kind(
            plugin_id,
            instance_kind,
            key,
            value,
        )?;
        if records.is_empty() {
            return Ok(0);
        }
        let mut plugins = self.inner.plugins.write().await;
        let entry = plugins
            .get_mut(plugin_id)
            .ok_or_else(|| unknown_plugin(plugin_id))?;
        for record in &records {
            let runtime = entry.instances.get_mut(&record.instance_id).ok_or_else(|| {
                HostError::new(
                    "unknown_provider_instance",
                    "Provider instance setting targets an unknown manifest instance",
                )
            })?;
            runtime.record = record.clone();
            runtime.diagnostic = None;
        }
        Ok(records.len())
    }

    async fn ensure_historical_route_ready(
        &self,
        route: &ProviderInstanceRoute,
    ) -> HostResult<()> {
        validate_route_identity(route)?;
        let record = self.inner.instances.resolve_route(route, None)?;
        if !record.enabled {
            return Err(provider_instance_disabled(&record));
        }
        let operation = self.plugin_operation(&record.plugin_id)?;
        let _operation = operation.lock().await;
        let recovery = self.historical_route_recovery(&record).await?;
        match recovery {
            None => return Ok(()),
            Some(HistoricalRouteRecovery::Plugin) => {
                self.record_lifecycle_request(&record.plugin_id, "historical_route_recovery").await;
                let recovery_error = self.restart_plugin_locked(&record.plugin_id).await.err();
                if self.historical_route_is_ready(&record).await {
                    return Ok(());
                }
                if let Some(error) = self.instance_diagnostic(&record).await? {
                    return Err(error);
                }
                if let Some(error) = recovery_error {
                    return Err(error);
                }
            }
            Some(HistoricalRouteRecovery::Instance) => {
                self.recover_instance_record(&record).await?;
            }
        }
        if self.historical_route_is_ready(&record).await {
            return Ok(());
        }
        Err(HostError::new(
            "provider_instance_unavailable",
            format!(
                "Provider instance did not become ready after recovery: {}",
                record.instance_id
            ),
        )
        .retryable(true)
        .with_detail("pluginId", record.plugin_id)
        .with_detail("providerInstanceId", record.instance_id))
    }

    async fn historical_route_recovery(
        &self,
        record: &ProviderInstanceRecord,
    ) -> HostResult<Option<HistoricalRouteRecovery>> {
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            return Err(provider_manager_shutting_down());
        }
        let plugins = self.inner.plugins.read().await;
        let entry = plugins
            .get(&record.plugin_id)
            .ok_or_else(|| unknown_plugin(&record.plugin_id))?;
        if !entry.catalog.enabled {
            return Err(provider_plugin_disabled(&record.plugin_id));
        }
        let runtime = entry.instances.get(&record.instance_id).ok_or_else(|| {
            HostError::new(
                "unknown_provider_instance",
                "Provider instance is not configured by the current plugin catalog",
            )
            .with_detail("pluginId", record.plugin_id.clone())
            .with_detail("providerInstanceId", record.instance_id.clone())
        })?;
        match entry.state {
            PluginRuntimeState::Stopped => Ok(Some(HistoricalRouteRecovery::Plugin)),
            PluginRuntimeState::Starting => Err(HostError::new(
                "provider_plugin_starting",
                format!("Provider plugin is still starting: {}", record.plugin_id),
            )
            .retryable(true)),
            PluginRuntimeState::Crashed => match entry.diagnostic.as_ref() {
                Some(error) if !error.retryable => Err(error.clone()),
                _ => Ok(Some(HistoricalRouteRecovery::Plugin)),
            },
            PluginRuntimeState::Ready => {
                if !entry
                    .process
                    .as_ref()
                    .is_some_and(|process| process.is_available())
                {
                    return Ok(Some(HistoricalRouteRecovery::Plugin));
                }
                if runtime
                    .instance
                    .as_ref()
                    .is_some_and(|instance| instance.status == InstanceStatus::Ready)
                {
                    return Ok(None);
                }
                if let Some(error) = runtime
                    .diagnostic
                    .as_ref()
                    .filter(|error| !error.retryable)
                {
                    return Err(error.clone());
                }
                Ok(Some(HistoricalRouteRecovery::Instance))
            }
        }
    }

    async fn historical_route_is_ready(&self, record: &ProviderInstanceRecord) -> bool {
        let plugins = self.inner.plugins.read().await;
        let Some(entry) = plugins.get(&record.plugin_id) else {
            return false;
        };
        entry.state == PluginRuntimeState::Ready
            && entry.process.as_ref().is_some_and(|process| process.is_available())
            && entry
                .instances
                .get(&record.instance_id)
                .and_then(|runtime| runtime.instance.as_ref())
                .is_some_and(|instance| instance.status == InstanceStatus::Ready)
    }

    async fn create_instance_record(
        &self,
        record: &ProviderInstanceRecord,
    ) -> HostResult<ProviderInstance> {
        let result: HostResult<ProviderInstance> = async {
            let process = self.process_for_plugin(&record.plugin_id).await?;
            let reported = self
                .snapshot(&record.plugin_id)
                .await?
                .reported
                .ok_or_else(|| {
                    HostError::new(
                        "provider_not_initialized",
                        format!("Provider plugin is not initialized: {}", record.plugin_id),
                    )
                })?;
            reported
                .validate_instance_kind(&record.instance_kind)
                .map_err(HostError::from)?;
            let response = process
                .client()
                .instance_create(InstanceCreateRequest {
                    route: record.route(),
                    instance_kind: record.instance_kind.clone(),
                    display_name: record.display_name.clone(),
                    settings: record.settings.clone(),
                })
                .await
                .map_err(HostError::from)?;
            validate_instance_response(record, &response.instance)?;
            self.set_runtime_instance(&record.plugin_id, response.instance.clone())
                .await?;
            Ok(response.instance)
        }
        .await;
        if let Err(error) = result.as_ref() {
            self.set_instance_diagnostic(record, Some(error.clone())).await?;
        }
        result
    }

    pub async fn start_instance(
        &self,
        route: &ProviderInstanceRoute,
    ) -> HostResult<ProviderInstance> {
        let (record, process, before) = self.instance_context(route).await?;
        let result: HostResult<ProviderInstance> = async {
            let response = process
                .client()
                .instance_start(InstanceStartRequest {
                    route: route.clone(),
                })
                .await
                .map_err(HostError::from)?;
            validate_instance_response(&record, &response.instance)?;
            self.apply_start_response(&record, &before, response.instance).await
        }
        .await;
        if let Err(error) = result.as_ref() {
            self.set_instance_diagnostic(&record, Some(error.clone())).await?;
        }
        result
    }

    async fn recover_instance_record(&self, record: &ProviderInstanceRecord) -> HostResult<()> {
        if let Some(error) = self
            .instance_diagnostic(record)
            .await?
            .filter(|error| !error.retryable)
        {
            return Err(error);
        }
        let needs_create = self
            .inner
            .plugins
            .read()
            .await
            .get(&record.plugin_id)
            .and_then(|entry| entry.instances.get(&record.instance_id))
            .and_then(|runtime| runtime.instance.as_ref())
            .is_none();
        if needs_create {
            self.create_instance_record(record).await?;
        }
        self.start_instance(&record.route()).await?;
        Ok(())
    }

    pub async fn stop_instance(
        &self,
        route: &ProviderInstanceRoute,
    ) -> HostResult<ProviderInstance> {
        let (record, process, _) = self.instance_context(route).await?;
        let response = process
            .client()
            .instance_stop(InstanceStopRequest {
                route: route.clone(),
            })
            .await
            .map_err(HostError::from)?;
        validate_instance_response(&record, &response.instance)?;
        self.set_runtime_instance(&record.plugin_id, response.instance.clone())
            .await?;
        Ok(response.instance)
    }

    pub async fn instance_capabilities(
        &self,
        route: &ProviderInstanceRoute,
    ) -> HostResult<InstanceCapabilitiesResponse> {
        let (record, process, mut instance) = self.instance_context(route).await?;
        let response = process
            .client()
            .instance_capabilities(InstanceCapabilitiesRequest {
                route: route.clone(),
            })
            .await
            .map_err(HostError::from)?;
        instance.capabilities = response.capabilities.clone();
        self.set_runtime_instance(&record.plugin_id, instance).await?;
        Ok(response)
    }

    pub async fn runtime_select(
        &self,
        plugin_id: &str,
        request: RuntimeSelectRequest,
    ) -> HostResult<RuntimeSelectResponse> {
        if self.snapshot(plugin_id).await?.reported.as_ref().and_then(|p| p.features.as_ref()).is_some_and(|features|
            !features.contains(&codepet_provider_sdk::ProviderFeature::RuntimeInventory)) {
            return Err(HostError::new("capability_not_supported", "Plugin does not declare runtimeInventory"));
        }
        self.process_for_plugin(plugin_id)
            .await?
            .client()
            .runtime_select(request)
            .await
            .map_err(HostError::from)
    }

    pub async fn usage_query(&self, request: codepet_provider_sdk::UsageQueryRequest) -> HostResult<codepet_provider_sdk::UsageQueryResponse> {
        self.ensure_historical_route_ready(&request.route).await?;
        let (_, process, instance) = self.routing_context(&request.route).await?;
        ensure_capability(&instance, ProtocolMethod::UsageQuery)?;
        process.client().usage_query(request).await.map_err(HostError::from)
    }

    pub(crate) fn provider_state_paths(&self) -> HostResult<Vec<(String,std::path::PathBuf)>> {
        let mut paths=Vec::new();
        if self.inner.config.provider_data_root.is_none() && self.inner.conversation_state_path.lock().map_err(|_| HostError::new("conversation_state_unavailable","Shared state lock poisoned"))?.is_none() { return Ok(paths); }
        for record in self.inner.instances.list()? {
            paths.push((record.instance_id,self.inner.instances.database_path().to_owned()));
        }
        Ok(paths)
    }

    fn provider_directories(&self, plugin_id: &str) -> HostResult<Option<codepet_provider_sdk::ProviderDirectories>> {
        let Some(root) = &self.inner.config.provider_data_root else { return Ok(None) };
        if !root.is_absolute() || plugin_id.is_empty() || !plugin_id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) || plugin_id=="." || plugin_id==".." {
            return Err(HostError::new("invalid_provider_directories", "Invalid Provider root or plugin ID"));
        }
        let data = root.join(plugin_id);
        let logs_root = self.inner.config.provider_logs_root.as_ref().ok_or_else(||
            HostError::new("invalid_provider_directories", "Provider log root is required with data root"))?;
        if !logs_root.is_absolute() {
            return Err(HostError::new("invalid_provider_directories", "Provider log root must be absolute"));
        }
        let logs = logs_root.join(plugin_id);
        std::fs::create_dir_all(&data)?; std::fs::create_dir_all(&logs)?;
        Ok(Some(codepet_provider_sdk::ProviderDirectories { data:data.to_string_lossy().into_owned(), logs:logs.to_string_lossy().into_owned(), database_path:data.join("usage.sqlite").to_string_lossy().into_owned() }))
    }

    pub async fn conversation_list(
        &self,
        request: ConversationListRequest,
    ) -> HostResult<ConversationListResponse> {
        let route = request.route.clone();
        if let codepet_provider_sdk::ConversationProjectFilter::ConversationProjectFilterProject(filter) =
            &request.project_filter
        {
            validate_provider_resource_identity(&filter.project)?;
            validate_provider_resource_route(&filter.project, &route)?;
        }
        self.ensure_historical_route_ready(&route).await?;
        let (_, process, instance) = self.routing_context(&route).await?;
        ensure_capability(&instance, ProtocolMethod::ConversationList)?;
        if request.reader_scope.is_some() {
            ensure_capability(&instance, ProtocolMethod::ConversationUnreadList)?;
            if request.reader_scope.as_deref().is_some_and(|scope| scope.trim().is_empty()) {
                return Err(HostError::new("invalid_request", "Reader scope must not be empty"));
            }
        }
        if request.query.is_some() {
            let modes = instance.capabilities.conversation_list_query.as_ref().ok_or_else(|| {
                HostError::new("unsupported", "Provider does not support scoped summary queries")
            })?;
            let allowed = match &request.query {
                Some(codepet_provider_sdk::ConversationListQuery::Unrecognized(_)) => false,
                Some(codepet_provider_sdk::ConversationListQuery::ConversationUpdatedAfterQuery(_)) => modes.updated_after,
                Some(codepet_provider_sdk::ConversationListQuery::ConversationIdsQuery(query)) => modes.ids && (query.order_by_updated_at != Some(true) || modes.ordered_ids == Some(true)),
                None => modes.updated_after || modes.ids,
            };
            if !allowed { return Err(HostError::new("unsupported", "Provider does not support this summary query")); }
            if let Some(codepet_provider_sdk::ConversationListQuery::ConversationIdsQuery(query)) = &request.query {
                if query.ids.is_empty() || query.ids.len() > (if query.order_by_updated_at == Some(true) { 10000 } else { 100 })
                    || query.ids.iter().any(|id| id.trim().is_empty())
                    || query.ids.iter().collect::<BTreeSet<_>>().len() != query.ids.len()
                    || !matches!(request.project_filter, codepet_provider_sdk::ConversationProjectFilter::ConversationProjectFilterAll(_)) {
                    return Err(HostError::new("invalid_request", "IDs query requires distinct IDs within its mode limit and all project scope"));
                }
            }
        }
        if matches!(
            &request.project_filter,
            codepet_provider_sdk::ConversationProjectFilter::ConversationProjectFilterProject(_)
        ) {
            ensure_capability(&instance, ProtocolMethod::ProjectList)?;
        }
        let response = process
            .client()
            .conversation_list(request)
            .await
            .map_err(HostError::from)?;
        for conversation in &response.conversations {
            validate_conversation_routes(conversation, &route)?;
        }
        Ok(response)
    }

    pub async fn conversation_active_list(&self, request: codepet_provider_sdk::ConversationActiveListRequest)
        -> HostResult<codepet_provider_sdk::ConversationActiveListResponse> {
        let route = request.route.clone();
        self.ensure_historical_route_ready(&route).await?;
        let (_, process, instance) = self.routing_context(&route).await?;
        ensure_capability(&instance, ProtocolMethod::ConversationActiveList)?;
        let response = process.client().conversation_active_list(request).await.map_err(HostError::from)?;
        for row in &response.conversations {
            validate_provider_resource_identity(&row.conversation)?;
            validate_provider_resource_route(&row.conversation, &route)?;
            if row.activity_version.trim().is_empty() {
                return Err(HostError::new("provider_response_invalid", "Active entry requires an activity version"));
            }
        }
        Ok(response)
    }

    pub async fn conversation_unread_list(&self, request: codepet_provider_sdk::ConversationUnreadListRequest)
        -> HostResult<codepet_provider_sdk::ConversationUnreadListResponse> {
        let route = request.route.clone();
        self.ensure_historical_route_ready(&route).await?;
        let (_, process, instance) = self.routing_context(&route).await?;
        ensure_capability(&instance, ProtocolMethod::ConversationUnreadList)?;
        let response = process.client().conversation_unread_list(request).await.map_err(HostError::from)?;
        for row in &response.conversations {
            validate_provider_resource_identity(&row.conversation)?;
            validate_provider_resource_route(&row.conversation, &route)?;
            if row.read_state.activity_version.trim().is_empty() || !row.read_state.unread {
                return Err(HostError::new("provider_response_invalid", "Unread entry requires unread state and an activity version"));
            }
        }
        Ok(response)
    }

    pub async fn conversation_mark_read(&self, request: codepet_provider_sdk::ConversationMarkReadRequest)
        -> HostResult<codepet_provider_sdk::ConversationMarkReadResponse> {
        validate_provider_resource_identity(&request.conversation)?;
        let route = route_from_provider_resource(&request.conversation);
        self.ensure_historical_route_ready(&route).await?;
        let (_, process, instance) = self.routing_context(&route).await?;
        ensure_capability(&instance, ProtocolMethod::ConversationMarkRead)?;
        process.client().conversation_mark_read(request).await.map_err(HostError::from)
    }

    pub async fn project_list(&self, request: ProjectListRequest) -> HostResult<ProjectListResponse> {
        let route = request.route.clone();
        self.ensure_historical_route_ready(&route).await?;
        let (_, process, instance) = self.routing_context(&route).await?;
        ensure_capability(&instance, ProtocolMethod::ProjectList)?;
        let response = process
            .client()
            .project_list(request)
            .await
            .map_err(HostError::from)?;
        for project in &response.projects {
            validate_project_routes(project, &route)?;
        }
        Ok(response)
    }

    pub async fn project_get(&self, request: ProjectGetRequest) -> HostResult<ProjectGetResponse> {
        validate_provider_resource_identity(&request.project)?;
        let expected = request.project.clone();
        let route = route_from_provider_resource(&expected);
        self.ensure_historical_route_ready(&route).await?;
        let (_, process, instance) = self.routing_context(&route).await?;
        ensure_capability(&instance, ProtocolMethod::ProjectGet)?;
        let response = process
            .client()
            .project_get(request)
            .await
            .map_err(HostError::from)?;
        validate_project_routes(&response.project, &route)?;
        validate_provider_response_resource(&response.project.resource, &expected, "project.get")?;
        Ok(response)
    }

    pub async fn project_create(
        &self,
        request: ProjectCreateRequest,
    ) -> HostResult<ProjectCreateResponse> {
        validate_route_identity(&request.route)?;
        let route = request.route.clone();
        let (_, process, instance) = self.routing_context(&route).await?;
        ensure_capability(&instance, ProtocolMethod::ProjectCreate)?;
        let response = process
            .client()
            .project_create(request)
            .await
            .map_err(HostError::from)?;
        validate_project_routes(&response.project, &route)?;
        Ok(response)
    }

    pub async fn project_update(
        &self,
        request: ProjectUpdateRequest,
    ) -> HostResult<ProjectUpdateResponse> {
        validate_provider_resource_identity(&request.project)?;
        let expected = request.project.clone();
        let route = route_from_provider_resource(&expected);
        let (_, process, instance) = self.routing_context(&route).await?;
        ensure_capability(&instance, ProtocolMethod::ProjectUpdate)?;
        let response = process
            .client()
            .project_update(request)
            .await
            .map_err(HostError::from)?;
        validate_project_routes(&response.project, &route)?;
        validate_provider_response_resource(&response.project.resource, &expected, "project.update")?;
        Ok(response)
    }

    pub async fn project_delete(
        &self,
        request: ProjectDeleteRequest,
    ) -> HostResult<ProjectDeleteResponse> {
        validate_provider_resource_identity(&request.project)?;
        let route = route_from_provider_resource(&request.project);
        let (_, process, instance) = self.routing_context(&route).await?;
        ensure_capability(&instance, ProtocolMethod::ProjectDelete)?;
        process
            .client()
            .project_delete(request)
            .await
            .map_err(HostError::from)
    }

    pub async fn conversation_search(
        &self,
        request: ConversationSearchRequest,
    ) -> HostResult<ConversationSearchResponse> {
        let route = request.route.clone();
        self.ensure_historical_route_ready(&route).await?;
        let (_, process, instance) = self.routing_context(&route).await?;
        ensure_capability(&instance, ProtocolMethod::ConversationSearch)?;
        let response = process
            .client()
            .conversation_search(request)
            .await
            .map_err(HostError::from)?;
        for conversation in &response.conversations {
            validate_conversation_routes(conversation, &route)?;
        }
        Ok(response)
    }

    pub async fn conversation_get(
        &self,
        request: ConversationGetRequest,
    ) -> HostResult<ConversationGetResponse> {
        validate_provider_resource_identity(&request.conversation)?;
        let expected = request.conversation.clone();
        let route = route_from_provider_resource(&expected);
        self.ensure_historical_route_ready(&route).await?;
        let (_, process, instance) = self.routing_context(&route).await?;
        ensure_capability(&instance, ProtocolMethod::ConversationGet)?;
        let response = process
            .client()
            .conversation_get(request)
            .await
            .map_err(HostError::from)?;
        validate_conversation_routes(&response.conversation, &route)?;
        validate_provider_response_resource(
            &response.conversation.resource,
            &expected,
            "conversation.get",
        )?;
        let expected_agent_resource = agent_resource_from_provider(&expected);
        validate_conversation_items(&response.items, &expected_agent_resource, &route)?;
        Ok(response)
    }

    pub async fn conversation_acquire_interaction(
        &self,
        request: ConversationAcquireInteractionRequest,
    ) -> HostResult<ConversationAcquireInteractionResponse> {
        validate_provider_resource_identity(&request.conversation)?;
        let route = route_from_provider_resource(&request.conversation);
        let (_, process, instance) = self.instance_context(&route).await?;
        if instance.status != InstanceStatus::Ready
            && !instance.capabilities.methods.contains(&codepet_provider_sdk::ProviderCapability::ConversationReleaseInteraction) {
            return Err(HostError::new("provider_instance_unavailable", "Provider instance is not ready").retryable(true));
        }
        process
            .client()
            .conversation_acquire_interaction(request)
            .await
            .map_err(HostError::from)
    }

    pub async fn conversation_create(
        &self,
        request: ConversationCreateRequest,
    ) -> HostResult<ConversationCreateResponse> {
        validate_route_identity(&request.route)?;
        let route = request.route.clone();
        if let Some(project) = request.project.as_ref() {
            validate_provider_resource_identity(project)?;
            validate_provider_resource_route(project, &route)?;
        }
        self.ensure_historical_route_ready(&route).await?;
        let (_, process, instance) = self.routing_context(&route).await?;
        ensure_capability(&instance, ProtocolMethod::ConversationCreate)?;
        let response = process
            .client()
            .conversation_create(request)
            .await
            .map_err(HostError::from)?;
        validate_conversation_routes(&response.conversation, &route)?;
        Ok(response)
    }

    pub async fn turn_start(&self, request: TurnStartRequest) -> HostResult<TurnStartResponse> {
        validate_provider_resource_identity(&request.conversation)?;
        let expected_conversation = request.conversation.clone();
        let route = route_from_provider_resource(&expected_conversation);
        let (_, process, instance) = self.routing_context(&route).await?;
        ensure_capability(&instance, ProtocolMethod::TurnStart)?;
        let response = process
            .client()
            .turn_start(request)
            .await
            .map_err(HostError::from)?;
        if !response.accepted {
            return Err(HostError::new(
                "provider_response_invalid",
                "Provider returned a successful turn.start response that was not accepted",
            ));
        }
        validate_turn_routes(&response.turn, &route)?;
        validate_provider_response_resource(
            &response.turn.conversation,
            &expected_conversation,
            "turn.start conversation",
        )?;
        if let Some(user_item) = response.user_item.as_ref() {
            let expected_agent_conversation = agent_resource_from_provider(&expected_conversation);
            validate_conversation_items(
                std::slice::from_ref(user_item),
                &expected_agent_conversation,
                &route,
            )?;
            let provider_user_item = match user_item {
                codepet_provider_sdk::ConversationItem::MessageConversationItem(item) => item,
                _ => {
                    return Err(HostError::new(
                        "provider_response_invalid",
                        "Provider turn.start userItem must be a canonical user message when present",
                    ));
                }
            };
            validate_exact_agent_resource(
                &provider_user_item.turn,
                &response.turn.resource,
                "turn.start user item turn",
            )?;
            if provider_user_item.role != codepet_provider_sdk::ConversationItemRole::User
                || provider_user_item.contents.is_empty()
            {
                return Err(HostError::new(
                    "provider_response_invalid",
                    "Provider turn.start userItem must be a canonical user message when present",
                ));
            }
        }
        Ok(response)
    }

    pub async fn approval_resolve(
        &self,
        request: ApprovalResolveRequest,
    ) -> HostResult<ApprovalResolveResponse> {
        validate_provider_resource_identity(&request.approval)?;
        let expected_approval = request.approval.clone();
        let route = route_from_provider_resource(&expected_approval);
        let (_, process, instance) = self.routing_context(&route).await?;
        ensure_capability(&instance, ProtocolMethod::ApprovalResolve)?;
        let response = process
            .client()
            .approval_resolve(request)
            .await
            .map_err(HostError::from)?;
        validate_approval_routes(&response.approval, &route)?;
        validate_provider_response_resource(
            &response.approval.resource,
            &expected_approval,
            "approval.resolve",
        )?;
        Ok(response)
    }

    async fn accept_provider_event(
        &self,
        plugin_id: &str,
        generation: u64,
        event: ProtocolEvent,
        permit: codepet_transport::transport::mux::MessagePermit,
    ) -> HostResult<()> {
        if matches!(&event, ProtocolEvent::EventConversationItemUpserted { params, .. } if matches!(params.item, Some(codepet_provider_sdk::ConversationItem::Unrecognized(_)))) { return Ok(()); }
        if let Some(journal) = self.inner.event_journal.lock().unwrap().as_ref() {
            journal.provider(plugin_id, &event);
        }
        if let ProtocolEvent::RuntimeInventoryChanged { params, .. } = event {
            runtime_inventory::validate_inventory(&params)?;
            let (start, generation) = {
                let mut plugins = self.inner.plugins.write().await;
                let entry = plugins
                    .get_mut(plugin_id)
                    .ok_or_else(|| unknown_plugin(plugin_id))?;
                let start = runtime_inventory::install_inventory(entry, params);
                (start, entry.generation)
            };
            self.inventory_updated(plugin_id, generation, start);
            return Ok(());
        }
        let record = match &event {
            ProtocolEvent::EventInstanceStatusChanged { params, .. } => self
                .inner
                .instances
                .resolve_route(&params.instance.route, Some(plugin_id))?,
            _ => self
                .inner
                .instances
                .resolve_provider_id(event_provider_id(&event)?, Some(plugin_id))?,
        };
        let route = record.route();
        validate_event_routes(&event, &route, &record)?;
        if let ProtocolEvent::EventInstanceStatusChanged { params, .. } = event {
            return self.set_runtime_instance(plugin_id, params.instance).await;
        }
        self.send_update(HostUpdate::ProviderEvent {
            plugin_id: plugin_id.to_owned(),
            generation,
            event,
            permit: Arc::new(permit),
        })
        .await
    }

    async fn instance_context(
        &self,
        route: &ProviderInstanceRoute,
    ) -> HostResult<(ProviderInstanceRecord, Arc<PluginProcess>, ProviderInstance)> {
        validate_route_identity(route)?;
        let record = self.inner.instances.resolve_route(route, None)?;
        let plugins = self.inner.plugins.read().await;
        let entry = plugins
            .get(&record.plugin_id)
            .ok_or_else(|| unknown_plugin(&record.plugin_id))?;
        if entry.state != PluginRuntimeState::Ready {
            return Err(HostError::new(
                "provider_plugin_unavailable",
                format!("Provider plugin is not ready: {}", record.plugin_id),
            )
            .retryable(true));
        }
        let process = entry.process.clone().ok_or_else(|| {
            HostError::new(
                "provider_process_unavailable",
                format!("Provider process is unavailable: {}", record.plugin_id),
            )
            .retryable(true)
        })?;
        let instance = entry
            .instances
            .get(&record.instance_id)
            .and_then(|runtime| runtime.instance.clone())
            .ok_or_else(|| {
                HostError::new(
                    "provider_instance_unavailable",
                    format!("Provider instance has not been created: {}", record.instance_id),
                )
                .retryable(true)
            })?;
        Ok((record, process, instance))
    }

    async fn routing_context(
        &self,
        route: &ProviderInstanceRoute,
    ) -> HostResult<(ProviderInstanceRecord, Arc<PluginProcess>, ProviderInstance)> {
        let context = self.instance_context(route).await?;
        if context.2.status != InstanceStatus::Ready {
            return Err(HostError::new(
                "provider_instance_unavailable",
                format!(
                    "Provider instance is not ready: {}",
                    context.0.instance_id
                ),
            )
            .retryable(true));
        }
        Ok(context)
    }

    async fn process_for_plugin(&self, plugin_id: &str) -> HostResult<Arc<PluginProcess>> {
        let plugins = self.inner.plugins.read().await;
        let entry = plugins
            .get(plugin_id)
            .ok_or_else(|| unknown_plugin(plugin_id))?;
        if entry.state != PluginRuntimeState::Ready {
            return Err(HostError::new(
                "provider_plugin_unavailable",
                format!("Provider plugin is not ready: {plugin_id}"),
            )
            .retryable(true));
        }
        entry.process.clone().ok_or_else(|| {
            HostError::new(
                "provider_process_unavailable",
                format!("Provider process is unavailable: {plugin_id}"),
            )
            .retryable(true)
        })
    }

    async fn apply_start_response(
        &self,
        record: &ProviderInstanceRecord,
        before: &ProviderInstance,
        response: ProviderInstance,
    ) -> HostResult<ProviderInstance> {
        let (snapshot, previous_status) = {
            let mut plugins = self.inner.plugins.write().await;
            let entry = plugins
                .get_mut(&record.plugin_id)
                .ok_or_else(|| unknown_plugin(&record.plugin_id))?;
            let runtime = entry
                .instances
                .get_mut(&record.instance_id)
                .ok_or_else(|| {
                    HostError::new(
                        "unknown_provider_instance",
                        "Provider instance is not configured",
                    )
                })?;
            // A Ready metadata event (or a later stop/error) may beat the RPC response
            // on another mux stream. Preserve that newer observed state atomically.
            if let Some(current) = runtime.instance.as_ref() {
                if preserve_observed_start(before, current) || current == &response {
                    return Ok(current.clone());
                }
            }
            let previous_status = runtime.instance.as_ref().map(|instance| instance.status.clone());
            runtime.instance = Some(response.clone());
            runtime.diagnostic = None;
            (entry.snapshot(), previous_status)
        };
        self.send_update(HostUpdate::InstanceChanged {
            snapshot,
            instance_id: record.instance_id.clone(),
            previous_status,
        })
        .await?;
        Ok(response)
    }

    async fn set_runtime_instance(
        &self,
        plugin_id: &str,
        instance: ProviderInstance,
    ) -> HostResult<()> {
        let record = self
            .inner
            .instances
            .resolve_route(&instance.route, Some(plugin_id))?;
        validate_instance_response(&record, &instance)?;
        self.set_runtime_instance_value(
            plugin_id,
            &record.instance_id,
            Some(instance),
        )
        .await
    }

    async fn set_runtime_instance_value(
        &self,
        plugin_id: &str,
        instance_id: &str,
        instance: Option<ProviderInstance>,
    ) -> HostResult<()> {
        let (snapshot, previous_status) = {
            let mut plugins = self.inner.plugins.write().await;
            let entry = plugins
                .get_mut(plugin_id)
                .ok_or_else(|| unknown_plugin(plugin_id))?;
            let runtime = entry.instances.get_mut(instance_id).ok_or_else(|| {
                HostError::new(
                    "unknown_provider_instance",
                    "Provider instance is not configured by the manifest",
                )
            })?;
            if runtime.instance == instance {
                return Ok(());
            }
            let previous_status = runtime.instance.as_ref().map(|instance| instance.status.clone());
            runtime.instance = instance;
            if runtime.instance.is_some() {
                runtime.diagnostic = None;
            }
            (entry.snapshot(), previous_status)
        };
        self.send_update(HostUpdate::InstanceChanged {
            snapshot,
            instance_id: instance_id.to_string(),
            previous_status,
        })
        .await
    }

    async fn instance_diagnostic(
        &self,
        record: &ProviderInstanceRecord,
    ) -> HostResult<Option<HostError>> {
        let plugins = self.inner.plugins.read().await;
        let entry = plugins
            .get(&record.plugin_id)
            .ok_or_else(|| unknown_plugin(&record.plugin_id))?;
        entry
            .instances
            .get(&record.instance_id)
            .map(|runtime| runtime.diagnostic.clone())
            .ok_or_else(|| {
                HostError::new(
                    "unknown_provider_instance",
                    "Provider instance is not configured by the current plugin catalog",
                )
                .with_detail("pluginId", record.plugin_id.clone())
                .with_detail("providerInstanceId", record.instance_id.clone())
            })
    }

    async fn set_instance_diagnostic(
        &self,
        record: &ProviderInstanceRecord,
        diagnostic: Option<HostError>,
    ) -> HostResult<()> {
        let mut plugins = self.inner.plugins.write().await;
        let entry = plugins
            .get_mut(&record.plugin_id)
            .ok_or_else(|| unknown_plugin(&record.plugin_id))?;
        let runtime = entry.instances.get_mut(&record.instance_id).ok_or_else(|| {
            HostError::new(
                "unknown_provider_instance",
                "Provider instance is not configured by the current plugin catalog",
            )
            .with_detail("pluginId", record.plugin_id.clone())
            .with_detail("providerInstanceId", record.instance_id.clone())
        })?;
        runtime.diagnostic = diagnostic;
        Ok(())
    }

    async fn finish_start_failure(
        &self,
        plugin_id: &str,
        generation: u64,
        error: HostError,
        stderr_diagnostics: Vec<StderrDiagnostic>,
        process_exit: Option<PluginProcessExit>,
    ) {
        let update = {
            let mut plugins = self.inner.plugins.write().await;
            let Some(entry) = plugins.get_mut(plugin_id) else {
                return;
            };
            if entry.generation != generation {
                return;
            }
            let previous_state = entry.state;
            entry.state = PluginRuntimeState::Crashed;
            entry.diagnostic = Some(error);
            entry.process = None;
            entry.process_exit = process_exit;
            entry.stderr_diagnostics = stderr_diagnostics;
            HostUpdate::PluginStateChanged {
                snapshot: entry.snapshot(),
                previous_state,
            }
        };
        if let Err(error) = self.send_update(update).await {
            eprintln!("Provider Host failed to publish startup failure: {error}");
        }
    }

    async fn fail_started_process(
        &self,
        plugin_id: &str,
        generation: u64,
        process: Arc<PluginProcess>,
        error: HostError,
    ) {
        if !self.startup_is_current(plugin_id, generation, &process).await {
            return;
        }
        let process_exit = process
            .force_kill(format!("Provider startup failed: {}", error.message))
            .await
            .ok();
        self.finish_start_failure(
            plugin_id,
            generation,
            error,
            process.stderr_diagnostics(),
            process_exit,
        )
        .await;
    }

    async fn startup_is_current(
        &self,
        plugin_id: &str,
        generation: u64,
        process: &Arc<PluginProcess>,
    ) -> bool {
        let plugins = self.inner.plugins.read().await;
        !self.inner.shutting_down.load(Ordering::SeqCst)
            && plugins.get(plugin_id).is_some_and(|entry| {
                entry.generation == generation
                    && entry.state == PluginRuntimeState::Starting
                    && entry
                        .process
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, process))
            })
    }


}
