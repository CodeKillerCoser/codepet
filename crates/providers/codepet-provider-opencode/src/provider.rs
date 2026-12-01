mod events;
mod requests;

use codepet_provider_data::conversation_atoms::{self, ConversationAtoms};
use codepet_provider_sdk::local_runtime;
use crate::client::{OpenCodeClient, OpenCodeServerSession};
use crate::mapper::{protocol_error, OpenCodeProtocolMapper};
use crate::protocol::{
    OpenCodeDelivery, OpenCodeDeltaEventData, OpenCodeEvent,
    OpenCodeLocationRef, OpenCodePermissionAskedEventData, OpenCodePermissionRepliedEventData,
    OpenCodePermissionReply, OpenCodePrompt, OpenCodePromptAdmittedEventData,
    OpenCodeModel, OpenCodeModelRef, OpenCodePromptRequest, OpenCodeServerError, OpenCodeSession, OpenCodeSessionCreate,
    OpenCodeStepEndedEventData, OpenCodeStepFailedEventData, OpenCodeStepStartedEventData,
    OPENCODE_INSTANCE_KIND, OPENCODE_PERMISSION_LEVEL, OPENCODE_PLUGIN_ID,
};
use codepet_provider_sdk::{
    Conversation,
    ApprovalDecision, ApprovalResolveRequest, ApprovalResolveResponse,
    ConversationAcquireInteractionRequest, ConversationAcquireInteractionResponse,
    ConversationContentKind, ConversationCreateRequest, ConversationCreateResponse,
    ConversationGetRequest, ConversationGetResponse, ConversationListRequest,
    ConversationListResponse, ConversationUpsertedEvent,
    InstanceCapabilitiesRequest, InstanceCapabilitiesResponse, InstanceCreateRequest,
    InstanceCreateResponse, InstanceDestroyRequest, InstanceDestroyResponse,
    InstanceStartRequest, InstanceStartResponse, InstanceStatus, InstanceStatusChangedEvent,
    GroupedModelCatalogKind, GroupedModelSelection, HarnessDescriptor, InstanceStopRequest,
    InstanceStopResponse, ModelCatalog, ModelSelection, PageInfo, ProtocolError, ProtocolEvent,
    ProtocolFuture, Provider, Approval, ProviderAuthentication,
    ProviderAuthenticationStatus, ProviderCapabilities,
    ProviderDescribeRequest, ProviderDescribeResponse, ProviderInitializeRequest,
    ProviderInitializeResponse, ProviderInstance, ProviderInstanceRoute, ProviderResourceId,
    ProviderPluginDescriptor, ProviderShutdownRequest, ProviderShutdownResponse,
    TurnTask, ProviderUsage, ProviderUsageDetail, RuntimeCandidate, RuntimeGetInstalledRequest,
    RuntimeGetInstalledResponse, RuntimeInstallation, RuntimeSelectRequest, RuntimeSelectResponse,
    TurnInterruptRequest, TurnInterruptResponse, TurnSelection,
    TurnStartRequest, TurnStartResponse, TurnStatus, TurnSteerRequest, TurnSteerResponse,
    ProtocolVersionOffer, PROTOCOL_VERSION,
};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
#[serde(deny_unknown_fields)]
struct OpenCodeInstanceSettings {
    server_executable: PathBuf,
    #[serde(default)]
    server_version: String,
    server_args: Vec<String>,
    #[serde(default)]
    workspace_root: Option<PathBuf>,
    #[serde(default)]
    data_directory: Option<PathBuf>,
}

use codepet_provider_sdk::ProviderEventSink;

const DEFAULT_CONVERSATION_GET_MESSAGE_LIMIT: u64 = 40;
const MAX_CONVERSATION_GET_MESSAGE_LIMIT: u64 = 100;

#[derive(Deserialize)]
struct NativePrompted {
    #[serde(rename = "sessionID")]
    session_id: String,
    #[serde(rename = "messageID")]
    message_id: String,
    prompt: OpenCodePrompt,
}

#[derive(Deserialize)]
struct NativeInboxRef {
    #[serde(rename = "sessionID")]
    session_id: String,
    #[serde(rename = "inboxID")]
    inbox_id: String,
}

#[derive(Deserialize)]
struct NativeInboxEnqueued {
    #[serde(rename = "sessionID")]
    session_id: String,
    #[serde(rename = "inboxID")]
    inbox_id: String,
    item: NativeInboxItem,
}

#[derive(Deserialize)]
struct NativeInboxItem {
    #[serde(rename = "type")]
    kind: String,
    payload: Value,
}

#[derive(Clone)]
struct PendingApproval {
    session_generation: String,
    session_id: String,
    request_id: String,
    approval: Approval,
}

#[derive(Default)]
struct TurnInterrupts {
    pending: std::sync::atomic::AtomicUsize,
    completed: std::sync::OnceLock<TurnTask>,
}

struct PendingInterrupt(Arc<TurnInterrupts>);

impl PendingInterrupt {
    fn new(state: &Arc<TurnInterrupts>) -> Self {
        state.pending.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(state))
    }
}

