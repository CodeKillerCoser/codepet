//! CodePet device identity, out-of-process Provider host, and Gateway v1 boundary.

pub use codepet_gateway_sdk as gateway_sdk;
pub use codepet_model_gateway as model_gateway;
pub mod local_models;
pub use codepet_lan_channel_sdk::PairingExchangeRequest;
pub use codepet_provider_sdk as provider_sdk;

pub mod event_journal;
mod conversation_state;
mod recent_conversations;
mod device;
mod error;
mod gateway;
mod terminal;
mod providers;
mod remote;
mod storage;
pub mod notices;
mod input_queue;
pub use codepet_provider_data::app_state::APP_STATE_DATABASE;
mod log_origin;
mod provider_diagnostics;
pub use provider_diagnostics::set_provider_diagnostic_sink;
pub use log_origin::{LogOrigin, format_text_log, format_rtc_log};

pub use providers::catalog::{
    CatalogDiagnostic, PluginCatalog, PluginCatalogConfig, PluginDescriptor,
    PluginInstanceConfig, PLUGIN_MANIFEST_FILE_NAME,
};
pub use device::{DeviceDiagnostic, DeviceIdentity, DeviceRegistry};
pub use error::{HostError, HostResult};
pub use gateway::{NoticeActivator, GatewayEventSubscription, ProviderGatewayService, RemoteHostIdentity};
pub use providers::instance_registry::{ProviderInstanceRecord, ProviderInstanceRegistry};
pub use providers::manager::{
    PluginManager, PluginManagerConfig, PluginRuntimeSnapshot, PluginRuntimeState,
    ProviderInstanceRuntimeSnapshot,
};
pub use providers::process::{
    PluginProcess, PluginProcessExit, PluginProcessOptions, ProviderInboundMessage, ProviderRpcClient, StderrDiagnostic,
};
pub use remote::access::{
    IssuedRemoteCredential, LanTlsIdentity, PairingSession, PairingStatus,
    PairingStatusKind, PairingWatchState, RemoteAccessConfig, RemoteAccessDiagnostic,
    RemoteAccessManager, RemoteClientIdentity, RemoteCredential, RemoteCredentialStore,
    RemotePairingRequest, PAIRING_REQUEST_TTL, PAIRING_SESSION_TTL,
};
pub use remote::channels::lan::mdns::{RemoteLanMdnsAdvertiser, REMOTE_LAN_MDNS_SERVICE_TYPE};
pub use remote::channels::lan::listener::{
    RemoteLanAdvertisedEndpoint, RemoteLanAdvertisedEndpointTransition,
    RemoteLanAdvertisementSource, RemoteLanServer, RemoteLanServerConfig,
    RemoteLanServerHandle,
};
pub use remote::channels::lan::network::{select_remote_lan_ipv4, remote_lan_interfaces, remote_lan_interface_for, RemoteLanInterface};

pub use remote::connections::RemoteConnections;
pub use remote::traffic::{ConnectionTraffic, ConnectionTrafficSnapshot};
pub use remote::signaling_service::normalize_signaling_service;
pub use remote::channels::webrtc::cloud::SignalingServiceController;


pub use remote::channels::webrtc::diagnostics::set_rtc_diagnostic_sink;

pub use providers::manager::ProviderImportResult;
