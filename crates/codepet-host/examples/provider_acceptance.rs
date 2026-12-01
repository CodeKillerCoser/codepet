//! Isolated LAN Host for the Android Provider acceptance runner.
use codepet_host::{
    gateway_sdk::DeviceDescriptor, DeviceRegistry, PluginCatalog, PluginManager,
    PluginManagerConfig, ProviderGatewayService, ProviderInstanceRegistry, RemoteAccessConfig,
    RemoteAccessManager, RemoteHostIdentity, RemoteLanServer, RemoteLanServerConfig,
};
use serde_json::json;
use std::{error::Error, fs, path::PathBuf, sync::Arc, time::Duration};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let root = PathBuf::from(args.next().ok_or("missing QA directory")?);
    let manifest = PathBuf::from(args.next().ok_or("missing candidate manifest")?);
    let client_name = format!("Provider QA {}", uuid::Uuid::new_v4());
    let db = root.join(codepet_host::APP_STATE_DATABASE);
    let device = Arc::new(DeviceRegistry::open(&db, "Provider QA")?);
    let instances = ProviderInstanceRegistry::open(&db, device.identity().device_id.clone())?;
    let manager = Arc::new(PluginManager::with_device_registry(
        device.clone(),
        PluginCatalog::default(),
        instances,
        PluginManagerConfig {
            provider_data_root: Some(root.join("data")),
            provider_logs_root: Some(root.join("logs")),
            ..Default::default()
        },
    )?);
    let access = Arc::new(RemoteAccessManager::open(
        RemoteAccessConfig::for_data_directory(&root),
        device,
        DeviceDescriptor {
            device_name: "Provider QA".into(),
            operating_system: std::env::consts::OS.into(),
            system_version: "QA".into(),
        },
    )?);
    let identity = access.remote_host_identity();
    let gateway = Arc::new(ProviderGatewayService::with_remote_identity_and_state_path(
        manager.clone(),
        RemoteHostIdentity {
            device_id: identity.device_id.clone(),
            descriptor: identity.descriptor,
        },
        &db,
    )?);
    gateway.start_event_forwarding();
    manager.enable_connection_heartbeats();
    let imported = manager
        .import_plugin(manifest, root.join("installed"))
        .await?;
    if !imported.loaded {
        return Err(format!("candidate import: {:?}", imported.diagnostic).into());
    }
    if let Some(executable) = args.next() {
        use codepet_host::provider_sdk::{
            RuntimeCandidate, RuntimeCandidateSource, RuntimeGetInstalledRequest,
            RuntimeSelectRequest,
        };
        let plugin = imported.provider_id;
        let path = fs::canonicalize(executable)?.to_string_lossy().into_owned();
        tokio::time::timeout(Duration::from_secs(30), async {
            while manager
                .runtime_get_installed(&plugin, RuntimeGetInstalledRequest { refresh: None })
                .await?
                .scanning
                == Some(true)
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            manager
                .runtime_select(
                    &plugin,
                    RuntimeSelectRequest {
                        candidate: RuntimeCandidate {
                            executable_path: path,
                            source: RuntimeCandidateSource::Configured,
                        },
                    },
                )
                .await
        })
        .await??;
    }
    let server =
        RemoteLanServer::start(RemoteLanServerConfig::loopback(), access.clone(), gateway).await?;
    let config = json!({
        "port": server.port(), "hostId": identity.device_id, "clientName": client_name,
        "pin": access.tls_identity().certificate_fingerprint()
    });
    fs::write(root.join("ready.tmp"), serde_json::to_vec(&config)?)?;
    fs::rename(root.join("ready.tmp"), root.join("ready.json"))?;
    let mut paired = false;
    while !root.join("stop").exists() {
        if !paired {
            for request in access.pending_pairing_requests()? {
                if request.client.descriptor.device_name == client_name {
                    access.resolve_pairing_request(&request.request_id, true)?;
                    paired = true;
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    server.shutdown().await?;
    for (_, outcome) in manager.shutdown().await {
        outcome?;
    }
    Ok(())
}