impl Drop for PendingInterrupt {
    fn drop(&mut self) {
        self.0.pending.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct ActiveTurnState {
    epoch: u64,
    turn: TurnTask,
    interrupted: Arc<TurnInterrupts>,
    prompt_message_id: String,
    assistant_message_id: Option<String>,
    wait_started: bool,
    wait_confirmed: bool,
    latest_step_ended_at: Option<u64>,
}

// Model catalogs are snapshots: nonempty does not imply plugins have settled.
// Updates arrive through the native event stream and are read by the same worker.
async fn discover_catalog(
    settings: &OpenCodeInstanceSettings,
    session: Option<&OpenCodeServerSession>,
) -> Option<ProviderCapabilities> {
    let client = session?.client();
    let settle_until = Instant::now() + Duration::from_secs(3);
    let (agents, mut models, providers) = loop {
        let client = client.clone();
        let discovered = tokio::task::spawn_blocking(move || {
            std::thread::scope(|scope| {
                let models = scope.spawn(|| client.list_models());
                let agents = scope.spawn(|| client.list_agents());
                let providers = scope.spawn(|| client.list_providers());
                Some((agents.join().ok()?.ok()?, models.join().ok()?.ok()?, providers.join().ok()?.ok()?))
            })
        }).await.ok().flatten()?;
        if (!discovered.0.is_empty() && !discovered.1.is_empty() && !discovered.2.is_empty())
            || Instant::now() >= settle_until { break discovered; }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    if models.is_empty() {
        let cwd = settings.workspace_root.clone().or_else(default_server_working_directory);
        models = discover_cli_models(&settings.server_executable, cwd.as_deref(),
            settings.data_directory.as_deref(), Some(&client)).await.ok()?;
    }
    OpenCodeProtocolMapper::capabilities(&agents, &models, &providers).ok()
}

struct InstanceMutable {
    atomic_task: Option<tokio::task::JoinHandle<()>>,
    atomic_facts_ready: bool,
    atomic_readiness_pending: bool,
    atomic_facts_epoch: u64,
    status: InstanceStatus,
    session: Option<OpenCodeServerSession>,
    session_generation: Option<String>,
    generation_counter: u64,
    next_turn_epoch: u64,
    sessions: HashMap<String, OpenCodeSession>,
    active_turns: HashMap<String, ActiveTurnState>,
    pending_approvals: HashMap<String, PendingApproval>,
    pending_native_inputs: HashMap<(String, String), String>,
    metadata_epoch: u64,
    metadata_task: Option<tokio::task::JoinHandle<()>>,
    catalog_refresh: Option<tokio::sync::watch::Sender<()>>,
    version: Option<String>,
    authentication: Option<ProviderAuthentication>,
    usage: Option<ProviderUsage>,
}

impl Drop for InstanceMutable {
    fn drop(&mut self) { if let Some(task) = self.metadata_task.take() { task.abort(); } if let Some(task) = self.atomic_task.take() { task.abort(); } }
}

struct OpenCodeInstanceRuntime {
    atoms: ConversationAtoms,
    route: ProviderInstanceRoute,
    instance_kind: String,
    display_name: String,
    settings: OpenCodeInstanceSettings,
    capabilities: Mutex<ProviderCapabilities>,
    boot_id: String,
    mutable: Mutex<InstanceMutable>,
    mapper: OpenCodeProtocolMapper,
    events: Arc<dyn ProviderEventSink>,
}

impl OpenCodeInstanceRuntime {
    fn new(
        request: InstanceCreateRequest,
        settings: OpenCodeInstanceSettings,
        boot_id: String,
        events: Arc<dyn ProviderEventSink>,
    ) -> Self {
        let atoms = ConversationAtoms::default();
        let events = atoms.event_sink(request.route.clone(), events);
        Self {
            atoms,
            route: request.route.clone(),
            instance_kind: request.instance_kind,
            display_name: request.display_name,
            settings: settings.clone(),
            capabilities: Mutex::new(OpenCodeProtocolMapper::base_capabilities()),
            boot_id,
            mutable: Mutex::new(InstanceMutable {
                atomic_task: None, atomic_facts_ready: false, atomic_readiness_pending: false, atomic_facts_epoch: 0,
                status: InstanceStatus::Created,
                session: None,
                session_generation: None,
                generation_counter: 0,
                next_turn_epoch: 0,
                sessions: HashMap::new(),
                active_turns: HashMap::new(),
                pending_approvals: HashMap::new(),
                pending_native_inputs: HashMap::new(),
                metadata_epoch: 0,
                metadata_task: None,
                catalog_refresh: None,
                version: (!settings.server_version.is_empty()).then(|| settings.server_version.clone()),
                authentication: None,
                usage: None,
            }),
            mapper: OpenCodeProtocolMapper::new(request.route),
            events,
        }
    }

    fn snapshot(&self) -> ProviderInstance {
        let mutable = lock(&self.mutable);
        self.snapshot_locked(&mutable)
    }

    fn snapshot_locked(&self, mutable: &InstanceMutable) -> ProviderInstance {
        self.mapper.instance(
            OPENCODE_PLUGIN_ID.to_string(),
            self.instance_kind.clone(),
            self.display_name.clone(),
            HarnessDescriptor {
                id: self.instance_kind.clone(),
                display_name: "OpenCode".to_string(),
                version: mutable.version.clone(),
                executable_path: Some(
                    self.settings
                        .server_executable
                        .to_string_lossy()
                        .into_owned(),
                ),
            },
            mutable.status.clone(),
            conversation_atoms::observed_capabilities(lock(&self.capabilities).clone(), mutable.atomic_facts_ready, mutable.atomic_facts_epoch),
            mutable.authentication.clone(),
            mutable.usage.clone(),
        )
    }

    fn cancel_metadata(mutable: &mut InstanceMutable) {
        mutable.metadata_epoch = mutable.metadata_epoch.saturating_add(1);
        mutable.catalog_refresh = None;
        if let Some(task) = mutable.metadata_task.take() {
            task.abort();
        }
    }

    fn refresh_metadata(self: &Arc<Self>, force: bool) {
        let mut mutable = lock(&self.mutable);
        if !matches!(mutable.status.clone(), InstanceStatus::Starting | InstanceStatus::Ready) {
            return;
        }
        if (!force || mutable.status == InstanceStatus::Starting) && mutable.metadata_task.is_some() {
            return;
        }
        Self::cancel_metadata(&mut mutable);
        let epoch = mutable.metadata_epoch;
        let (catalog_refresh, mut catalog_changes) = tokio::sync::watch::channel(());
        mutable.catalog_refresh = Some(catalog_refresh);
        let owner = Arc::downgrade(self);
        let settings = self.settings.clone();
        let session = mutable.session.clone();
        mutable.metadata_task = Some(tokio::spawn(async move {
            let probe_client = session.as_ref().map(|session| session.client());
            let cwd = settings
                .workspace_root
                .clone()
                .or_else(default_server_working_directory);
            let probe = |args| {
                crate::background_probe::run(
                    &settings.server_executable,
                    args,
                    cwd.as_deref(),
                    settings.data_directory.as_deref(),
                    Duration::from_secs(30),
                    probe_client.as_ref(),
                )
            };
            let auth = async {
                let result = probe(&["auth", "list"]).await.ok();
                authentication_from_output(result.as_deref())
            };
            let usage = async {
                let result = probe(&["stats", "--days", "30"]).await.ok();
                usage_from_output(result.as_deref())
            };
            let catalog = discover_catalog(&settings, session.as_ref());
            let version = async {
                let output = probe(&["--version"]).await.ok()?;
                output.split_whitespace().find(|part| part.trim_start_matches('v').chars()
                    .next().is_some_and(|c| c.is_ascii_digit()))
                    .map(|version| version.trim_start_matches('v').to_string())
            };
            let (authentication, usage, capabilities, version) = tokio::join!(auth, usage, catalog, version);
            let mut retry = capabilities.is_none();
            if let Some(owner) = owner.upgrade() {
                owner.apply_metadata(epoch, Some(authentication), Some(usage), capabilities, version);
            }
            // Keep one refresh worker for this metadata generation. Notifications
            // received during discovery remain pending; a burst needs only one read.
            let mut retries = 0;
            loop {
                if retry {
                    tokio::select! {
                        changed = catalog_changes.changed() => {
                            if changed.is_err() { return; }
                            retries = 0;
                        }
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    }
                } else if catalog_changes.changed().await.is_err() {
                    return;
                } else {
                    retries = 0;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
                catalog_changes.borrow_and_update();
                let capabilities = discover_catalog(&settings, session.as_ref()).await;
                retry = capabilities.is_none() && retries < 3;
                retries += 1;
                if let Some(capabilities) = capabilities {
                    let Some(owner) = owner.upgrade() else { return; };
                    owner.apply_catalog(epoch, capabilities);
                }
            }
        }));
    }

    fn apply_metadata(
        &self,
        epoch: u64,
        authentication: Option<ProviderAuthentication>,
        usage: Option<ProviderUsage>,
        capabilities: Option<ProviderCapabilities>,
        version: Option<String>,
    ) {
        let mut mutable = lock(&self.mutable);
        if mutable.metadata_epoch != epoch || !matches!(mutable.status.clone(), InstanceStatus::Starting | InstanceStatus::Ready) {
            return;
        }
        if let Some(authentication) = authentication {
            mutable.authentication = Some(authentication);
        }
        if let Some(usage) = usage {
            mutable.usage = Some(usage);
        }
        if let Some(capabilities) = capabilities { self.replace_catalog(capabilities); }
        if let Some(version) = version { mutable.version = Some(version); }
        let previous = mutable.status.clone();
        mutable.status = InstanceStatus::Ready;
        // Serialize publication with stop/refresh so an old scan cannot overwrite a new generation.
        let _ = self
            .events
            .publish(ProtocolEvent::EventInstanceStatusChanged {
                jsonrpc: "2.0".into(),
                params: InstanceStatusChangedEvent {
                    instance: self.snapshot_locked(&mutable),
                    previous_status: Some(previous),
                },
            });
    }

    // Caller holds mutable so publication cannot race stop or a new scan.
    fn replace_catalog(&self, mut capabilities: ProviderCapabilities) -> bool {
        let mut previous = lock(&self.capabilities);
        capabilities.revision = previous.revision.clone();
        if *previous == capabilities { return false; }
        capabilities.revision = format!("opencode-catalog-{}", Uuid::new_v4());
        *previous = capabilities;
        true
    }

    fn apply_catalog(&self, epoch: u64, capabilities: ProviderCapabilities) {
        let mutable = lock(&self.mutable);
        if mutable.metadata_epoch != epoch || mutable.status.clone() != InstanceStatus::Ready {
            return;
        }
        if self.replace_catalog(capabilities) {
            let _ = self.events.publish(ProtocolEvent::EventInstanceStatusChanged {
                jsonrpc: "2.0".into(),
                params: InstanceStatusChangedEvent {
                    instance: self.snapshot_locked(&mutable),
                    previous_status: Some(mutable.status.clone()),
                },
            });
        }
    }

    fn starting_is_current(&self, attempt: u64) -> bool {
        let mutable = lock(&self.mutable);
        mutable.status == InstanceStatus::Starting && mutable.generation_counter == attempt
    }

    fn set_start_status(
        &self,
        attempt: u64,
        status: InstanceStatus,
    ) -> Result<ProviderInstance, ProtocolError> {
        let mut mutable = lock(&self.mutable);
        if mutable.status.clone() != InstanceStatus::Starting || mutable.generation_counter != attempt {
            return Err(protocol_error(
                "provider_start_cancelled",
                "Server startup cancelled".into(),
                true,
            ));
        }
        if !matches!(status, InstanceStatus::Ready) {
            Self::cancel_metadata(&mut mutable);
        }
        mutable.status = status;
        let instance = self.snapshot_locked(&mutable);
        self.events
            .publish(ProtocolEvent::EventInstanceStatusChanged {
                jsonrpc: "2.0".into(),
                params: InstanceStatusChangedEvent {
                    instance: instance.clone(),
                    previous_status: Some(InstanceStatus::Starting),
                },
            })?;
        Ok(instance)
    }

    fn status(&self) -> InstanceStatus { lock(&self.mutable).status.clone() }

    fn set_status(&self, status: InstanceStatus) -> Result<ProviderInstance, ProtocolError> {
        let mut mutable = lock(&self.mutable);
        let previous = mutable.status.clone();
        if !matches!(status, InstanceStatus::Ready) {
            Self::cancel_metadata(&mut mutable);
        }
        mutable.status = status.clone();
        let instance = self.snapshot_locked(&mutable);
        if previous != status {
            self.events
                .publish(ProtocolEvent::EventInstanceStatusChanged {
                    jsonrpc: "2.0".into(),
                    params: InstanceStatusChangedEvent {
                        instance: instance.clone(),
                        previous_status: Some(previous),
                    },
                })?;
        }
        Ok(instance)
    }

    fn ready_session(&self) -> Result<OpenCodeServerSession, ProtocolError> {
        let mutable = lock(&self.mutable);
        if mutable.status.clone() != InstanceStatus::Ready {
            return Err(protocol_error(
                "provider_unavailable",
                format!(
                    "OpenCode Provider instance {} is not ready",
                    self.route.provider_instance_id
                ),
                true,
            ));
        }
        mutable.session.clone().ok_or_else(|| {
            protocol_error(
                "provider_unavailable",
                "OpenCode Server session is unavailable".to_string(),
                true,
            )
        })
    }

    fn start_event_forwarder(
        self: &Arc<Self>,
        generation: String,
        incoming: Receiver<Result<OpenCodeEvent, OpenCodeServerError>>,
    ) {
        let runtime = Arc::downgrade(self);
        thread::spawn(move || {
            loop {
                let message = match incoming.recv() {
                    Ok(message) => message,
                    Err(_) => {
                        let Some(runtime) = runtime.upgrade() else {
                            return;
                        };
                        let current = {
                            let mutable = lock(&runtime.mutable);
                            mutable.session_generation.as_deref() == Some(generation.as_str())
                                && matches!(
                                    mutable.status.clone(),
                                    InstanceStatus::Ready | InstanceStatus::Starting
                                )
                        };
                        if current {
                            runtime.fail_from_event_forwarder(
                                &generation,
                                protocol_error(
                                    "opencode_event_stream_closed",
                                    "OpenCode event stream closed unexpectedly".to_string(),
                                    true,
                                ),
                            );
                        }
                        return;
                    }
                };
                let Some(runtime) = runtime.upgrade() else {
                    return;
                };
                let current = {
                    let mutable = lock(&runtime.mutable);
                    mutable.session_generation.as_deref() == Some(generation.as_str())
                        && matches!(
                            mutable.status.clone(),
                            InstanceStatus::Ready | InstanceStatus::Starting
                        )
                };
                if !current {
                    return;
                }
                match message {
                    Ok(event) => match runtime.map_event(&generation, event) {
                        Ok(events) => {
                            for event in events {
                                if let Err(error) = runtime.events.publish(event) {
                                    runtime.fail_from_event_forwarder(&generation, error);
                                    return;
                                }
                            }
                        }
                        Err(error) => {
                            runtime.fail_from_event_forwarder(&generation, error);
                            return;
                        }
                    },
                    Err(error) => {
                        runtime.fail_from_event_forwarder(
                            &generation,
                            OpenCodeProtocolMapper::error(error),
                        );
                        return;
                    }
                }
            }
        });
    }

    fn fail_from_event_forwarder(&self, generation: &str, error: ProtocolError) {
        eprintln!("OpenCode Provider event forwarding failed: {}", error.message);
        let now = now_ms();
        let (previous_status, session, turns, approvals) = {
            let mut mutable = lock(&self.mutable);
            if mutable.session_generation.as_deref() != Some(generation)
                || !matches!(
                    mutable.status.clone(),
                    InstanceStatus::Ready | InstanceStatus::Starting
                )
            {
                return;
            }
            let previous_status = mutable.status.clone();
            Self::cancel_metadata(&mut mutable);
            mutable.status = InstanceStatus::Error;
            mutable.session_generation = None;
            let session = mutable.session.take();
            let turns = mutable
                .active_turns
                .drain()
                .map(|(_, active)| {
                    let mut turn = active.turn;
                    turn.status = TurnStatus::Failed;
                    turn.display_summary = Some(error.message.clone());
                    turn.error = Some(error.clone());
                    turn.updated_at = Some(now);
                    turn.completed_at = Some(now);
                    turn
                })
                .collect::<Vec<_>>();
            let approvals = mutable
                .pending_approvals
                .drain()
                .map(|(_, pending)| pending.approval)
                .collect::<Vec<_>>();
            (previous_status, session, turns, approvals)
        };
        if let Some(session) = session {
            let _ = session.shutdown();
        }
        for turn in turns {
            let _ = self.events.publish(self.mapper.turn_event(turn));
        }
        for approval in approvals {
            let (_, event) = self.mapper.expire_approval(approval, Some(now));
            let _ = self.events.publish(event);
        }
        let _ = self.events.publish(ProtocolEvent::EventInstanceStatusChanged {
            jsonrpc: "2.0".to_string(),
            params: InstanceStatusChangedEvent {
                instance: self.snapshot(),
                previous_status: Some(previous_status),
            },
        });
    }
}

struct ProviderState {
    host_device_id: Option<String>,
    initialized_client_id: Option<String>,
    instances: HashMap<String, Arc<OpenCodeInstanceRuntime>>,
}

pub struct OpenCodeProvider {
    data: Arc<codepet_provider_data::ProviderData>,
    observation: codepet_observation::Observation,
    scanner: local_runtime::RuntimeScanner,
    state: Mutex<ProviderState>,
    events: Arc<dyn ProviderEventSink>,
    boot_id: String,
    shutdown: AtomicBool,
}

impl OpenCodeProvider {
    pub fn new(events: Arc<dyn ProviderEventSink>) -> Self {
        let data=Arc::new(codepet_provider_data::ProviderData::default());
        let usage=Arc::new(codepet_provider_data::UsageSink{data:data.clone(),downstream:events,provider:"opencode"});
        let events:Arc<dyn ProviderEventSink>=usage.clone();
        Self {
            data,
            scanner: local_runtime::RuntimeScanner::new(events.clone()),
            observation: codepet_observation::Observation::new(codepet_observation::Definition {
                windows_command_override: false,
                name: "opencode", config: codepet_observation::config_home("XDG_CONFIG_HOME", codepet_observation::home().join(".config")).join("opencode/opencode.json"), events: &["session.created", "session.updated", "session.deleted", "session.status", "session.idle", "session.error", "permission.asked", "permission.replied", "question.asked", "question.replied", "question.rejected", "message.updated"], plugin: Some(include_str!("observation-plugin.ts")),
            }, events.clone()).with_observer(Arc::new(move |event:&codepet_observation::HookEvent|{usage.collect_hook(&event.event_id,event.received_at,&serde_json::Value::Object(event.payload.clone()));Ok(())})),
            state: Mutex::new(ProviderState {
                host_device_id: None,
                initialized_client_id: None,
                instances: HashMap::new(),
            }),
            events,
            boot_id: Uuid::new_v4().to_string(),
            shutdown: AtomicBool::new(false),
        }
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    fn descriptor() -> ProviderPluginDescriptor {
        ProviderPluginDescriptor {
            features: Some(vec![codepet_provider_sdk::ProviderFeature::Agent, codepet_provider_sdk::ProviderFeature::Observation, codepet_provider_sdk::ProviderFeature::RuntimeInventory]),
            plugin_id: OPENCODE_PLUGIN_ID.to_string(),
            display_name: "OpenCode".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            default_workspace_root: codepet_paths::remote_workspace_for_user("opencode"),
            protocol: ProtocolVersionOffer {
                min_version: codepet_provider_sdk::MIN_PROTOCOL_VERSION,
                version: PROTOCOL_VERSION,
            },
            instance_kinds: vec![OPENCODE_INSTANCE_KIND.to_string()],
        }
    }

    fn instance(
        &self,
        route: &ProviderInstanceRoute,
    ) -> Result<Arc<OpenCodeInstanceRuntime>, ProtocolError> {
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(protocol_error(
                "provider_shutdown",
                "OpenCode Provider is shut down".to_string(),
                false,
            ));
        }
        validate_route(route)?;
        let state = lock(&self.state);
        let expected_device = state.host_device_id.as_deref().ok_or_else(|| {
            protocol_error(
                "provider_not_initialized",
                "Provider must be initialized before using instances".to_string(),
                false,
            )
        })?;
        if route.device_id != expected_device {
            return Err(protocol_error(
                "wrong_device_route",
                "Provider route targets a different Host device".to_string(),
                false,
            ));
        }
        state
            .instances
            .get(&route.provider_instance_id)
            .cloned()
            .ok_or_else(|| {
                protocol_error(
                    "unknown_provider_instance",
                    format!(
                        "unknown OpenCode Provider instance: {}",
                        route.provider_instance_id
                    ),
                    false,
                )
            })
    }

    fn resource_instance(
        &self,
        resource: &ProviderResourceId,
    ) -> Result<Arc<OpenCodeInstanceRuntime>, ProtocolError> {
        validate_resource(resource)?;
        self.instance(&ProviderInstanceRoute {
            device_id: resource.device_id.clone(),
            provider_plugin_id: resource.provider_plugin_id.clone(),
            provider_instance_id: resource.provider_instance_id.clone(),
        })
    }
}

fn decode_settings(
    settings: codepet_provider_sdk::JsonObject,
) -> Result<OpenCodeInstanceSettings, ProtocolError> {
    let value = Value::Object(settings.into_iter().collect());
    let settings: OpenCodeInstanceSettings = serde_json::from_value(value).map_err(|error| {
        protocol_error(
            "invalid_instance_settings",
            format!("invalid OpenCode instance settings: {error}"),
            false,
        )
    })?;
    if !settings.server_executable.is_absolute() {
        return Err(protocol_error(
            "invalid_instance_settings",
            "serverExecutable must be an absolute path resolved by the Host".to_string(),
            false,
        ));
    }
    if settings.server_args != ["serve"] {
        return Err(protocol_error(
            "invalid_instance_settings",
            "serverArgs must be exactly [\"serve\"]".to_string(),
            false,
        ));
    }
    if settings
        .workspace_root
        .as_ref()
        .is_some_and(|path| !path.is_absolute())
    {
        return Err(protocol_error(
            "invalid_instance_settings",
            "workspaceRoot must be an absolute path when configured".to_string(),
            false,
        ));
    }
    if settings.data_directory.as_ref().is_some_and(|path| !path.is_absolute()) {
        return Err(protocol_error("invalid_instance_settings", "dataDirectory must be an absolute storage root".into(), false));
    }
    Ok(settings)
}

fn default_server_working_directory() -> Option<PathBuf> {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .find_map(std::env::var_os)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_dir())
}


fn ensure_opencode_workspace(workspace: PathBuf) -> Result<PathBuf, ProtocolError> {
    if !workspace.is_absolute() {
        return Err(protocol_error(
            "invalid_workspace_root",
            "OpenCode workspaceRoot must be an absolute path".to_string(),
            false,
        ));
    }
    std::fs::create_dir_all(&workspace).map_err(|error| {
        protocol_error(
            "workspace_create_failed",
            format!("failed to create OpenCode workspaceRoot: {error}"),
            false,
        )
    })?;
    Ok(workspace)
}

fn authentication_from_output(output: Option<&str>) -> ProviderAuthentication {
    let credential_count = output.and_then(parse_credential_count);
    let authentication = ProviderAuthentication {
        status: match credential_count {
            Some(0) => ProviderAuthenticationStatus::SignedOut,
            Some(_) => ProviderAuthenticationStatus::SignedIn,
            None => ProviderAuthenticationStatus::Unknown,
        },
        display_text: Some(match credential_count {
            Some(0) => "No stored credentials".to_string(),
            Some(1) => "1 credential provider".to_string(),
            Some(count) => format!("{count} credential providers"),
            None => "Authentication status unavailable".to_string(),
        }),
    };
    authentication
}

fn usage_from_output(stats: Option<&str>) -> ProviderUsage {
    let total_cost = stats.as_deref().and_then(|text| statistic_value(text, "Total Cost"));
    let input = stats.as_deref().and_then(|text| statistic_value(text, "Input"));
    let output = stats.as_deref().and_then(|text| statistic_value(text, "Output"));
    let mut data = codepet_provider_sdk::JsonObject::new();
    if let Some(value) = total_cost.as_ref() { data.insert("totalCost".to_string(), json!(value)); }
    if let Some(value) = input.as_ref() { data.insert("inputTokens".to_string(), json!(value)); }
    if let Some(value) = output.as_ref() { data.insert("outputTokens".to_string(), json!(value)); }
    let usage = ProviderUsage {
        display_text: total_cost.map(|cost| format!("Last 30 days · {cost}"))
            .unwrap_or_else(|| "Local usage statistics unavailable".to_string()),
        observed_at: Some(now_ms()),
        details: (!data.is_empty()).then_some(vec![ProviderUsageDetail {
            namespace: "opencode.local-stats".to_string(),
            schema_version: "1".to_string(),
            data,
        }]),
    };
    usage
}

fn parse_credential_count(text: &str) -> Option<u64> {
    text.lines().find(|line| line.contains("credential"))
        .and_then(|line| line.split(|character: char| !character.is_ascii_digit()).find(|part| !part.is_empty()))
        .and_then(|value| value.parse().ok())
}

fn statistic_value(text: &str, label: &str) -> Option<String> {
    text.lines().find(|line| line.contains(label)).and_then(|line| {
        let index = line.find(label)? + label.len();
        let value = line[index..].trim().trim_end_matches('│').trim();
        (!value.is_empty()).then(|| value.to_string())
    })
}

fn discover_path_candidates(command: &str) -> Vec<RuntimeCandidate> {
    let mut candidates = local_runtime::discover(command, "opencode-ai");
    if let Some(path) = std::env::var_os("CODE_PET_OPENCODE_BIN").filter(|value| !value.is_empty()) {
        candidates.insert(0, local_runtime::candidate(PathBuf::from(path), codepet_provider_sdk::RuntimeCandidateSource::Environment));
    }
    if let Some(home) = local_runtime::home_dir() {
        for directory in [home.join(".local").join("bin"), home.join(".opencode").join("bin")] {
            candidates.extend(local_runtime::candidates_in(&directory, command, "opencode-ai").into_iter().map(|path| local_runtime::candidate(path, codepet_provider_sdk::RuntimeCandidateSource::CurrentPath)));
        }
    }
    candidates
}

fn inspect_runtime_candidate(candidate: RuntimeCandidate, timeout: Duration, control: local_runtime::RuntimeProbeControl) -> Result<RuntimeInstallation, ProtocolError> {
    let canonical = local_runtime::resolve_executable(Path::new(&candidate.executable_path), "opencode", "opencode-ai")
        .map_err(|error| protocol_error("invalid_runtime_selection", error, false))?;
    let version = bounded_opencode_version(&canonical, timeout, control)?;
    Ok(RuntimeInstallation { minimum_version: None, incompatibility_reason: None, executable_path: canonical.to_string_lossy().into_owned(), version, source: candidate.source })
}

fn bounded_opencode_version(executable: &std::path::Path, timeout: Duration, control: local_runtime::RuntimeProbeControl) -> Result<String, ProtocolError> {
    let mut child = codepet_provider_sdk::local_runtime::command(executable).arg("--version")
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
        .map_err(|error| protocol_error("invalid_runtime_selection", format!("Run runtime executable {}: {error}", executable.display()), false))?;
    control.track(child.control()).map_err(|error| protocol_error("runtime_scan_cancelled", error.to_string(), true))?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = child.wait_with_output().map_err(|error| protocol_error(
                    "invalid_runtime_selection", format!("Read runtime version: {error}"), false))?;
                if !status.success() {
                    return Err(protocol_error("invalid_runtime_selection", format!("Runtime executable {} rejected --version: {status}; {}", executable.display(), String::from_utf8_lossy(&output.stderr).chars().take(1024).collect::<String>().trim()), false));
                }
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Ok(stdout.lines().chain(stderr.lines())
                    .find_map(|line| line.split_whitespace().find(|part| part.trim_start_matches('v').chars().next().is_some_and(|character| character.is_ascii_digit())))
                    .unwrap_or_default().trim_start_matches('v').to_string());
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(protocol_error("invalid_runtime_selection", "Runtime version probe timed out".to_string(), true));
            }
            Err(error) => return Err(protocol_error("invalid_runtime_selection", format!("Inspect runtime version probe: {error}"), false)),
        }
    }
}

