use super::gateway::Gateway;
use super::generated::{
    EventSequence, ProtocolError, ProtocolEvent, ProtocolRequest, ProtocolResponse,
};
use super::provider_host_compat::CompatProviderGateway;
use super::transport::{LocalTransport, Transport};
use crate::agent::codex_desktop_ipc::{
    CodexDesktopCompanionAdapter, CodexDesktopCompanionSnapshot,
};
use crate::agent_runtime::{
    AgentRuntime, AgentRuntimeCandidate, AgentRuntimeDiagnostic, AgentRuntimeInstallation,
    AgentRuntimeSource, AgentRuntimeStatus,
};
use crate::platform::host_identity::computer_name;
use crate::settings::load_app_settings;
use codepet_lan_channel_sdk::DeviceDescriptor;
use codepet_provider_sdk::{
    RuntimeCandidate, RuntimeCandidateSource, RuntimeGetInstalledRequest, RuntimeSelectRequest,
};
use codepet_host::{
    DeviceRegistry, HostError, PluginCatalog, PluginCatalogConfig, PluginManager,
    PluginManagerConfig, PluginRuntimeState, ProviderGatewayService, ProviderInstanceRegistry,
    RemoteAccessConfig, RemoteAccessManager, StderrDiagnostic,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tokio::sync::Notify;

pub const RUNTIME_GATEWAY_EVENT: &str = "runtime-gateway-event";
pub const CODEX_DESKTOP_COMPANION_EVENT: &str = "codex-desktop-companion-event";

#[tauri::command]
pub(crate) async fn codepet_gateway_request(state: tauri::State<'_, ProviderHostState>, request: codepet_gateway_sdk::ProtocolRequest) -> Result<codepet_gateway_sdk::JsonRpcResponse, String> {
    let gateway = state.gateway.as_ref().ok_or("Provider Gateway is unavailable")?;
    Ok(gateway.dispatch_for_local_client("desktop-main", request).await)
}
pub const BUNDLED_PROVIDER_PLUGINS_DIRECTORY_ENV: &str =
    "CODEPET_BUNDLED_PROVIDER_PLUGINS_DIR";

#[derive(Clone)]
pub struct RuntimeGatewayState {
    compat: CompatProviderGateway,
}

impl Default for RuntimeGatewayState {
    fn default() -> Self {
        Self::new(None)
    }
}

impl RuntimeGatewayState {
    pub fn new(gateway: Option<Arc<ProviderGatewayService>>) -> Self {
        Self {
            compat: CompatProviderGateway::new(gateway),
        }
    }

    pub async fn request(&self, request: ProtocolRequest) -> ProtocolResponse {
        self.compat.request(request).await
    }

    pub fn replay(
        &self,
        after_event_sequence: Option<EventSequence>,
    ) -> Result<Vec<ProtocolEvent>, ProtocolError> {
        self.compat.replay(after_event_sequence)
    }
}

#[derive(Clone)]
pub(crate) struct ProviderHostState {
    manager: Option<Arc<PluginManager>>,
    gateway: Option<Arc<ProviderGatewayService>>,
    started: Arc<AtomicBool>,
    shutdown_started: Arc<AtomicBool>,
    shutdown_completed: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProviderConnectionView {
    /// Canonical package identity. provider_id remains a legacy desktop alias.
    plugin_id: String,
    provider_id: String,
    features: Option<Vec<codepet_provider_sdk::ProviderFeature>>,
    display_name: String,
    icon: Option<String>,
    version: Option<String>,
    default_workspace_root: Option<String>,
    connection_status: codepet_provider_sdk::ConnectionStatus,
    generation: u64,
    instances: Vec<ProviderInstanceConnectionView>,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ProviderInstanceConnectionView { instance_id: String, id: String, status: codepet_provider_sdk::InstanceStatus }

#[tauri::command]
pub(crate) async fn provider_connection_status(state: tauri::State<'_, ProviderHostState>) -> Result<Vec<ProviderConnectionView>, String> {
    Ok(state.connection_views().await)
}

impl ProviderHostState {
    pub(crate) async fn instance_data_contexts(&self, plugin_id: &str) -> Vec<(String, String, serde_json::Value)> {
        let Some(manager) = &self.manager else { return vec![]; };
        manager.snapshots().await.into_iter().filter(|snapshot| snapshot.catalog.plugin_id == plugin_id)
            .flat_map(|snapshot| snapshot.instances).filter(|instance| instance.record.enabled)
            .map(|instance| (instance.record.instance_id, instance.record.display_name, serde_json::json!(instance.record.settings))).collect()
    }
    pub(crate) fn from_app<R: Runtime>(
        app: &AppHandle<R>,
    ) -> Result<(Self, Arc<RemoteAccessManager>), HostError> {
        let bundled_directory = bundled_provider_plugins_directory(app)?;
        let (manager, gateway, remote_access) =
            configured_provider_runtime(&bundled_directory)?;
        Ok((Self::new(manager, gateway), remote_access))
    }

    pub(crate) fn new(
        manager: Arc<PluginManager>,
        gateway: Arc<ProviderGatewayService>,
    ) -> Self {
        gateway.set_notice_activator(Arc::new(crate::platform::notice_activation::SystemNoticeActivator));
        Self {
            manager: Some(manager),
            gateway: Some(gateway),
            started: Arc::new(AtomicBool::new(false)),
            shutdown_started: Arc::new(AtomicBool::new(false)),
            shutdown_completed: Arc::new(AtomicBool::new(false)),
            shutdown_notify: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn unavailable() -> Self {
        Self {
            manager: None,
            gateway: None,
            started: Arc::new(AtomicBool::new(false)),
            shutdown_started: Arc::new(AtomicBool::new(false)),
            shutdown_completed: Arc::new(AtomicBool::new(false)),
            shutdown_notify: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn start_notice_observation(&self) {
        if let Some(manager)=self.manager.clone(){tauri::async_runtime::spawn(async move{manager.start_notice_observation();});}
    }

    pub(crate) fn gateway(&self) -> Option<Arc<ProviderGatewayService>> {
        self.gateway.clone()
    }

    pub(crate) async fn connection_views(&self) -> Vec<ProviderConnectionView> {
        let Some(manager) = self.manager.as_ref() else { return vec![]; };
        manager.snapshots().await.into_iter().map(|snapshot| ProviderConnectionView {
            display_name: snapshot.reported.as_ref().map(|p| p.display_name.clone()).unwrap_or(snapshot.catalog.display_name),
            icon: Some(snapshot.catalog.icon),
            version: snapshot.reported.as_ref().map(|p| p.version.clone()),
            default_workspace_root: snapshot.reported.as_ref().and_then(|p| p.default_workspace_root.clone()),
            plugin_id: snapshot.catalog.plugin_id.clone(),
            features: snapshot.reported.as_ref().and_then(|p| p.features.clone()),
            provider_id: snapshot.catalog.plugin_id,
            connection_status: snapshot.connection_status,
            generation: snapshot.generation,
            instances: snapshot.instances.into_iter().map(|instance| ProviderInstanceConnectionView {
                instance_id: instance.record.instance_id.clone(),
                id: instance.record.instance_id,
                status: instance.instance.map(|i| i.status).unwrap_or(codepet_provider_sdk::InstanceStatus::Created),
            }).collect(),
        }).collect()
    }

    pub(crate) async fn runtime_views(&self) -> Vec<AgentRuntime> {
        let Some(manager) = self.manager.as_ref() else { return Vec::new() };
        let mut views = Vec::new();
        // Start reads together; one missing or slow Provider must not serialize its peers.
        let reads: Vec<_> = manager.snapshots().await.into_iter().filter(|snapshot| snapshot.catalog.enabled)
            .map(|snapshot| {
                let manager = manager.clone();
                let plugin_id = snapshot.catalog.plugin_id.clone();
                let read = tokio::spawn(async move {
                    manager.runtime_get_installed(&plugin_id, RuntimeGetInstalledRequest { refresh: None }).await
                });
                (snapshot, read)
            }).collect();
        for (snapshot, read) in reads {
            let plugin_id = snapshot.catalog.plugin_id.clone();
            let display_name = snapshot.reported.as_ref().map(|reported| reported.display_name.clone())
                .unwrap_or_else(|| snapshot.catalog.display_name.clone());
            let configured_executable = None;
            let initializing = snapshot.state == PluginRuntimeState::Starting
                || (snapshot.state == PluginRuntimeState::Stopped && snapshot.generation == 0
                    && !self.shutdown_started.load(Ordering::SeqCst));
            if initializing {
                views.push(AgentRuntime {
                    provider_id: plugin_id,
                    display_name,
                    status: AgentRuntimeStatus::Loading,
                    resolved_executable: None,
                    source: None,
                    configured_executable,
                    version: None,
                    diagnostic: None,
                    installed: Vec::new(),
                });
                continue;
            }
            let inventory = read.await.unwrap_or_else(|error| Err(HostError::new(
                "runtime_scan_task_failed", format!("Runtime inventory read failed: {error}"),
            )));
            let scan_diagnostic = manager.snapshot(&plugin_id).await.ok()
                .and_then(|current| current.runtime_inventory_diagnostic);
            match inventory {
                Ok(inventory) => {
                    if inventory.selection_required == Some(false) {
                        views.push(AgentRuntime {
                            provider_id: plugin_id, display_name,
                            status: AgentRuntimeStatus::NotRequired,
                            resolved_executable: None, source: None, configured_executable: None,
                            version: None, diagnostic: None, installed: Vec::new(),
                        });
                        continue;
                    }
                    let installed = inventory.harness_list.into_iter().map(|installation| AgentRuntimeInstallation {
                        executable_path: installation.executable_path,
                        version: installation.version,
                        source: agent_runtime_source(installation.source),
                        minimum_version: installation.minimum_version,
                        incompatibility_reason: installation.incompatibility_reason,
                    }).collect::<Vec<_>>();
                    let selected = inventory.selected.map(|installation| AgentRuntimeInstallation {
                        executable_path: installation.executable_path,
                        version: installation.version,
                        source: agent_runtime_source(installation.source),
                        minimum_version: installation.minimum_version,
                        incompatibility_reason: installation.incompatibility_reason,
                    });
                    let configured_executable = selected.as_ref()
                        .filter(|runtime| runtime.source == AgentRuntimeSource::Configured)
                        .map(|runtime| runtime.executable_path.clone());
                    views.push(AgentRuntime {
                        provider_id: plugin_id,
                        display_name: display_name.clone(),
                        status: if inventory.scanning==Some(true) {
                            AgentRuntimeStatus::Loading
                        } else if selected.is_none() {
                            AgentRuntimeStatus::Unavailable
                        } else {
                            AgentRuntimeStatus::Ready
                        },
                        resolved_executable: selected.as_ref().map(|installation| installation.executable_path.clone()),
                        source: selected.as_ref().map(|installation| installation.source),
                        configured_executable,
                        version: selected.as_ref().map(|installation| installation.version.clone()),
                        diagnostic: if let Some(error) = scan_diagnostic {
                            Some(AgentRuntimeDiagnostic { code: "runtime-scan-failed".into(), message: error.to_string() })
                        } else if inventory.scanning==Some(true) { None } else if let Some(message)=inventory.scan_error {
                            Some(AgentRuntimeDiagnostic {code:"runtime-scan-failed".into(),message})
                        } else {
                            (!installed.iter().any(|runtime| runtime.incompatibility_reason.is_none())).then(|| AgentRuntimeDiagnostic {
                                code: "runtime-not-found".to_string(),
                                message: format!("{display_name} Provider did not find a compatible local runtime"),
                            })
                        },
                        installed,
                    });
                }
                Err(error) => views.push(AgentRuntime {
                    provider_id: plugin_id,
                    display_name,
                    status: AgentRuntimeStatus::Unavailable,
                    resolved_executable: None,
                    source: None,
                    configured_executable,
                    version: None,
                    diagnostic: Some(AgentRuntimeDiagnostic {
                        code: if snapshot.state == PluginRuntimeState::Ready { "runtime-api-unavailable" } else { "provider-unavailable" }.to_string(),
                        message: error.to_string(),
                    }),
                    installed: Vec::new(),
                }),
            }
        }
        views
    }

    pub(crate) async fn remove_plugin(&self, plugin_id: String) -> Result<(), String> {
        let manager = self.manager.as_ref().ok_or("Provider Host is unavailable")?.clone();
        let settings = load_app_settings().map_err(|e| e.to_string())?;
        let root = crate::paths::data(&settings).join("versions/providers");
        tokio::spawn(async move { manager.remove_plugin(&plugin_id, root).await })
            .await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())
    }

    pub(crate) async fn import_plugin(&self, manifest: PathBuf) -> Result<codepet_host::ProviderImportResult, String> {
        let manager = self.manager.as_ref().ok_or("Provider Host is unavailable")?.clone();
        let settings = load_app_settings().map_err(|error| error.to_string())?;
        let root = crate::paths::data(&settings).join("versions/providers");
        // Finish registration even if the invoking window closes during the import.
        tokio::spawn(async move { manager.import_plugin(manifest, root).await })
            .await.map_err(|error| error.to_string())?.map_err(|error| error.to_string())
    }

    pub(crate) async fn rescan_runtime(&self, plugin_id: &str) -> Result<(), String> {
        self.manager.as_ref().ok_or_else(|| "Provider Host is unavailable".to_string())?
            .runtime_get_installed(plugin_id, RuntimeGetInstalledRequest { refresh: Some(true) }).await.map(|_| ()).map_err(|error| error.to_string())
    }

    pub(crate) async fn rescan_builtin_runtimes(&self) -> Result<Vec<AgentRuntime>, String> {
        let manager = self.manager.as_ref().ok_or("Provider Host is unavailable")?;
        // Enumerate the catalog, not runtime_views: a probe must not wait for a
        // different plugin's initial read before it can even begin.
        let ids = manager.snapshots().await.into_iter()
            .filter(|snapshot| snapshot.catalog.enabled && matches!(snapshot.catalog.plugin_id.as_str(),
                "dev.codepet.codex" | "dev.codepet.claude" | "dev.codepet.opencode" | "dev.codepet.agy.hub"))
            .map(|snapshot| snapshot.catalog.plugin_id).collect();
        let outcomes = manager.refresh_runtime_inventories(ids).await;
        let mut views = self.runtime_views().await;
        for (id, result) in outcomes {
            if let Err(error) = result {
                if let Some(view) = views.iter_mut().find(|view| view.provider_id == id) {
                    view.diagnostic = Some(AgentRuntimeDiagnostic {
                        code: "runtime-scan-failed".into(), message: error.to_string(),
                    });
                }
            }
        }
        Ok(views)
    }

    pub(crate) async fn runtime_view(&self, plugin_id: &str) -> Result<AgentRuntime, String> {
        self.runtime_views().await.into_iter().find(|runtime| runtime.provider_id == plugin_id)
            .ok_or_else(|| format!("unknown Provider plugin: {plugin_id}"))
    }

    pub(crate) async fn reset_runtime(&self, provider_id: &str) -> Result<(), String> {
        let manager = self.manager.as_ref().ok_or_else(|| "Provider Host is unavailable".to_string())?;
        manager.restart_plugin(provider_id).await.map_err(|error| error.to_string())
    }

    pub(crate) async fn select_runtime(
        &self,
        provider_id: &str,
        candidate: AgentRuntimeCandidate,
    ) -> Result<AgentRuntimeInstallation, String> {
        let manager = self.manager.as_ref().ok_or_else(|| "Provider Host is unavailable".to_string())?;
        let response = manager.runtime_select(
            provider_id,
            RuntimeSelectRequest { candidate: provider_runtime_candidate(candidate) },
        ).await.map_err(|error| error.to_string())?;
        let selected = response.selected;
        if let Some(selected) = selected {
            return Ok(AgentRuntimeInstallation {
                executable_path: selected.executable_path, version: selected.version,
                source: agent_runtime_source(selected.source), minimum_version: selected.minimum_version,
                incompatibility_reason: selected.incompatibility_reason,
            });
        }
        let pending = response.pending.ok_or_else(|| "Provider did not acknowledge runtime selection".to_string())?;
        // Legacy desktop IPC uses an empty version only for this pending acknowledgement.
        // Provider/Gateway inventory continues to contain verified installations only.
        Ok(AgentRuntimeInstallation { executable_path: pending.executable_path, version: String::new(),
            source: agent_runtime_source(pending.source), minimum_version: None, incompatibility_reason: None })
    }

    pub(crate) fn start_in_background(&self) {
        let (Some(manager), Some(gateway)) = (self.manager.clone(), self.gateway.clone()) else {
            return;
        };
        if self
            .started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        for diagnostic in manager.catalog_diagnostics() {
            crate::app_log::error(
                "provider_host",
                &format!("{} path={:?}", diagnostic.message, diagnostic.path),
            );
        }
        spawn_provider_host_startup(manager, gateway);
    }

    pub(crate) fn shutdown_completed(&self) -> bool {
        self.shutdown_completed.load(Ordering::SeqCst)
    }

    pub(crate) async fn shutdown_once(&self) -> bool {
        if self
            .shutdown_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            loop {
                let notified = self.shutdown_notify.notified();
                if self.shutdown_completed() {
                    break;
                }
                notified.await;
            }
            return true;
        }

        if let Some(manager) = self.manager.as_ref() {
            let shutdown_timeout = manager.shutdown_timeout();
            let force_kill = match tokio::time::timeout(shutdown_timeout, manager.shutdown()).await {
                Ok(outcomes) => {
                    let mut failed = false;
                    for (plugin_id, outcome) in outcomes {
                        if let Err(error) = outcome {
                            failed = true;
                            crate::app_log::error(
                                "provider_host",
                                &format!(
                                    "Provider shutdown failed plugin_id={plugin_id} error={error:?}"
                                ),
                            );
                        }
                    }
                    failed
                }
                Err(_) => {
                    crate::app_log::error(
                        "provider_host",
                        "Provider Manager exceeded its bounded shutdown window",
                    );
                    true
                }
            };
            if force_kill {
                for (plugin_id, outcome) in manager
                    .force_kill_all("Tauri Provider Host shutdown timeout")
                    .await
                {
                    if let Err(error) = outcome {
                        crate::app_log::error(
                            "provider_host",
                            &format!(
                                "Provider force kill failed plugin_id={plugin_id} error={error:?}"
                            ),
                        );
                    }
                }
            }
        }

        self.shutdown_completed.store(true, Ordering::SeqCst);
        self.shutdown_notify.notify_waiters();
        true
    }
}

fn provider_runtime_candidate(candidate: AgentRuntimeCandidate) -> RuntimeCandidate {
    RuntimeCandidate {
        executable_path: candidate.executable_path,
        source: match candidate.source {
            AgentRuntimeSource::Configured => RuntimeCandidateSource::Configured,
            AgentRuntimeSource::Environment => RuntimeCandidateSource::Environment,
            AgentRuntimeSource::CurrentPath => RuntimeCandidateSource::CurrentPath,
            AgentRuntimeSource::LoginShell => RuntimeCandidateSource::LoginShell,
            AgentRuntimeSource::MacosApplication => RuntimeCandidateSource::MacosApplication,
            AgentRuntimeSource::WindowsApplication => RuntimeCandidateSource::WindowsApplication,
        },
    }
}

fn agent_runtime_source(source: RuntimeCandidateSource) -> AgentRuntimeSource {
    match source {
        RuntimeCandidateSource::Configured | RuntimeCandidateSource::Unrecognized(_) => AgentRuntimeSource::Configured,
        RuntimeCandidateSource::Environment => AgentRuntimeSource::Environment,
        RuntimeCandidateSource::CurrentPath => AgentRuntimeSource::CurrentPath,
        RuntimeCandidateSource::LoginShell => AgentRuntimeSource::LoginShell,
        RuntimeCandidateSource::MacosApplication => AgentRuntimeSource::MacosApplication,
        RuntimeCandidateSource::WindowsApplication => AgentRuntimeSource::WindowsApplication,
    }
}

fn spawn_provider_host_startup(
    manager: Arc<PluginManager>,
    gateway: Arc<ProviderGatewayService>,
) -> tauri::async_runtime::JoinHandle<()> {
    tauri::async_runtime::spawn(async move {
        if !gateway.start_event_forwarding() {
            crate::app_log::error(
                "provider_host",
                "Provider Gateway event forwarding was already started or unavailable",
            );
        }
        for (plugin_id, outcome) in manager.start_enabled().await {
            match outcome {
                Ok(()) => crate::app_log::info(
                    "provider_host",
                    &format!("Provider plugin initialized plugin_id={plugin_id}"),
                ),
                Err(error) => {
                    let snapshot = manager.snapshot(&plugin_id).await.ok();
                    crate::app_log::error(
                        "provider_host",
                        &format!(
                            "Provider plugin initialization failed plugin_id={plugin_id} error={error:?} state={:?} stderr={:?}",
                            snapshot.as_ref().map(|snapshot| snapshot.state),
                            snapshot
                                .as_ref()
                                .and_then(|snapshot| snapshot.stderr_diagnostics.last())
                        ),
                    );
                }
            }
        }
    })
}

fn bundled_provider_plugins_directory<R: Runtime>(
    app: &AppHandle<R>,
) -> Result<PathBuf, HostError> {
    if let Some(configured) = std::env::var_os(BUNDLED_PROVIDER_PLUGINS_DIRECTORY_ENV)
        .filter(|value| !value.is_empty())
    {
        let configured = PathBuf::from(configured);
        if !configured.is_absolute() {
            return Err(HostError::new(
                "bundled_provider_directory_not_absolute",
                format!(
                    "{} must be an absolute path, received {}",
                    BUNDLED_PROVIDER_PLUGINS_DIRECTORY_ENV,
                    configured.display()
                ),
            ));
        }
        return Ok(configured);
    }
    crate::paths::for_package(app.package_info())
        .map(|paths| paths.provider_plugins())
        .map_err(|error| {
            HostError::new(
                "bundled_provider_directory_resolution_failed",
                format!("resolve bundled Provider plugin resource directory: {error}"),
            )
        })
}

fn provider_catalog_config(
    data_directory: &Path,
    bundled_provider_directory: &Path,
    additional_directories: &[String],
) -> PluginCatalogConfig {
    let mut catalog_config = PluginCatalogConfig::for_data_directory(data_directory)
        .with_bundled_directory(bundled_provider_directory);
    for directory in additional_directories {
        let directory = directory.trim();
        if !directory.is_empty() {
            let directory = PathBuf::from(directory);
            let directory = if directory.is_absolute() {
                directory
            } else {
                data_directory.join(directory)
            };
            catalog_config = catalog_config.with_directory(directory);
        }
    }
    catalog_config
}

fn provider_manager_config(settings: &crate::settings::AppSettings) -> PluginManagerConfig {
    let mut config = PluginManagerConfig::default();
    config.provider_data_root = Some(crate::paths::data(settings).join("providers"));
    config.provider_logs_root = Some(crate::paths::data(settings).join("logs/providers"));
    config.process.max_frame_bytes = codepet_host::provider_sdk::MAX_PROVIDER_FRAME_BYTES;
    config.process.stderr_observer = Some(record_provider_transport_diagnostic);
    config
}

fn record_provider_transport_diagnostic(diagnostic: &StderrDiagnostic) {
    if diagnostic
        .line
        .contains("\"schema\":\"codepet.provider.transport.v1\"")
    {
        crate::app_log::info(
            "provider_transport",
            &format!(
                "Provider Runtime transport metric truncated={} payload={}",
                diagnostic.truncated, diagnostic.line
            ),
        );
    }
}

fn configured_provider_runtime(
    bundled_provider_directory: &Path,
) -> Result<
    (
        Arc<PluginManager>,
        Arc<ProviderGatewayService>,
        Arc<RemoteAccessManager>,
    ),
    HostError,
> {
    let settings = load_app_settings().map_err(HostError::from)?;
    let data_directory = crate::paths::data(&settings);
    let state_database = data_directory.join(codepet_host::APP_STATE_DATABASE);
    let device = Arc::new(DeviceRegistry::open(
        state_database.clone(),
        computer_name(),
    )?);
    for diagnostic in device.diagnostics() {
        crate::app_log::error(
            "provider_host",
            &format!(
                "{} path={} recovered_path={:?}",
                diagnostic.message,
                diagnostic.path.display(),
                diagnostic.recovered_path
            ),
        );
    }
    let catalog_config = provider_catalog_config(
        &data_directory,
        bundled_provider_directory,
        &settings.provider_plugins.directories,
    );
    let catalog = PluginCatalog::discover(catalog_config);
    let instances = ProviderInstanceRegistry::open(
        state_database.clone(),
        device.identity().device_id.clone(),
    )?;
    let local_device_descriptor = local_device_descriptor(&device.identity().display_name);
    let mut remote_config = RemoteAccessConfig::for_data_directory(&data_directory);
    remote_config.signaling_service = settings.connection.signaling_service.clone();
    let remote_access = Arc::new(RemoteAccessManager::open(
        remote_config,
        device.clone(),
        local_device_descriptor,
    )?);
    let manager = Arc::new(PluginManager::with_device_registry(
        device,
        catalog,
        instances,
        provider_manager_config(&settings),
    )?);
    match crate::app::event_journal::journal() {
        Ok(journal) => manager.set_event_journal(journal.clone()),
        Err(error) => crate::app_log::error("event-journal", &error),
    }
    manager.enable_connection_heartbeats();
    let gateway = Arc::new(ProviderGatewayService::with_remote_identity_and_state_path(
        manager.clone(),
        {
            let identity = remote_access.remote_host_identity();
            codepet_host::RemoteHostIdentity {
                device_id: identity.device_id,
                descriptor: identity.descriptor,
            }
        },
        state_database,
    )?);
    Ok((manager, gateway, remote_access))
}

fn local_device_descriptor(device_name: &str) -> DeviceDescriptor {
    let info = os_info::get();
    let operating_system = match info.os_type() {
        os_info::Type::Unknown => std::env::consts::OS.to_string(),
        os_type => os_type.to_string(),
    };
    let system_version = match info.version() {
        os_info::Version::Unknown => "unknown".to_string(),
        version => version.to_string(),
    };
    DeviceDescriptor {
        device_name: device_name.to_string(),
        operating_system: non_empty_system_value(operating_system, std::env::consts::OS),
        system_version: non_empty_system_value(system_version, "unknown"),
    }
}

fn non_empty_system_value(value: String, fallback: &str) -> String {
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("unknown") {
        fallback.to_string()
    } else {
        value.to_string()
    }
}

#[derive(Clone)]
pub struct CodexDesktopCompanionState {
    gateway: Arc<Gateway>,
    transport: LocalTransport,
    codex_desktop: Option<Arc<CodexDesktopCompanionAdapter>>,
}

impl Default for CodexDesktopCompanionState {
    fn default() -> Self {
        let gateway = Arc::new(Gateway::default());
        let codex_desktop = Arc::new(CodexDesktopCompanionAdapter::spawn(gateway.event_sink()));
        if let Err(error) = gateway.registry().register(codex_desktop.clone()) {
            crate::app_log::error(
                "codex_desktop_companion",
                &format!("failed to register Codex Desktop IPC adapter error={error:?}"),
            );
        }
        Self {
            transport: LocalTransport::new(gateway.clone()),
            gateway,
            codex_desktop: Some(codex_desktop),
        }
    }
}

impl CodexDesktopCompanionState {
    pub fn new(gateway: Arc<Gateway>) -> Self {
        Self {
            transport: LocalTransport::new(gateway.clone()),
            gateway,
            codex_desktop: None,
        }
    }

    pub fn gateway(&self) -> &Arc<Gateway> {
        &self.gateway
    }

    pub fn transport(&self) -> &LocalTransport {
        &self.transport
    }

    pub fn snapshot(&self) -> Result<CodexDesktopCompanionSnapshot, ProtocolError> {
        self.codex_desktop
            .as_ref()
            .map(|adapter| adapter.snapshot())
            .ok_or_else(|| ProtocolError {
                code: "companion_state_error".to_string(),
                message: "Codex Desktop companion adapter is not registered".to_string(),
                retryable: true,
                details: None,
            })
    }
}

#[tauri::command]
pub async fn runtime_gateway_request(
    state: tauri::State<'_, RuntimeGatewayState>,
    request: ProtocolRequest,
) -> Result<ProtocolResponse, ProtocolError> {
    Ok(state.request(request).await)
}

#[tauri::command]
pub fn runtime_gateway_replay(
    state: tauri::State<'_, RuntimeGatewayState>,
    after_event_sequence: Option<EventSequence>,
) -> Result<Vec<ProtocolEvent>, ProtocolError> {
    state.replay(after_event_sequence)
}

#[tauri::command]
pub async fn codex_desktop_companion_request(
    state: tauri::State<'_, CodexDesktopCompanionState>,
    request: ProtocolRequest,
) -> Result<ProtocolResponse, ProtocolError> {
    let transport = state.transport().clone();
    Ok(transport.request(request).await)
}

#[tauri::command]
pub fn codex_desktop_companion_replay(
    state: tauri::State<'_, CodexDesktopCompanionState>,
    after_event_sequence: Option<EventSequence>,
) -> Result<Vec<ProtocolEvent>, ProtocolError> {
    state.transport().replay(after_event_sequence)
}

#[tauri::command]
pub fn codex_desktop_companion_snapshot(
    state: tauri::State<'_, CodexDesktopCompanionState>,
) -> Result<CodexDesktopCompanionSnapshot, ProtocolError> {
    state.snapshot()
}

pub fn start_runtime_gateway_event_bridge<R: Runtime>(
    app: AppHandle<R>,
    state: &RuntimeGatewayState,
) -> Result<(), ProtocolError> {
    if let Some(host) = app.try_state::<ProviderHostState>() {
        let host = host.inner().clone();
        if let Some(gateway) = host.gateway.as_ref() {
            if let Ok(mut events) = gateway.subscribe_local_events(Some(&gateway.current_local_event_cursor())) {
                let event_app = app.clone();
                tauri::async_runtime::spawn(async move {
                    while let Ok(event) = events.next_event().await {
                        let _ = event_app.emit("codepet-gateway-event", event);
                    }
                });
            }
        }
        if let Some(manager) = host.manager.as_ref() {
            let mut runtime_changes = manager.subscribe_runtime_changes();
            let runtime_app = app.clone();
            tauri::async_runtime::spawn(async move {
                while runtime_changes.changed().await.is_ok() {
                    let _ = runtime_app.emit("provider-runtime-changed", ());
                }
            });
            let mut changes = manager.subscribe_status_changes();
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    let _ = app.emit("provider-connection-status", host.connection_views().await);
                    if host.shutdown_started.load(Ordering::SeqCst) { break; }
                    if changes.changed().await.is_err() { break; }
                }
            });
        }
    }
    let mut subscription = state.compat.subscribe_current()?;
    tauri::async_runtime::spawn(async move {
        loop {
            match subscription.next_event().await {
                Ok(event) => {
                    let _ = app.emit(RUNTIME_GATEWAY_EVENT, event);
                }
                Err(error) => {
                    crate::app_log::error(
                        "runtime_gateway",
                        &format!("Provider Gateway compat event bridge stopped error={error:?}"),
                    );
                    break;
                }
            }
        }
    });
    Ok(())
}

pub fn start_codex_desktop_companion_event_bridge<R: Runtime>(
    app: AppHandle<R>,
    state: &CodexDesktopCompanionState,
) -> Result<(), ProtocolError> {
    start_local_event_bridge(
        app,
        state.gateway(),
        state.transport(),
        CODEX_DESKTOP_COMPANION_EVENT,
        "codex_desktop_companion",
    )
}

fn start_local_event_bridge<R: Runtime>(
    app: AppHandle<R>,
    gateway: &Arc<Gateway>,
    transport: &LocalTransport,
    event_name: &'static str,
    log_target: &'static str,
) -> Result<(), ProtocolError> {
    let current_sequence = gateway.current_event_sequence();
    let mut subscription = transport.subscribe(Some(current_sequence))?;
    tauri::async_runtime::spawn(async move {
        loop {
            match subscription.next_event().await {
                Ok(event) => {
                    let _ = app.emit(event_name, event);
                }
                Err(error) => {
                    crate::app_log::error(
                        log_target,
                        &format!("local event bridge stopped error={error:?}"),
                    );
                    break;
                }
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::agent_runtime::{AgentRuntimeStatus, CLAUDE_RUNTIME_PROVIDER_ID, CODEX_RUNTIME_PROVIDER_ID, OPENCODE_RUNTIME_PROVIDER_ID};
    use super::{
        local_device_descriptor, non_empty_system_value,
        provider_catalog_config, provider_manager_config, spawn_provider_host_startup,
        ProviderGatewayService, ProviderHostState,
    };
    use codepet_host::{
        DeviceRegistry, PluginCatalog, PluginCatalogConfig, PluginDescriptor,
        PluginInstanceConfig, PluginManager, PluginManagerConfig,
        PluginRuntimeState, ProviderInstanceRegistry,
    };
    use std::path::{Path, PathBuf};

    use std::process::Command;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Barrier;

    #[test]
    fn notice_observation_can_start_from_the_native_setup_thread(){
        assert!(tokio::runtime::Handle::try_current().is_err());
        let dir=tempfile::tempdir().unwrap();let device=DeviceRegistry::open(dir.path().join("device.json"),"Notice startup test").unwrap();
        let registry=ProviderInstanceRegistry::open(dir.path().join("instances.json"),device.identity().device_id.clone()).unwrap();
        let manager=Arc::new(PluginManager::new(device,PluginCatalog::discover(PluginCatalogConfig::default()),registry,PluginManagerConfig::default()).unwrap());
        let gateway=Arc::new(ProviderGatewayService::new(manager.clone()).unwrap());let host=ProviderHostState::new(manager.clone(),gateway);
        host.start_notice_observation();tauri::async_runtime::block_on(manager.shutdown());
    }

    #[test]
    fn local_device_descriptor_has_stable_name_and_non_empty_system_fields() {
        let descriptor = local_device_descriptor("Test Device");
        assert_eq!(descriptor.device_name, "Test Device");
        assert!(!descriptor.operating_system.trim().is_empty());
        assert!(!descriptor.system_version.trim().is_empty());
        assert_eq!(
            non_empty_system_value("Unknown".to_string(), "fallback"),
            "fallback"
        );
        assert_eq!(
            non_empty_system_value("  value  ".to_string(), "fallback"),
            "value"
        );
    }

    #[test]
    fn provider_host_uses_the_shared_provider_frame_v1_limit() {
        assert_eq!(
            provider_manager_config(&crate::settings::AppSettings::default()).process.max_frame_bytes,
            codepet_host::provider_sdk::MAX_PROVIDER_FRAME_BYTES
        );
    }

    #[test]
    fn provider_host_startup_enters_tauri_runtime_before_gateway_forwarding() {
        let directory = tempfile::tempdir().unwrap();
        let device = DeviceRegistry::open(directory.path().join("device.json"), "Test Device")
            .unwrap();
        let instances = ProviderInstanceRegistry::open(
            directory.path().join("instances.json"),
            device.identity().device_id.clone(),
        )
        .unwrap();
        let manager = Arc::new(
            PluginManager::new(
                device,
                PluginCatalog::discover(PluginCatalogConfig::default()),
                instances,
                PluginManagerConfig::default(),
            )
            .unwrap(),
        );
        let gateway = Arc::new(ProviderGatewayService::new(manager.clone()).unwrap());

        let startup = spawn_provider_host_startup(manager, gateway);
        tauri::async_runtime::block_on(startup).unwrap();
    }

    #[test]
    fn catalog_discovers_all_four_providers_from_the_bundled_directory() {
        let directory = tempfile::tempdir().unwrap();
        let data_directory = directory.path().join("data");
        let bundled_directory = directory.path().join("bundled/provider-plugins");
        for (name, plugin_id, transport) in [
            ("codex", "dev.codepet.codex", "stdio-codepet-mux-v1"),
            ("opencode", "dev.codepet.opencode", "stdio-codepet-mux-v1"),
            ("claude", "dev.codepet.claude", "stdio-codepet-mux-v1"),
            ("agy-hub", "dev.codepet.agy.hub", "stdio-jsonrpc-v1"),
        ] {
            let provider_directory = bundled_directory.join(name);
            std::fs::create_dir_all(&provider_directory).unwrap();
            std::fs::write(
                provider_directory.join("codepet-provider.json"),
                serde_json::to_vec(&serde_json::json!({
                    "manifestVersion": 2, "transport": transport,
                    "pluginId": plugin_id,
                    "displayName": name,
                    "icon":"https://example.com/provider.png",
                    "command": format!("codepet-provider-{name}"),
                    "enabled": true,
                    "instances": [{
                        "instanceId": name,
                        "instanceKind": name,
                        "displayName": name,
                        "settings": {},
                        "enabled": true
                    }]
                }))
                .unwrap(),
            )
            .unwrap();
        }
        // Simulate an older externally-imported copy of agy-hub in versions/providers.
        let legacy_agy_hub = data_directory.join("versions/providers/dev.codepet.agy.hub");
        std::fs::create_dir_all(&legacy_agy_hub).unwrap();
        std::fs::write(
            legacy_agy_hub.join("codepet-provider.json"),
            serde_json::to_vec(&serde_json::json!({
                "manifestVersion": 2, "transport": "stdio-jsonrpc-v1",
                "pluginId": "dev.codepet.agy.hub",
                "displayName": "Antigravity Hub (Old)",
                "icon":"https://example.com/provider.png",
                "command": "./bin/codepet-provider-agy-hub",
                "enabled": true,
                "instances": [{
                    "instanceId": "agy-hub",
                    "instanceKind": "agy-hub",
                    "displayName": "Antigravity Hub",
                    "settings": {},
                    "enabled": true
                }]
            }))
            .unwrap(),
        )
        .unwrap();

        let catalog = PluginCatalog::discover(provider_catalog_config(
            &data_directory,
            &bundled_directory,
            &[],
        ));
        assert!(catalog.diagnostics().is_empty(), "{:?}", catalog.diagnostics());
        let registry = ProviderInstanceRegistry::open(
            directory.path().join("instances.json"),
            "device-bundled-catalog".to_string(),
        )
        .unwrap();
        let mut plugin_ids = registry
            .synchronize_catalog(&catalog)
            .unwrap()
            .into_iter()
            .map(|record| record.plugin_id)
            .collect::<Vec<_>>();
        plugin_ids.sort();
        assert_eq!(
            plugin_ids,
            [
                "dev.codepet.agy.hub",
                "dev.codepet.claude",
                "dev.codepet.codex",
                "dev.codepet.opencode"
            ]
        );
    }

    #[cfg(any())]
    #[test]
    fn three_catalog_runtime_executables_are_overridden_by_resolver_values() {
        let directory = tempfile::tempdir().unwrap();
        let plugin_directory = directory.path().join("providers");
        let descriptors = [
            PluginDescriptor {
                plugin_id: "dev.codepet.codex".to_string(),
                display_name: "Codex".to_string(),
                icon: "https://avatars.githubusercontent.com/u/14957082?s=200&v=4".to_string(),
                executable: directory.path().join("codepet-provider-codex"),
                args: Vec::new(),
                env: Default::default(),
                enabled: true,
                instances: vec![PluginInstanceConfig {
                    instance_id: Some("codex".to_string()),
                    instance_kind: "codex".to_string(),
                    display_name: "Codex".to_string(),
                    settings: [
                        (
                            "appServerExecutable".to_string(),
                            serde_json::json!("manifest-codex"),
                        ),
                        ("preserved".to_string(), serde_json::json!(true)),
                    ]
                    .into_iter()
                    .collect(),
                    enabled: true,
                }],
            },
            PluginDescriptor {
                plugin_id: "dev.codepet.opencode".to_string(),
                display_name: "OpenCode".to_string(),
                icon: "https://opencode.ai/favicon-96x96-v3.png".to_string(),
                executable: directory.path().join("codepet-provider-opencode"),
                args: Vec::new(),
                env: Default::default(),
                enabled: true,
                instances: vec![PluginInstanceConfig {
                    instance_id: Some("opencode".to_string()),
                    instance_kind: "opencode".to_string(),
                    display_name: "OpenCode".to_string(),
                    settings: [
                        (
                            "serverExecutable".to_string(),
                            serde_json::json!("manifest-opencode"),
                        ),
                        (
                            "serverVersion".to_string(),
                            serde_json::json!("manifest-version"),
                        ),
                        ("preserved".to_string(), serde_json::json!(true)),
                    ]
                    .into_iter()
                    .collect(),
                    enabled: true,
                }],
            },
            PluginDescriptor {
                plugin_id: "dev.codepet.claude".to_string(),
                display_name: "Claude".to_string(),
                icon: "https://claude.ai/favicon.ico".to_string(),
                executable: directory.path().join("codepet-provider-claude"),
                args: Vec::new(),
                env: Default::default(),
                enabled: true,
                instances: vec![PluginInstanceConfig {
                    instance_id: Some("claude".to_string()),
                    instance_kind: "claude".to_string(),
                    display_name: "Claude".to_string(),
                    settings: [
                        (
                            "claudeExecutable".to_string(),
                            serde_json::json!("manifest-claude"),
                        ),
                        ("preserved".to_string(), serde_json::json!(true)),
                    ]
                    .into_iter()
                    .collect(),
                    enabled: true,
                }],
            },
        ];
        for (index, descriptor) in descriptors.into_iter().enumerate() {
            let directory = plugin_directory.join(index.to_string());
            std::fs::create_dir_all(&directory).unwrap();
            let mut manifest = serde_json::to_value(descriptor).unwrap();
            manifest
                .as_object_mut()
                .unwrap()
                .insert("manifestVersion".to_string(), serde_json::json!(2));
        manifest["transport"] = manifest["env"].get("CODEPET_PROVIDER_TRANSPORT").cloned().unwrap_or(serde_json::json!("stdio-codepet-mux-v1"));
            std::fs::write(
                directory.join("codepet-provider.json"),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .unwrap();
        }
        let mut catalog = PluginCatalog::discover(
            PluginCatalogConfig::default().with_directory(&plugin_directory),
        );
        let codex_executable = directory.path().join("resolved/codex");
        let opencode_executable = directory.path().join("resolved/opencode");
        let claude_executable = directory.path().join("resolved/claude");

        for (provider_id, display_name, executable, version) in [
            (
                CODEX_RUNTIME_PROVIDER_ID,
                "Codex",
                codex_executable.to_string_lossy().to_string(),
                None,
            ),
            (
                OPENCODE_RUNTIME_PROVIDER_ID,
                "OpenCode",
                opencode_executable.to_string_lossy().to_string(),
                Some("1.18.25"),
            ),
            (
                CLAUDE_RUNTIME_PROVIDER_ID,
                "Claude Code",
                claude_executable.to_string_lossy().to_string(),
                Some("2.1.251"),
            ),
        ] {
            let runtime = AgentRuntime {
                provider_id: provider_id.to_string(),
                display_name: display_name.to_string(),
                status: AgentRuntimeStatus::Ready,
                resolved_executable: Some(executable.clone()),
                source: Some(AgentRuntimeSource::Configured),
                configured_executable: Some(executable),
                version: version.map(str::to_string),
                diagnostic: None,
                installed: Vec::new(),
            };
            assert_eq!(inject_runtime_executable(&mut catalog, &runtime).unwrap(), 1);
        }

        let instances = ProviderInstanceRegistry::open(
            directory.path().join("instances.json"),
            "device-runtime-settings".to_string(),
        )
        .unwrap();
        let records = instances.synchronize_catalog(&catalog).unwrap();
        let codex = records
            .iter()
            .find(|record| record.plugin_id == "dev.codepet.codex")
            .unwrap();
        let opencode = records
            .iter()
            .find(|record| record.plugin_id == "dev.codepet.opencode")
            .unwrap();
        let claude = records
            .iter()
            .find(|record| record.plugin_id == "dev.codepet.claude")
            .unwrap();
        assert_eq!(
            codex.settings["appServerExecutable"],
            serde_json::json!(codex_executable)
        );
        assert_eq!(
            opencode.settings["serverExecutable"],
            serde_json::json!(opencode_executable)
        );
        assert_eq!(opencode.settings["serverVersion"], serde_json::json!("1.18.25"));
        assert_eq!(
            claude.settings["claudeExecutable"],
            serde_json::json!(claude_executable)
        );
        assert_eq!(codex.settings["preserved"], serde_json::json!(true));
        assert_eq!(opencode.settings["preserved"], serde_json::json!(true));
        assert_eq!(claude.settings["preserved"], serde_json::json!(true));

        for (provider_id, display_name) in [
            (CODEX_RUNTIME_PROVIDER_ID, "Codex"),
            (OPENCODE_RUNTIME_PROVIDER_ID, "OpenCode"),
            (CLAUDE_RUNTIME_PROVIDER_ID, "Claude Code"),
        ] {
            let runtime = AgentRuntime {
                provider_id: provider_id.to_string(),
                display_name: display_name.to_string(),
                status: AgentRuntimeStatus::Unavailable,
                resolved_executable: None,
                source: None,
                configured_executable: None,
                version: None,
                diagnostic: None,
                installed: Vec::new(),
            };
            assert_eq!(inject_runtime_executable(&mut catalog, &runtime).unwrap(), 1);
        }
        let records = instances.synchronize_catalog(&catalog).unwrap();
        let codex = records
            .iter()
            .find(|record| record.plugin_id == "dev.codepet.codex")
            .unwrap();
        let opencode = records
            .iter()
            .find(|record| record.plugin_id == "dev.codepet.opencode")
            .unwrap();
        let claude = records
            .iter()
            .find(|record| record.plugin_id == "dev.codepet.claude")
            .unwrap();
        assert!(!codex.settings.contains_key("appServerExecutable"));
        assert!(!opencode.settings.contains_key("serverExecutable"));
        assert!(!opencode.settings.contains_key("serverVersion"));
        assert!(!claude.settings.contains_key("claudeExecutable"));
        assert_eq!(codex.settings["preserved"], serde_json::json!(true));
        assert_eq!(opencode.settings["preserved"], serde_json::json!(true));
        assert_eq!(claude.settings["preserved"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn builtin_rescan_returns_healthy_views_and_scopes_errors_to_the_failed_provider() {
        let directory = tempfile::tempdir().unwrap();
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("crates/Cargo.toml");
        let executable = fake_provider_executable(&manifest);
        let control = directory.path().join("inventory-control.json");
        std::fs::write(&control, "{}").unwrap();
        for name in ["claude", "codex", "opencode"] {
            let root = directory.path().join("plugins").join(name);
            std::fs::create_dir_all(&root).unwrap();
            let id = format!("dev.codepet.{name}");
            let binary = if name == "claude" { directory.path().join("missing") } else { executable.clone() };
            std::fs::write(root.join("codepet-provider.json"), serde_json::to_vec(&serde_json::json!({
                "manifestVersion":2,"transport":"stdio-codepet-mux-v1","icon":"https://example.com/provider.png", "pluginId":id, "displayName":name, "command":binary,
                "env":{"CODEPET_FAKE_PLUGIN_ID":id,"CODEPET_FAKE_RUNTIME_CONTROL":control},
                "instances":[{"instanceId":name,"instanceKind":"fake","displayName":name,"settings":{}}]
            })).unwrap()).unwrap();
        }
        let device = DeviceRegistry::open(directory.path().join("device.json"), "Parallel probe test").unwrap();
        let registry = ProviderInstanceRegistry::open(directory.path().join("instances.json"), device.identity().device_id.clone()).unwrap();
        let catalog = PluginCatalog::discover(PluginCatalogConfig::default().with_directory(directory.path().join("plugins")));
        let manager = Arc::new(PluginManager::new(device, catalog, registry, PluginManagerConfig::default()).unwrap());
        let gateway = Arc::new(ProviderGatewayService::new(manager.clone()).unwrap()); gateway.start_event_forwarding();
        let host = ProviderHostState::new(manager.clone(), gateway);
        let _ = manager.start_enabled().await;
        let views = host.rescan_builtin_runtimes().await.expect("a failed Claude plugin must not fail the whole command");
        assert_eq!(views.len(), 3);
        for view in &views {
            if view.provider_id == "dev.codepet.claude" {
                assert_eq!(view.status, AgentRuntimeStatus::Unavailable);
                assert!(view.diagnostic.as_ref().unwrap().message.contains("dev.codepet.claude"));
            } else {
                assert_eq!(view.status, AgentRuntimeStatus::Ready, "{view:?}");
                assert_eq!(view.version.as_deref(), Some("1.0.0"));
                assert!(view.diagnostic.is_none());
            }
        }
        std::fs::write(&control, r#"{"error":true}"#).unwrap();
        let views = host.rescan_builtin_runtimes().await.unwrap();
        for view in views.iter().filter(|view| view.provider_id != "dev.codepet.claude") {
            assert_eq!(view.version.as_deref(), Some("1.0.0"), "a failed refresh keeps the last good inventory");
            assert!(view.diagnostic.is_some());
        }
        let views = host.runtime_views().await;
        assert!(views.iter().all(|view| view.diagnostic.is_some()), "ordinary snapshot reads must retain scan diagnostics");
        std::fs::write(&control, r#"{"version":"2.0.0"}"#).unwrap();
        let views = host.rescan_builtin_runtimes().await.unwrap();
        for view in views.iter().filter(|view| view.provider_id != "dev.codepet.claude") {
            assert_eq!(view.version.as_deref(), Some("2.0.0"));
            assert!(view.diagnostic.is_none());
        }
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn explicit_self_managed_runtime_does_not_report_missing_harness() {
        let directory = tempfile::tempdir().unwrap();
        let control = directory.path().join("runtime.json");
        std::fs::write(&control, r#"{"empty":true}"#).unwrap();
        let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("crates/Cargo.toml");
        assert!(Command::new("cargo").args(["build","--manifest-path"]).arg(workspace).args(["-p","codepet-host","--bin","codepet-host-fake-provider"]).status().unwrap().success());
        let binary = std::env::current_exe().unwrap().parent().unwrap().parent().unwrap().join(format!("codepet-host-fake-provider{}",std::env::consts::EXE_SUFFIX));
        let root = directory.path().join("plugins/self-managed"); std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("codepet-provider.json"),serde_json::to_vec(&serde_json::json!({
            "manifestVersion":2,"transport":"stdio-codepet-mux-v1","icon":"https://example.com/provider.png","pluginId":"test.self-managed","displayName":"Self managed","command":binary,
            "env":{"CODEPET_FAKE_PLUGIN_ID":"test.self-managed","CODEPET_FAKE_RUNTIME_CONTROL":control},"instances":[]
        })).unwrap()).unwrap();
        let device = DeviceRegistry::open(directory.path().join("device.json"),"Self managed test").unwrap();
        let registry = ProviderInstanceRegistry::open(directory.path().join("instances.json"),device.identity().device_id.clone()).unwrap();
        let manager = Arc::new(PluginManager::new(device,PluginCatalog::discover(PluginCatalogConfig::default().with_directory(root)),registry,PluginManagerConfig::default()).unwrap());
        let gateway = Arc::new(ProviderGatewayService::new(manager.clone()).unwrap()); gateway.start_event_forwarding();
        let host = ProviderHostState::new(manager.clone(),gateway);
        assert!(manager.start_enabled().await.iter().all(|(_,r)|r.is_ok()));
        let views=host.runtime_views().await;
        assert_eq!(views[0].status,AgentRuntimeStatus::Unavailable);
        assert_eq!(views[0].diagnostic.as_ref().unwrap().code,"runtime-not-found");
        std::fs::write(&control,r#"{"selectionRequired":false}"#).unwrap();
        manager.runtime_get_installed("test.self-managed",codepet_provider_sdk::RuntimeGetInstalledRequest{refresh:Some(true)}).await.unwrap();
        let views=host.runtime_views().await;
        assert_eq!(views[0].status,AgentRuntimeStatus::NotRequired);
        assert!(views[0].diagnostic.is_none());
        assert!(views[0].resolved_executable.is_none());
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn concurrent_provider_host_shutdown_force_kills_visible_startup_process() {
        let directory = tempfile::tempdir().unwrap();
        let initialize_marker = directory.path().join("initialize-received");
        let shutdown_marker = directory.path().join("shutdown-received");
        let pid_marker = directory.path().join("provider-pid");
        let fixture_manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("crates/Cargo.toml");
        let descriptor = PluginDescriptor {
            plugin_id: "dev.codepet.shutdown-race".to_string(),
            display_name: "Shutdown Race Fixture".to_string(),
            icon: "https://example.com/provider.png".into(),
            executable: fake_provider_executable(&fixture_manifest),
            args: Vec::new(),
            env: [
                (
                    "CODEPET_FAKE_PLUGIN_ID".to_string(),
                    "dev.codepet.shutdown-race".to_string(),
                ),
                (
                    "CODEPET_FAKE_INITIALIZE_DELAY_MS".to_string(),
                    "300".to_string(),
                ),
                (
                    "CODEPET_FAKE_INITIALIZE_MARKER".to_string(),
                    initialize_marker.display().to_string(),
                ),
                (
                    "CODEPET_FAKE_SHUTDOWN_RESPONSE_DELAY_MS".to_string(),
                    "500".to_string(),
                ),
                (
                    "CODEPET_FAKE_SHUTDOWN_MARKER".to_string(),
                    shutdown_marker.display().to_string(),
                ),
                (
                    "CODEPET_FAKE_PID_MARKER".to_string(),
                    pid_marker.display().to_string(),
                ),
            ]
            .into_iter()
            .collect(),
            enabled: true,
            instances: vec![PluginInstanceConfig {
                instance_id: Some("instance-shutdown-race".to_string()),
                instance_kind: "fake".to_string(),
                display_name: "Shutdown Race".to_string(),
                settings: Default::default(),
                enabled: true,
            }],
        };
        let plugin_directory = directory.path().join("providers/race");
        std::fs::create_dir_all(&plugin_directory).unwrap();
        let mut manifest = serde_json::to_value(descriptor).unwrap();
        manifest
            .as_object_mut()
            .unwrap()
            .insert("manifestVersion".to_string(), serde_json::json!(2));
        manifest["transport"] = manifest["env"].get("CODEPET_PROVIDER_TRANSPORT").cloned().unwrap_or(serde_json::json!("stdio-codepet-mux-v1"));
        std::fs::write(
            plugin_directory.join("codepet-provider.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let device = DeviceRegistry::open(directory.path().join("device.json"), "Race Device")
            .unwrap();
        let instances = ProviderInstanceRegistry::open(
            directory.path().join("instances.json"),
            device.identity().device_id.clone(),
        )
        .unwrap();
        let catalog = PluginCatalog::discover(
            PluginCatalogConfig::default().with_directory(directory.path().join("providers")),
        );
        let mut config = PluginManagerConfig::default();
        config.provider_data_root = Some(directory.path().join("provider-data"));
        config.provider_logs_root = Some(directory.path().join("logs/providers"));
        config.process.request_timeout = Duration::from_secs(2);
        config.process.shutdown_timeout = Duration::from_millis(100);
        let manager = Arc::new(
            PluginManager::new(device, catalog, instances, config).unwrap(),
        );
        let gateway = Arc::new(ProviderGatewayService::new(manager.clone()).unwrap());
        assert!(gateway.start_event_forwarding());
        let provider_host = ProviderHostState::new(manager.clone(), gateway);
        let initial_views = provider_host.runtime_views().await;
        assert_eq!(initial_views[0].status, AgentRuntimeStatus::Loading);
        assert!(initial_views[0].diagnostic.is_none());
        let startup_manager = manager.clone();
        let startup = tokio::spawn(async move { startup_manager.start_enabled().await });
        wait_for_file(&initialize_marker).await;
        wait_for_file(&pid_marker).await;
        let starting_views = provider_host.runtime_views().await;
        assert_eq!(starting_views[0].status, AgentRuntimeStatus::Loading);
        assert!(starting_views[0].diagnostic.is_none());

        let barrier = Arc::new(Barrier::new(3));
        let first_host = provider_host.clone();
        let first_barrier = barrier.clone();
        let first = tokio::spawn(async move {
            first_barrier.wait().await;
            let result = first_host.shutdown_once().await;
            (result, first_host.shutdown_completed())
        });
        let second_host = provider_host.clone();
        let second_barrier = barrier.clone();
        let second = tokio::spawn(async move {
            second_barrier.wait().await;
            let result = second_host.shutdown_once().await;
            (result, second_host.shutdown_completed())
        });
        barrier.wait().await;
        let first = first.await.unwrap();
        let second = second.await.unwrap();
        assert_eq!(first, (true, true));
        assert_eq!(second, (true, true));
        assert!(shutdown_marker.exists());
        assert!(provider_host.shutdown_completed());
        assert!(provider_host.shutdown_once().await);
        let startup = startup.await.unwrap();
        assert!(startup[0].1.is_err());
        let snapshot = manager
            .snapshot("dev.codepet.shutdown-race")
            .await
            .unwrap();
        assert_eq!(snapshot.state, PluginRuntimeState::Stopped);
        let stopped_views = provider_host.runtime_views().await;
        assert_eq!(stopped_views[0].status, AgentRuntimeStatus::Unavailable);
        assert_eq!(stopped_views[0].diagnostic.as_ref().unwrap().code, "provider-unavailable");
        assert!(snapshot
            .process_exit
            .as_ref()
            .is_some_and(|exit| !exit.success));
        let restart = manager
            .start_plugin("dev.codepet.shutdown-race")
            .await
            .unwrap_err();
        assert_eq!(restart.code, "provider_manager_shutting_down");
        #[cfg(unix)]
        assert!(!pid_is_alive(&pid_marker));
    }

    async fn wait_for_file(path: &Path) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !path.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    fn cargo_executable() -> PathBuf {
        let configured = std::env::var_os("CARGO")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("cargo"));
        if configured.is_file() {
            return configured;
        }
        std::env::var_os("PATH")
            .into_iter()
            .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
            .map(|directory| directory.join(&configured))
            .find(|candidate| candidate.is_file())
            .expect("cargo executable must be available for the real Provider fixture")
    }

    fn fake_provider_executable(fixture_manifest: &Path) -> PathBuf {
        let target_directory = fixture_manifest.parent().unwrap().join("target");
        let status = Command::new(cargo_executable())
            .arg("build")
            .arg("--quiet")
            .arg("--manifest-path")
            .arg(fixture_manifest)
            .arg("--target-dir")
            .arg(&target_directory)
            .arg("-p")
            .arg("codepet-host")
            .arg("--bin")
            .arg("codepet-host-fake-provider")
            .status()
            .unwrap();
        assert!(status.success(), "real Provider fixture must compile");
        let executable = target_directory
            .join("debug")
            .join(format!(
                "codepet-host-fake-provider{}",
                std::env::consts::EXE_SUFFIX
            ));
        assert!(executable.is_file());
        executable
    }

    #[cfg(unix)]
    fn pid_is_alive(path: &Path) -> bool {
        extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }

        let pid = std::fs::read_to_string(path)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();
        unsafe { kill(pid, 0) == 0 }
    }
}
