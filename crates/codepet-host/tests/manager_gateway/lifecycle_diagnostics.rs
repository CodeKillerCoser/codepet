use super::*;
use serde_json::{json, Value};
use std::{io::Write, path::PathBuf, sync::OnceLock};

static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
static ACTIVE: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
struct Capture;
impl Drop for Capture {
    fn drop(&mut self) {
        *ACTIVE.lock().unwrap() = false;
    }
}
fn persistent_sink(line: &str) {
    let active = ACTIVE.lock().unwrap();
    if !*active {
        return;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(LOG_PATH.get().unwrap())
        .unwrap();
    writeln!(file, "{line}").unwrap();
}
fn entries() -> Vec<Value> {
    std::fs::read_to_string(LOG_PATH.get().unwrap())
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}
async fn wait_for(predicate: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(event) = entries().into_iter().find(&predicate) {
                return event;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expected lifecycle event was not persisted")
}
async fn rpc(
    gateway: &ProviderGatewayService,
    id: &str,
    method: &str,
    params: Value,
) -> codepet_gateway_sdk::JsonRpcResponse {
    gateway
        .dispatch_for_caller_scope(
            "phone-diagnostic-test",
            serde_json::from_value(json!({
                "jsonrpc":"2.0","id":id,"method":method,"params":params
            }))
            .unwrap(),
        )
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_and_process_failures_are_persisted_without_business_payloads() {
    let directory = tempfile::tempdir().unwrap();
    LOG_PATH
        .set(directory.path().join("lifecycle.jsonl"))
        .unwrap();
    *ACTIVE.lock().unwrap() = true;
    let _capture = Capture;
    codepet_host::set_provider_diagnostic_sink(persistent_sink);
    let mut descriptor = plugin("diag-control", &["diag-control"]);
    descriptor
        .env
        .insert("CODEPET_FAKE_QUEUE".into(), "1".into());
    descriptor
        .env
        .insert("SECRET_ENV".into(), "ENV_VALUE_MUST_NOT_APPEAR".into());
    let mut bad = plugin("diag-fault", &["diag-fault"]);
    bad.env
        .insert("CODEPET_FAKE_PROJECT_FAULT".into(), "exit".into());
    let manager = build_manager("diagnostic-device", vec![descriptor, bad]);
    let gateway = Arc::new(ProviderGatewayService::new(manager.clone()).unwrap());
    gateway.start_event_forwarding();
    assert!(manager
        .start_enabled()
        .await
        .iter()
        .all(|(_, result)| result.is_ok()));
    let generation = manager.snapshot("diag-control").await.unwrap().generation;
    let bound = wait_for(|v| {
        v["event"] == "plugin.process_bound" && v["fields"]["pluginId"] == "diag-control"
    })
    .await;
    assert_eq!(bound["fields"]["generation"], generation);
    assert!(bound["fields"]["pid"].as_u64().unwrap() > 0);
    let conversation = json!({"providerId":"diag-control","nativeResourceId":"queue-active"});
    let turn = json!({"providerId":"diag-control","nativeResourceId":"active-turn"});
    let response = rpc(&gateway, "steer-success", "turn.steer", json!({
        "conversation":conversation,"turn":turn,"clientRequestId":"steer-1",
        "capabilityRevision":"fake-capabilities-v1","input":{"kind":"text","text":"PROMPT_MUST_NOT_APPEAR"}
    })).await;
    assert!(
        matches!(response.response, JsonRpcResponsePayload::Ok { .. }),
        "{response:?}"
    );
    let steered = wait_for(|v| {
        v["event"] == "provider.turn_control"
            && v["fields"]["method"] == "turn.steer"
            && v["fields"]["phase"] == "completed"
    })
    .await;
    assert_eq!(steered["fields"]["pid"], bound["fields"]["pid"]);
    assert!(steered["fields"]["errorCode"].is_null());
    assert!(!entries()
        .iter()
        .any(|v| v["fields"]["method"] == "turn.interrupt"));
    assert_eq!(
        manager.snapshot("diag-control").await.unwrap().generation,
        generation
    );

    // Cancelling an RPC response must be distinguishable from stopping a turn.
    let pending_gateway = gateway.clone();
    let pending = tokio::spawn(async move {
        rpc(
            &pending_gateway,
            "steer-cancelled",
            "turn.steer",
            json!({
                "conversation":{"providerId":"diag-control","nativeResourceId":"timeout"},
                "turn":{"providerId":"diag-control","nativeResourceId":"active-turn"},
                "clientRequestId":"steer-cancelled","capabilityRevision":"fake-capabilities-v1",
                "input":{"kind":"text","text":"PROMPT_MUST_NOT_APPEAR"}
            }),
        )
        .await
    });
    wait_for(|v| {
        v["fields"]["requestId"] == "steer-cancelled" && v["fields"]["phase"] == "started"
    })
    .await;
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    wait_for(|v| {
        v["fields"]["requestId"] == "steer-cancelled"
            && v["fields"]["phase"] == "response_cancelled"
    })
    .await;
    assert_eq!(
        manager.snapshot("diag-control").await.unwrap().generation,
        generation
    );

    let rejected = rpc(
        &gateway,
        "steer-rejected",
        "turn.steer",
        json!({
            "conversation":conversation,"turn":turn,"clientRequestId":"steer-2",
            "capabilityRevision":"stale","input":{"kind":"text","text":"PROMPT_MUST_NOT_APPEAR"}
        }),
    )
    .await;
    assert!(matches!(
        rejected.response,
        JsonRpcResponsePayload::Error { .. }
    ));
    let rejected = wait_for(|v| {
        v["fields"]["requestId"] == "steer-rejected" && v["fields"]["phase"] == "completed"
    })
    .await;
    assert_eq!(rejected["fields"]["errorCode"], "stale_capability_revision");

    let interrupted = rpc(
        &gateway,
        "interrupt-success",
        "turn.interrupt",
        json!({"conversation":conversation,"turn":turn}),
    )
    .await;
    assert!(matches!(
        interrupted.response,
        JsonRpcResponsePayload::Ok { .. }
    ));
    let interrupted = wait_for(|v| {
        v["fields"]["requestId"] == "interrupt-success" && v["fields"]["phase"] == "completed"
    })
    .await;
    assert_eq!(
        interrupted["fields"]["callerScope"],
        "phone-diagnostic-test"
    );
    assert_eq!(interrupted["fields"]["turnId"], "active-turn");
    wait_for(|v| v["event"] == "turn.state_changed" && v["fields"]["status"] == "interrupted")
        .await;

    manager.restart_plugin("diag-control").await.unwrap();
    wait_for(|v| {
        v["fields"]["pluginId"] == "diag-control" && v["fields"]["cause"] == "explicit_restart"
    })
    .await;
    wait_for(|v| v["event"] == "process.exited" && v["fields"]["pid"] == bound["fields"]["pid"])
        .await;
    assert!(manager.snapshot("diag-control").await.unwrap().generation > generation);

    let failed = manager
        .project_list(codepet_provider_sdk::ProjectListRequest {
            route: ProviderInstanceRoute {
                device_id: "diagnostic-device".into(),
                provider_plugin_id: "diag-fault".into(),
                provider_instance_id: "diag-fault".into(),
            },
            cursor: None,
            limit: Some(1),
        })
        .await;
    assert!(failed.is_err());
    let exited =
        wait_for(|v| v["event"] == "process.exited" && v["fields"]["pluginId"] == "diag-fault")
            .await;
    assert!(!exited["fields"]["success"].as_bool().unwrap());
    assert!(exited["fields"]["nativeStatus"].is_string());
    tokio::time::timeout(Duration::from_secs(3), async {
        while manager.snapshot("diag-fault").await.unwrap().state != PluginRuntimeState::Crashed {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    manager
        .conversation_get(ConversationGetRequest {
            conversation: resource("diagnostic-device", "diag-fault", "diag-fault", "history"),
            cursor: None,
            limit: Some(1),
        })
        .await
        .unwrap();
    wait_for(|v| {
        v["fields"]["pluginId"] == "diag-fault"
            && v["fields"]["cause"] == "historical_route_recovery"
    })
    .await;

    // A malformed transport must retain its original error code and PID even
    // when shutdown/exit observation races with the manager generation change.
    let recovered_generation = manager.snapshot("diag-fault").await.unwrap().generation;
    let recovered = wait_for(|v| {
        v["event"] == "plugin.process_bound"
            && v["fields"]["pluginId"] == "diag-fault"
            && v["fields"]["generation"] == recovered_generation
    })
    .await;
    assert!(manager
        .conversation_get(ConversationGetRequest {
            conversation: resource("diagnostic-device", "diag-fault", "diag-fault", "malformed"),
            cursor: None,
            limit: Some(1)
        })
        .await
        .is_err());
    let transport = wait_for(|v| {
        v["event"] == "process.transport_failed" && v["fields"]["pid"] == recovered["fields"]["pid"]
    })
    .await;
    assert!(transport["fields"]["errorCode"].is_string());
    let terminated = wait_for(|v| {
        v["event"] == "process.exited" && v["fields"]["pid"] == recovered["fields"]["pid"]
    })
    .await;
    assert_eq!(
        terminated["fields"]["closeErrorCode"],
        transport["fields"]["errorCode"]
    );
    manager.shutdown().await;
    wait_for(|v| v["fields"]["cause"] == "host_shutdown").await;
    let text = std::fs::read_to_string(LOG_PATH.get().unwrap()).unwrap();
    assert!(!text.contains("PROMPT_MUST_NOT_APPEAR"));
    assert!(!text.contains("ENV_VALUE_MUST_NOT_APPEAR"));
    assert!(!text.contains("capabilities"));
}