async fn discover_cli_models(
    executable: &std::path::Path,
    working_directory: Option<&std::path::Path>,
    data_directory: Option<&std::path::Path>,
    client: Option<&OpenCodeClient>,
) -> Result<Vec<OpenCodeModel>, OpenCodeServerError> {
    let output = crate::background_probe::run(
        executable,
        &["models"],
        working_directory,
        data_directory,
        Duration::from_secs(30),
        client,
    )
    .await
    .map_err(|error| {
        if error.kind() == std::io::ErrorKind::TimedOut {
            OpenCodeServerError::Timeout(error.to_string())
        } else {
            OpenCodeServerError::Protocol(format!("probe models: {error}"))
        }
    })?;
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for line in output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        let Some((provider_id, model_id)) = line.split_once('/') else {
            continue;
        };
        if provider_id.is_empty()
            || model_id.is_empty()
            || !seen.insert((provider_id.to_string(), model_id.to_string()))
        {
            continue;
        }
        models.push(OpenCodeModel {
            id: model_id.to_string(),
            provider_id: provider_id.to_string(),
            name: model_id.to_string(),
            status: "active".to_string(),
            enabled: true,
            variants: Vec::new(),
        });
    }
    if models.is_empty() {
        return Err(OpenCodeServerError::Protocol(
            "`opencode models` returned no parseable provider/model entries".to_string(),
        ));
    }
    Ok(models)
}

fn validate_route(route: &ProviderInstanceRoute) -> Result<(), ProtocolError> {
    if route.device_id.trim().is_empty()
        || route.provider_plugin_id.trim().is_empty()
        || route.provider_instance_id.trim().is_empty()
    {
        return Err(protocol_error(
            "invalid_provider_route",
            "deviceId, providerPluginId, and providerInstanceId must not be empty".to_string(),
            false,
        ));
    }
    if route.provider_plugin_id != OPENCODE_PLUGIN_ID {
        return Err(protocol_error(
            "wrong_provider_plugin_route",
            format!(
                "OpenCode Provider cannot serve plugin {}",
                route.provider_plugin_id
            ),
            false,
        ));
    }
    Ok(())
}

fn validate_resource(resource: &ProviderResourceId) -> Result<(), ProtocolError> {
    validate_route(&ProviderInstanceRoute {
        device_id: resource.device_id.clone(),
        provider_plugin_id: resource.provider_plugin_id.clone(),
        provider_instance_id: resource.provider_instance_id.clone(),
    })?;
    if resource.native_resource_id.trim().is_empty() {
        return Err(protocol_error(
            "invalid_provider_resource",
            "nativeResourceId must not be empty".to_string(),
            false,
        ));
    }
    Ok(())
}

fn validate_same_resource_route(
    left: &ProviderResourceId,
    right: &ProviderResourceId,
) -> Result<(), ProtocolError> {
    validate_resource(left)?;
    validate_resource(right)?;
    if left.device_id != right.device_id
        || left.provider_plugin_id != right.provider_plugin_id
        || left.provider_instance_id != right.provider_instance_id
    {
        return Err(protocol_error(
            "mismatched_provider_route",
            "resources must target the same device, Provider plugin, and Provider instance"
                .to_string(),
            false,
        ));
    }
    Ok(())
}

fn validate_admission(
    admission: &crate::protocol::OpenCodePromptAdmission,
    session_id: &str,
    message_id: &str,
    delivery: &str,
) -> Result<(), ProtocolError> {
    if admission.session_id != session_id
        || admission.id != message_id
        || admission.delivery != delivery
    {
        return Err(protocol_error(
            "opencode_protocol_error",
            "OpenCode prompt admission does not match the submitted prompt".to_string(),
            false,
        ));
    }
    Ok(())
}

fn validate_opencode_session(session: &OpenCodeSession) -> Result<(), ProtocolError> {
    if session.id.trim().is_empty() {
        return Err(protocol_error(
            "opencode_protocol_error",
            "OpenCode session response contains an empty id".to_string(),
            false,
        ));
    }
    let workspace_root = session.workspace_root();
    if workspace_root.trim().is_empty() || !PathBuf::from(&workspace_root).is_absolute() {
        return Err(protocol_error(
            "opencode_protocol_error",
            "OpenCode session response contains a non-absolute workspace directory".to_string(),
            false,
        ));
    }
    Ok(())
}

fn conversation_get_limit(limit: Option<u64>) -> Result<u64, ProtocolError> {
    let limit = limit.unwrap_or(DEFAULT_CONVERSATION_GET_MESSAGE_LIMIT);
    if !(1..=MAX_CONVERSATION_GET_MESSAGE_LIMIT).contains(&limit) {
        return Err(protocol_error(
            "invalid_request",
            format!(
                "conversation.get limit must be between 1 and {MAX_CONVERSATION_GET_MESSAGE_LIMIT}"
            ),
            false,
        ));
    }
    Ok(limit)
}

fn validate_conversation_message_page(
    page: &crate::protocol::OpenCodeMessagePage,
    cursor: Option<&str>,
    limit: u64,
) -> Result<(), OpenCodeServerError> {
    if page.data.len() as u64 > limit {
        return Err(OpenCodeServerError::Protocol(format!(
            "OpenCode message history returned {} messages for limit {limit}",
            page.data.len()
        )));
    }
    if page.cursor.next.as_deref().is_some_and(|next| Some(next) == cursor) {
        return Err(OpenCodeServerError::Protocol(
            "OpenCode message history repeated a pagination cursor".to_string(),
        ));
    }
    for message in &page.data {
        if message.id.trim().is_empty() || message.kind.trim().is_empty() {
            return Err(OpenCodeServerError::Protocol(
                "OpenCode message history contains an empty id or type".to_string(),
            ));
        }
        if message.content.as_ref().is_some_and(|contents| {
            contents
                .iter()
                .any(|content| content.id.trim().is_empty() || content.kind.trim().is_empty())
        }) {
            return Err(OpenCodeServerError::Protocol(
                "OpenCode message history contains an empty content id or type".to_string(),
            ));
        }
    }
    Ok(())
}

fn decode_event<T: DeserializeOwned>(event: &OpenCodeEvent) -> Result<T, ProtocolError> {
    serde_json::from_value(event.data.clone()).map_err(|error| {
        event_shape_error(event, &format!("invalid event data: {error}"))
    })
}

fn event_shape_error(event: &OpenCodeEvent, message: &str) -> ProtocolError {
    protocol_error(
        "opencode_event_shape_invalid",
        format!("OpenCode event {} ({}) {message}", event.id, event.kind),
        false,
    )
}

fn has_pending_approval(
    approvals: &HashMap<String, PendingApproval>,
    session_id: &str,
) -> bool {
    approvals
        .values()
        .any(|approval| approval.session_id == session_id)
}

fn approval_resource_id(
    generation: &str,
    conversation_id: &str,
    request_id: &str,
) -> String {
    format!(
        "opencode-permission:{generation}:{:016x}:{:016x}",
        stable_hash(&[conversation_id]),
        stable_hash(&[request_id]),
    )
}

fn turn_resource_id(
    generation: &str,
    epoch: u64,
    conversation_id: &str,
    client_message_id: &str,
) -> String {
    format!(
        "opencode-turn:{generation}:{epoch}:{:016x}:{:016x}",
        stable_hash(&[conversation_id]),
        stable_hash(&[client_message_id]),
    )
}

fn message_id(
    kind: &str,
    generation: &str,
    epoch: u64,
    conversation_id: &str,
    client_message_id: &str,
) -> String {
    let epoch = epoch.to_string();
    format!(
        "msg_codepet_{:016x}",
        stable_hash(&[
            kind,
            generation,
            &epoch,
            conversation_id,
            client_message_id,
        ])
    )
}

fn stable_hash(parts: &[&str]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for part in parts {
        for byte in part.bytes().chain(std::iter::once(0)) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    hash
}

fn capability_unsupported(message: &str) -> ProtocolError {
    protocol_error("capability_unsupported", message.to_string(), false)
}

fn provider_task_error(error: tokio::task::JoinError) -> ProtocolError {
    protocol_error(
        "provider_task_failed",
        format!("OpenCode Provider task failed: {error}"),
        true,
    )
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn resolve_opencode_selection(
    capabilities: &ProviderCapabilities,
    requested: TurnSelection,
    current: &OpenCodeSession,
) -> Result<TurnSelection, ProtocolError> {
    let controls = capabilities.turn_send.as_ref().ok_or_else(|| protocol_error(
        "provider_capability_invalid",
        "OpenCode turn controls are unavailable".to_string(),
        false,
    ))?;
    let access_mode_id = resolve_control_choice(
        controls.access_mode.as_ref(),
        requested.access_mode_id,
        current.agent.clone(),
        "accessModeId",
    )?;
    let reasoning_effort_id = resolve_control_choice(
        controls.reasoning_effort.as_ref(),
        requested.reasoning_effort_id,
        current.model.as_ref().and_then(|model| model.variant.clone()),
        "reasoningEffortId",
    )?;
    let catalog = match controls.model_catalog.as_ref() {
        Some(ModelCatalog::Unrecognized(_)) => return Err(protocol_error("unsupported_model_catalog", "Unknown model catalog".into(), false)),
        Some(ModelCatalog::GroupedModelCatalog(catalog)) => catalog,
        Some(ModelCatalog::FlatModelCatalog(_)) => {
            return Err(protocol_error(
                "provider_capability_invalid",
                "OpenCode requires a grouped model catalog".to_string(),
                false,
            ));
        }
        None => {
            return Err(protocol_error(
                "provider_capability_invalid",
                "OpenCode model catalog is unavailable".to_string(),
                false,
            ));
        }
    };
    let requested_model = match requested.model {
                Some(ModelSelection::Unrecognized(_)) => return Err(protocol_error("unsupported_model_selection", "Unknown model selection".into(), false)),
        Some(ModelSelection::GroupedModelSelection(selection)) => Some(selection),
        Some(ModelSelection::FlatModelSelection(_)) => {
            return Err(protocol_error(
                "invalid_turn_selection",
                "OpenCode requires a grouped model selection".to_string(),
                false,
            ));
        }
        None => None,
    };
    let current_model = current.model.as_ref().map(|model| GroupedModelSelection {
        kind: GroupedModelCatalogKind::Grouped,
        provider_id: model.provider_id.clone(),
        model_id: model.id.clone(),
    });
    let model = requested_model
        .or_else(|| current_model.filter(|selection| grouped_model_enabled(catalog, selection)))
        .or_else(|| catalog.default_selection.clone())
        .ok_or_else(|| protocol_error(
            "provider_capability_invalid",
            "OpenCode model catalog has no default selection".to_string(),
            false,
        ))?;
    if !grouped_model_enabled(catalog, &model) {
        return Err(protocol_error(
            "invalid_turn_selection",
            format!("unknown or disabled OpenCode model: {}/{}", model.provider_id, model.model_id),
            false,
        ));
    }
    Ok(TurnSelection {
        access_mode_id,
        reasoning_effort_id,
        model: Some(ModelSelection::GroupedModelSelection(model)),
    })
}

fn resolve_create_selection(
    capabilities: &ProviderCapabilities,
    permission_level: &str,
    model: Option<String>,
    reasoning_effort: Option<String>,
) -> Result<(Option<String>, Option<OpenCodeModelRef>), ProtocolError> {
    let controls = capabilities.conversation_create.as_ref().and_then(|create| create.selection.as_ref())
        .ok_or_else(|| capability_unsupported("OpenCode conversation creation controls are unavailable"))?;
    let agent = if permission_level == OPENCODE_PERMISSION_LEVEL {
        None // Preserve the native default for older callers.
    } else {
        resolve_control_choice(controls.access_mode.as_ref(), Some(permission_level.to_string()), None, "accessModeId")?
    };
    if model.is_none() && reasoning_effort.is_none() { return Ok((agent, None)); }
    let variant = resolve_control_choice(controls.reasoning_effort.as_ref(), reasoning_effort, None, "reasoningEffortId")?;
    let Some(ModelCatalog::FlatModelCatalog(catalog)) = controls.model_catalog.as_ref() else {
        return Err(capability_unsupported("OpenCode conversation creation model catalog is unavailable"));
    };
    let model = model.or_else(|| catalog.default_selection.as_ref().map(|selection| selection.model_id.clone()))
        .ok_or_else(|| capability_unsupported("OpenCode model catalog has no default selection"))?;
    if !catalog.models.iter().any(|option| option.id == model && option.enabled != Some(false)) {
        return Err(protocol_error("invalid_turn_selection", format!("unknown or disabled OpenCode model: {model}"), false));
    }
    let (provider_id, id) = model.split_once('/').ok_or_else(|| protocol_error(
        "provider_capability_invalid", "OpenCode create model must include its provider".into(), false,
    ))?;
    Ok((agent, Some(OpenCodeModelRef { id:id.into(), provider_id:provider_id.into(), variant })))
}

fn resolve_control_choice(
    choices: Option<&codepet_provider_sdk::ChoiceSet>,
    requested: Option<String>,
    current: Option<String>,
    field: &str,
) -> Result<Option<String>, ProtocolError> {
    let choices = choices.ok_or_else(|| protocol_error(
        "provider_capability_invalid",
        format!("OpenCode {field} choices are unavailable"),
        false,
    ))?;
    let selected = requested
        .or_else(|| current.filter(|value| choices.options.iter().any(|option| option.id == *value)))
        .or_else(|| choices.default_id.clone());
    if let Some(selected) = selected.as_deref() {
        match choices.options.iter().find(|option| option.id == selected) {
            Some(option) if option.enabled != Some(false) => {}
            Some(option) => {
                return Err(protocol_error(
                    "invalid_turn_selection",
                    option.disabled_reason.clone().unwrap_or_else(|| format!("{field} is disabled: {selected}")),
                    false,
                ));
            }
            None => {
                return Err(protocol_error(
                    "invalid_turn_selection",
                    format!("unknown {field}: {selected}"),
                    false,
                ));
            }
        }
    }
    Ok(selected)
}

fn grouped_model_enabled(
    catalog: &codepet_provider_sdk::GroupedModelCatalog,
    selection: &GroupedModelSelection,
) -> bool {
    catalog.providers.iter().any(|provider| {
        provider.id == selection.provider_id
            && provider.models.iter().any(|model| {
                model.id == selection.model_id && model.enabled != Some(false)
            })
    })
}

fn selected_opencode_model(selection: &TurnSelection) -> Result<OpenCodeModelRef, ProtocolError> {
    let model = match selection.model.as_ref() {
        Some(ModelSelection::GroupedModelSelection(model)) => model,
        _ => {
            return Err(protocol_error(
                "invalid_turn_selection",
                "OpenCode model selection is missing".to_string(),
                false,
            ));
        }
    };
    Ok(OpenCodeModelRef {
        id: model.model_id.clone(),
        provider_id: model.provider_id.clone(),
        variant: selection.reasoning_effort_id.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::{
        approval_resource_id, decode_settings, ensure_opencode_workspace, message_id,
        turn_resource_id,
    };
    use serde_json::json;

    #[test]
    fn native_inbox_delivery_streams_user_items_but_not_admission_or_cancellation() {
        use super::*;
        let route = ProviderInstanceRoute { device_id: "device".into(),
            provider_plugin_id: OPENCODE_PLUGIN_ID.into(), provider_instance_id: "opencode".into() };
        let runtime = Arc::new(OpenCodeInstanceRuntime::new(InstanceCreateRequest {
            route, instance_kind: OPENCODE_INSTANCE_KIND.into(), display_name: "test".into(),
            settings: Default::default(),
        }, OpenCodeInstanceSettings { server_executable: "/unused".into(),
            server_version: "2.2.6".into(), server_args: vec![], workspace_root: None,
            data_directory: None }, "boot".into(), Arc::new(|_| Ok(()))));
        let turn = runtime.mapper.turn("session", "turn", TurnStatus::Running, Some(1), Some(1), None);
        lock(&runtime.mutable).active_turns.insert("session".into(), ActiveTurnState {
            epoch: 1, interrupted: Arc::default(), turn: turn.clone(), prompt_message_id: "first".into(),
            assistant_message_id: None, wait_started: false, wait_confirmed: false,
            latest_step_ended_at: None,
        });
        let event = |kind: &str, data| OpenCodeEvent { created: Some(2), id: "event".into(),
            kind: kind.into(), data, location: None };
        for id in ["first", "steering", "cancelled"] {
            let admitted = runtime.map_event("generation", event("session.inbox.enqueued", json!({
                "sessionID":"session", "inboxID":id,
                "item":{"type":"user", "delivery":"queue", "payload":{"text":id}}
            }))).unwrap();
            assert!(admitted.is_empty(), "enqueued is not delivered");
        }
        for id in ["first", "steering"] {
            let events = runtime.map_event("generation", event("session.inbox.delivered",
                json!({"sessionID":"session","inboxID":id}))).unwrap();
            let ProtocolEvent::EventConversationItemUpserted { params, .. } = &events[0] else { panic!() };
            let Some(codepet_provider_sdk::ConversationItem::MessageConversationItem(item)) = &params.item else { panic!() };
            assert_eq!(item.resource.native_resource_id, id);
            assert_eq!(item.turn, turn.resource);
            assert_eq!(item.role, codepet_provider_sdk::ConversationItemRole::User);
        }
        assert!(runtime.map_event("generation", event("session.inbox.cancelled",
            json!({"sessionID":"session","inboxID":"cancelled"}))).unwrap().is_empty());
        assert!(lock(&runtime.mutable).pending_native_inputs.is_empty());
        let events = runtime.map_event("generation", event("session.next.prompted",
            json!({"sessionID":"session", "messageID":"legacy", "timestamp":2,
                "delivery":"steer", "prompt":{"text":"legacy input"}}))).unwrap();
        let ProtocolEvent::EventConversationItemUpserted { params, .. } = &events[0] else { panic!() };
        let Some(codepet_provider_sdk::ConversationItem::MessageConversationItem(item)) = &params.item else { panic!() };
        assert_eq!(item.resource.native_resource_id, "legacy");
        assert_eq!(item.turn, turn.resource);
        lock(&runtime.mutable).active_turns.get_mut("session").unwrap().assistant_message_id = Some("assistant".into());
        let events = runtime.map_event("generation", event("session.next.step.failed", json!({
            "sessionID":"session", "assistantMessageID":"assistant", "timestamp":3,
            "error":{"message":"Readable failure", "status":429, "response":{"body":"raw"}}
        }))).unwrap();
        let ProtocolEvent::EventTurnUpserted { params, .. } = &events[0] else { panic!() };
        assert_eq!(params.turn.display_summary.as_deref(), Some("Readable failure"));


    }

    #[test]
    fn creates_a_missing_standalone_workspace() {
        let fixture = tempfile::tempdir().unwrap();
        let workspace = fixture.path().join("task-1");

        let prepared = ensure_opencode_workspace(workspace.clone()).unwrap();

        assert_eq!(prepared, workspace);
        assert!(workspace.is_dir());
    }

    #[test]
    fn settings_require_host_resolved_absolute_executable() {
        let missing = serde_json::from_value(json!({"serverArgs": ["serve"]})).unwrap();
        assert!(decode_settings(missing).is_err());

        let relative = serde_json::from_value(json!({
            "serverExecutable": "opencode",
            "serverVersion": "1.18.25",
            "serverArgs": ["serve"]
        }))
        .unwrap();
        assert!(decode_settings(relative).is_err());

        for version in ["1.18.24", "1.18.29", "v1.18.25", "development"] {
            let value = serde_json::from_value(json!({
                "serverExecutable": std::env::current_exe().unwrap(),
                "serverVersion": version,
                "serverArgs": ["serve"]
            })).unwrap();
            assert!(decode_settings(value).is_ok(), "version must not gate runtime: {version}");
        }
    }

    #[test]
    fn provider_resource_ids_are_stable_and_session_scoped() {
        assert_eq!(
            message_id("start", "1", 1, "ses_1", "request-1"),
            message_id("start", "1", 1, "ses_1", "request-1")
        );
        assert_ne!(
            turn_resource_id("1", 1, "ses_1", "same-client"),
            turn_resource_id("1", 1, "ses_2", "same-client")
        );
        assert_ne!(
            turn_resource_id("1", 1, "ses_1", "same-client"),
            turn_resource_id("2", 1, "ses_1", "same-client")
        );
        assert_ne!(
            turn_resource_id("1", 1, "ses_1", "same-client"),
            turn_resource_id("1", 2, "ses_1", "same-client")
        );
        assert_ne!(
            approval_resource_id("1", "ses_1", "per_1"),
            approval_resource_id("2", "ses_1", "per_1")
        );
        assert_ne!(
            approval_resource_id("1", "ses_1", "per_1"),
            approval_resource_id("1", "ses_2", "per_1")
        );
    }
}

#[cfg(test)]
mod storage_path_tests {
    use super::*;
    #[test]
    fn executable_and_data_directory_are_independent() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("custom data 中文");
        let executable = std::env::current_exe().unwrap();
        let settings = decode_settings(serde_json::from_value(json!({
            "serverExecutable": executable, "serverArgs": ["serve"],
            "dataDirectory": data,
        })).unwrap()).unwrap();
        assert_eq!(settings.data_directory.as_deref(), Some(data.as_path()));
        let invalid = decode_settings(serde_json::from_value(json!({
            "serverExecutable": executable, "serverArgs": ["serve"],
            "dataDirectory": "relative-storage",
        })).unwrap());
        assert!(invalid.is_err());
    }
}

impl OpenCodeInstanceRuntime {
    fn query_generation(&self) -> Result<String, ProtocolError> {
        self.ready_session()?;
        Ok(lock(&self.mutable).generation_counter.to_string())
    }
}

impl OpenCodeProvider {
    async fn complete_conversation_summaries(&self, route: &ProviderInstanceRoute) -> Result<Vec<Conversation>, ProtocolError> {
        self.instance(route)?.collect_atomic_summaries().await
    }
}

impl OpenCodeProvider {
    async fn complete_requested_summaries(&self, route: &ProviderInstanceRoute, ids: &[String], rows: &mut Vec<Conversation>) -> Result<(), ProtocolError> {
        let runtime = self.instance(route)?;
        for id in ids {
            if rows.iter().any(|row| &row.resource.native_resource_id == id) { continue; }
            let client = runtime.ready_session()?.client();
            let requested = id.clone();
            let session = match tokio::task::spawn_blocking(move || client.get_session(&requested)).await.map_err(provider_task_error)? {
                Ok(session) => session,
                Err(OpenCodeServerError::Http { status: 404, .. }) => continue,
                Err(error) => return Err(OpenCodeProtocolMapper::error(error)),
            };
            validate_opencode_session(&session)?;
            let mutable = lock(&runtime.mutable);
            rows.push(runtime.mapper.conversation(&session, false, mutable.active_turns.get(id).map(|run| run.turn.clone()), has_pending_approval(&mutable.pending_approvals, id)));
        }
        Ok(())
    }
}

impl OpenCodeInstanceRuntime {
    async fn collect_atomic_summaries(&self) -> Result<Vec<Conversation>, ProtocolError> {
        let client = self.ready_session()?.client();
        let mut sessions = HashMap::new();
        let mut cursor = None;
        let mut progress = codepet_provider_sdk::conversation_query::EnumerationProgress::default();
        loop {
            let page_client = client.clone();
            let page = tokio::task::spawn_blocking(move || page_client.list_sessions(cursor.as_deref(), Some(100)))
                .await.map_err(provider_task_error)?.map_err(OpenCodeProtocolMapper::error)?;
            for session in page.data { validate_opencode_session(&session)?; sessions.insert(session.id.clone(), session); }
            cursor = progress.advance(page.cursor.next)?;
            if cursor.is_none() { break; }
            tokio::task::yield_now().await;
        }
        let active_client = client.clone();
        let active = tokio::task::spawn_blocking(move || active_client.active_sessions()).await.map_err(provider_task_error)?.map_err(OpenCodeProtocolMapper::error)?;
        for id in active.keys() {
            if id.trim().is_empty() { return Err(protocol_error("opencode_protocol_error", "active session has an empty ID".into(), false)); }
            if sessions.contains_key(id) { continue; }
            let client = client.clone(); let id = id.clone();
            let session = tokio::task::spawn_blocking(move || client.get_session(&id)).await.map_err(provider_task_error)?.map_err(OpenCodeProtocolMapper::error)?;
            validate_opencode_session(&session)?;
            sessions.insert(session.id.clone(), session);
        }
        // Atomic collection is read-only. Ordinary native list/event paths own
        // the runtime cache; a cancelled old scan cannot mutate a new generation.
        let mutable = lock(&self.mutable);
        for id in mutable.active_turns.keys() {
            if let Some(session) = mutable.sessions.get(id) { sessions.entry(id.clone()).or_insert_with(|| session.clone()); }
        }
        let mut rows = sessions.values().map(|session| self.mapper.conversation(session, active.contains_key(&session.id),
            mutable.active_turns.get(&session.id).map(|run| run.turn.clone()), has_pending_approval(&mutable.pending_approvals, &session.id))).collect::<Vec<_>>();
        conversation_atoms::sort_summaries(&mut rows);
        Ok(rows)
    }

    fn start_atomic_poll(self: &Arc<Self>, generation: String) {
        let owner = Arc::downgrade(self);
        let task = tokio::spawn(async move {
            let mut previous = HashMap::<String, Conversation>::new();
            loop {
                let Some(runtime) = owner.upgrade() else { return; };
                let (current_generation, status) = {
                    let state = lock(&runtime.mutable);
                    (state.session_generation.clone(), state.status.clone())
                };
                if current_generation.as_deref() != Some(generation.as_str()) { return; }
                if status != InstanceStatus::Ready {
                    drop(runtime);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                let pending = lock(&runtime.mutable).atomic_readiness_pending;
                if pending && !runtime.set_atomic_readiness_for(&generation, false) {
                    drop(runtime);
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
                let event_epoch = runtime.atoms.event_epoch();
                let result = runtime.poll_atomic_changes(&previous).await;
                if lock(&runtime.mutable).session_generation.as_deref() != Some(generation.as_str()) { return; }
                match result {
                    Ok(current) => match runtime.apply_atomic_snapshot(&generation, event_epoch, &previous, &current) {
                        Ok(true) => previous = current,
                        Ok(false) => {},
                        Err(_) => { runtime.set_atomic_readiness_for(&generation, false); }
                    },
                    Err(error) => { eprintln!("OpenCode atomic discovery unavailable: {}", error.message); runtime.set_atomic_readiness_for(&generation, false); }
                }
                drop(runtime);
                // One scan in flight, no overlapping catch-up and no UI policy.
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        let mut state = lock(&self.mutable);
        state.atomic_facts_ready = false;
        if let Some(previous) = state.atomic_task.replace(task) { previous.abort(); }
    }

    fn set_atomic_readiness_for(&self, generation: &str, ready: bool) -> bool {
        let mut state = lock(&self.mutable);
        if state.session_generation.as_deref() != Some(generation) || state.status.clone() != InstanceStatus::Ready { return false; }
        if state.atomic_facts_ready == ready && !state.atomic_readiness_pending { return true; }
        if state.atomic_facts_ready != ready {
            state.atomic_facts_ready = ready;
            state.atomic_facts_epoch = state.atomic_facts_epoch.saturating_add(1);
        }
        state.atomic_readiness_pending = true;
        let published = self.events.publish(ProtocolEvent::EventInstanceStatusChanged { jsonrpc: "2.0".into(), params: InstanceStatusChangedEvent {
            instance: self.snapshot_locked(&state), previous_status: Some(state.status.clone()),
        } }).is_ok();
        state.atomic_readiness_pending = !published;
        published
    }

    async fn poll_atomic_changes(&self, previous: &HashMap<String, Conversation>) -> Result<HashMap<String, Conversation>, ProtocolError> {
        let mut current = self.collect_atomic_summaries().await?.into_iter().map(|row| (row.resource.native_resource_id.clone(), row)).collect::<HashMap<_, _>>();
        // List absence is not sufficient deletion evidence. Confirm every old
        // missing identity through the summary endpoint; only HTTP 404 deletes.
        for id in previous.keys().filter(|id| !current.contains_key(*id)).cloned().collect::<Vec<_>>() {
            let client = self.ready_session()?.client(); let requested = id.clone();
            match tokio::task::spawn_blocking(move || client.get_session(&requested)).await.map_err(provider_task_error)? {
                Ok(session) => {
                    validate_opencode_session(&session)?;
                    let state = lock(&self.mutable);
                    current.insert(id.clone(), self.mapper.conversation(&session, false, state.active_turns.get(&id).map(|run| run.turn.clone()), has_pending_approval(&state.pending_approvals, &id)));
                }
                Err(OpenCodeServerError::Http { status: 404, .. }) => {}
                Err(error) => return Err(OpenCodeProtocolMapper::error(error)),
            }
        }
        Ok(current)
    }
}

impl OpenCodeInstanceRuntime {
    fn apply_atomic_snapshot(&self, generation: &str, epoch: u64, previous: &HashMap<String, Conversation>, current: &HashMap<String, Conversation>) -> Result<bool, ProtocolError> {
        let mut state = lock(&self.mutable);
        if state.session_generation.as_deref() != Some(generation) || state.status.clone() != InstanceStatus::Ready { return Ok(false); }
        let old_ready = state.atomic_facts_ready;
        let old_epoch = state.atomic_facts_epoch;
        let mut events = Vec::new();
        if !old_ready {
            state.atomic_facts_ready = true;
            state.atomic_facts_epoch = old_epoch.saturating_add(1);
            events.push(ProtocolEvent::EventInstanceStatusChanged { jsonrpc: "2.0".into(), params: InstanceStatusChangedEvent { instance: self.snapshot_locked(&state), previous_status: Some(state.status.clone()) } });
        }
        let delta = conversation_atoms::SummaryDelta {
            event_epoch: epoch,
            upserted: current.iter().filter(|(id, row)| previous.get(*id) != Some(*row)).map(|(_, row)| row.clone()).collect(),
            deleted: previous.keys().filter(|id| !current.contains_key(*id)).cloned().collect(),
        };
        let mut facts = conversation_atoms::summary_delta_events(&self.route, delta);
        facts.append(&mut events);
        match self.atoms.commit_events(epoch, facts) {
            Ok(true) => Ok(true),
            Ok(false) => { state.atomic_facts_ready = old_ready; state.atomic_facts_epoch = old_epoch; Ok(false) },
            Err(error) => {
                state.atomic_facts_ready = false;
                state.atomic_facts_epoch = state.atomic_facts_epoch.saturating_add(1);
                state.atomic_readiness_pending = true;
                Err(error)
            },
        }
    }
}
