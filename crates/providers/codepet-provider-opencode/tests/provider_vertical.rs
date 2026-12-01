use codepet_provider_opencode::{
    OpenCodeProvider, OPENCODE_INSTANCE_KIND, OPENCODE_PLUGIN_ID,
};
use codepet_provider_sdk::{
    ApprovalDecision, ApprovalResolveRequest, ConversationContentKind, ConversationCreateRequest,
    ContentBlock, ConversationGetRequest, ConversationItem, ConversationItemRole, ConversationItemStatus,
    ConversationListRequest, ConversationProjectFilter, ConversationProjectFilterAll,
    ConversationProjectFilterAllKind, GroupedModelCatalogKind, GroupedModelSelection, InstanceCreateRequest,
    InstanceStartRequest, InstanceStatus, InstanceStopRequest, ProtocolEvent,
    ModelSelection, ProtocolServer, ProviderInitializeRequest, ProviderInstanceRoute,
    ProviderResourceId, RoutedResourceId,
    TurnInput, TurnInputKind, TurnInterruptRequest, TurnSelection, TurnStartRequest, TurnStatus,
    TurnSteerRequest, ProtocolVersionOffer, PROTOCOL_VERSION,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn all_project_filter() -> ConversationProjectFilter {
    ConversationProjectFilter::ConversationProjectFilterAll(ConversationProjectFilterAll {
        kind: ConversationProjectFilterAllKind::All,
    })
}

fn turn_start_request(
    revision: &str,
    conversation: ProviderResourceId,
    client_request_id: &str,
    message: &str,
) -> TurnStartRequest {
    TurnStartRequest {
        conversation,
        client_request_id: client_request_id.to_string(),
        capability_revision: revision.to_string(),
        input: TurnInput {
            kind: TurnInputKind::Text,
            text: message.to_string(),
        },
        selection: TurnSelection {
            access_mode_id: None,
            reasoning_effort_id: None,
            model: None,
        },
    }
}

#[tokio::test]
async fn cancelling_start_before_health_or_during_discovery_cannot_orphan_server() {
    for discovery in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let pid_file = directory.path().join("server.pid");
        let entered = directory.path().join("model-entered");
        let (sender, events) = mpsc::channel();
        let provider = Arc::new(OpenCodeProvider::new(Arc::new(move |event| {
            sender.send(event).unwrap(); Ok(())
        })));
        provider.provider_initialize(ProviderInitializeRequest { directories: None,
            host_client_id: "host-cancel".into(), host_device_id: "device-cancel".into(),
            host_version: "0.1.0".into(), protocol: ProtocolVersionOffer { min_version: PROTOCOL_VERSION, version: PROTOCOL_VERSION },
        }).await.unwrap();
        let route = ProviderInstanceRoute { device_id: "device-cancel".into(),
            provider_plugin_id: OPENCODE_PLUGIN_ID.into(), provider_instance_id: "cancel".into() };
        std::fs::write(directory.path().join("opencode-fixture-startup.json"),
            serde_json::to_vec(&json!({"pidFile": pid_file,
                "startupDelayMs": if discovery { 0 } else { 3000 },
                "modelEntered": if discovery { Some(&entered) } else { None },
            })).unwrap()).unwrap();
        provider.instance_create(InstanceCreateRequest { route: route.clone(),
            instance_kind: OPENCODE_INSTANCE_KIND.into(), display_name: "Cancellation".into(),
            settings: BTreeMap::from([
                ("serverExecutable".into(), json!(env!("CARGO_BIN_EXE_opencode-server-fixture"))),
                ("serverVersion".into(), json!("1.18.25")), ("serverArgs".into(), json!(["serve"])),
                ("workspaceRoot".into(), json!(directory.path())),
            ]),
        }).await.unwrap();
        let owner = provider.clone(); let start_route = route.clone();
        let start = tokio::spawn(async move { owner.instance_start(InstanceStartRequest { route: start_route }).await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !pid_file.exists() || (discovery && !entered.exists()) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.unwrap();
        let pid = read_pid(&pid_file);
        // Discovery keeps the instance Starting; no Ready event may escape cancellation.
        start.abort(); // Same cancellation performed by the SDK presence worker.
        let _ = start.await;
        provider.instance_stop(InstanceStopRequest { route }).await.unwrap();
        assert_process_exited(pid);
        assert!(!events.try_iter().any(|event| matches!(event, ProtocolEvent::EventInstanceStatusChanged { params, .. }
            if params.instance.status == InstanceStatus::Ready)));
    }
}

#[tokio::test]
async fn official_v2_shapes_map_through_the_provider_protocol() {
    let process_directory = tempfile::tempdir().unwrap();
    let first_pid_file = process_directory.path().join("opencode-first.pid");
    let startup_file = process_directory.path().join("opencode-fixture-startup.json");
    std::fs::write(&startup_file, json!({"pidFile":first_pid_file,"emptyModelResponses":2}).to_string()).unwrap();
    let (event_sender, event_receiver) = mpsc::channel();
    let provider = OpenCodeProvider::new(Arc::new(move |event| {
        event_sender.send(event).map_err(|error| codepet_provider_sdk::ProtocolError {
            code: "test_event_sink_closed".to_string(),
            message: error.to_string(),
            retryable: false,
            details: None,
        })
    }));
    let initialized = provider
        .provider_initialize(ProviderInitializeRequest { directories: None,
            host_client_id: "host-fixture".to_string(),
            host_device_id: "device-fixture".to_string(),
            host_version: "0.1.0".to_string(),
            protocol: ProtocolVersionOffer {
                min_version: PROTOCOL_VERSION,
                version: PROTOCOL_VERSION,
            },
        })
        .await
        .unwrap();
    assert!(initialized.plugin.default_workspace_root.is_some());
    let route = ProviderInstanceRoute {
        device_id: "device-fixture".to_string(),
        provider_plugin_id: OPENCODE_PLUGIN_ID.to_string(),
        provider_instance_id: "opencode".to_string(),
    };
    let settings = BTreeMap::from([
        ("workspaceRoot".to_string(), json!(process_directory.path())),
        (
            "serverExecutable".to_string(),
            json!(env!("CARGO_BIN_EXE_opencode-server-fixture")),
        ),
        ("serverVersion".to_string(), json!("1.18.25")),
        ("serverArgs".to_string(), json!(["serve"])),
    ]);
    let created = provider
        .instance_create(InstanceCreateRequest {
            route: route.clone(),
            instance_kind: OPENCODE_INSTANCE_KIND.to_string(),
            display_name: "OpenCode Fixture".to_string(),
            settings,
        })
    .await
    .unwrap();
    assert_eq!(created.instance.status, InstanceStatus::Created);
    assert_eq!(created.instance.capabilities.revision, "opencode-server-1.18.25-controls-v2");
    assert!(created.instance.capabilities.turn_send.is_some());
    assert!(created
        .instance
        .capabilities
        .methods
        .contains(&codepet_provider_sdk::ProviderCapability::TurnStart));
    assert_eq!(created.instance.harness.version.as_deref(), Some("1.18.25"));

    let started = provider
        .instance_start(InstanceStartRequest {
            route: route.clone(),
        })
        .await
        .unwrap();
    assert_eq!(started.instance.status, InstanceStatus::Starting);
    let capabilities = wait_for_capabilities(&provider, &route).await;
    let controls = capabilities.turn_send.as_ref().unwrap();
    assert_eq!(controls.access_mode.as_ref().unwrap().options.len(), 2);
    assert_eq!(controls.reasoning_effort.as_ref().unwrap().options.len(), 2);
    assert!(controls.model_catalog.is_some());
    let create_controls = capabilities.conversation_create.as_ref().unwrap().selection.as_ref().unwrap();
    assert_eq!(create_controls.access_mode.as_ref().unwrap().options.len(), 2);
    assert!(create_controls.model_catalog.is_some());
    let first_server_pid = read_pid(&first_pid_file);
    std::thread::sleep(Duration::from_millis(100));

    let listed = provider
        .conversation_list(ConversationListRequest {
                query: None, reader_scope: None,
            route: route.clone(),
            cursor: None,
            limit: Some(10),
            project_filter: all_project_filter(),
        })
        .await
        .unwrap();
    assert_eq!(listed.conversations.len(), 1);
    assert_eq!(listed.conversations[0].resource.native_resource_id, "ses_fixture");
    let fixture_workspace = std::env::temp_dir()
        .join("opencode-fixture")
        .to_string_lossy()
        .to_string();
    assert_eq!(
        listed.conversations[0].workspace_root.as_deref(),
        Some(fixture_workspace.as_str())
    );

    let fixture_conversation = resource(&route, "ses_fixture");
    let latest = provider.conversation_get(ConversationGetRequest {
        conversation: fixture_conversation.clone(), cursor: None, limit: Some(1),
    }).await.unwrap();
    assert_eq!(latest.items.len(), 4, "the newest message is the assistant response");
    let earlier = provider.conversation_get(ConversationGetRequest {
        conversation: fixture_conversation.clone(),
        cursor: latest.page_info.unwrap().next_cursor, limit: Some(1),
    }).await.unwrap();
    assert_eq!(earlier.items.len(), 1);
    assert!(matches!(&earlier.items[0], ConversationItem::MessageConversationItem(item)
        if item.role == ConversationItemRole::User));
    let narrow_page = provider
        .conversation_get(ConversationGetRequest {
            conversation: fixture_conversation.clone(),
            cursor: Some("0".to_string()),
            limit: Some(1),
        })
        .await
        .unwrap();
    let wider_page = provider
        .conversation_get(ConversationGetRequest {
            conversation: fixture_conversation.clone(),
            cursor: Some("0".to_string()),
            limit: Some(2),
        })
        .await
        .unwrap();
    assert_eq!(narrow_page.items.len(), 1);
    assert_eq!(
        narrow_page.page_info.and_then(|page| page.next_cursor),
        Some("1".to_string())
    );
    assert_eq!(wider_page.items.len(), 5);
    assert!(wider_page.page_info.and_then(|page| page.next_cursor).is_none());

    let fetched = provider
        .conversation_get(ConversationGetRequest {
            conversation: fixture_conversation.clone(),
            cursor: None,
            limit: None,
        })
    .await
    .unwrap();
    assert_eq!(fetched.conversation.title, "Fixture session");
    assert_eq!(fetched.items.len(), 5);
    let ConversationItem::MessageConversationItem(user) = &fetched.items[0] else { panic!("user") };
    assert_eq!(user.role, ConversationItemRole::User);
    let ContentBlock::TextContentBlock(user_text) = &user.contents[0] else { panic!("text") };
    assert_eq!(user_text.text, "fixture question");
    let ConversationItem::ReasoningConversationItem(reasoning) = &fetched.items[1] else { panic!("reasoning") };
    assert!(matches!(reasoning.contents[0], ContentBlock::ReasoningSummaryContentBlock(_)));
    let ConversationItem::MessageConversationItem(assistant) = &fetched.items[2] else { panic!("assistant") };
    assert_eq!(assistant.role, ConversationItemRole::Assistant);
    let ContentBlock::TextContentBlock(answer) = &assistant.contents[0] else { panic!("text") };
    assert_eq!(answer.text, "fixture answer");
    let ConversationItem::ToolConversationItem(tool_item) = &fetched.items[3] else { panic!("tool") };
    assert_eq!(tool_item.status, ConversationItemStatus::Completed);
    let tool = &tool_item.tool;
    assert_eq!(tool.name, "read");
    let codepet_provider_sdk::ToolInput::StructuredToolInput(input) = &tool.input else { panic!("structured") };
    assert_eq!(input.value.get("path"), Some(&json!("README.md")));
    assert_eq!(tool.origin.name.as_deref(), Some("opencode"));
    let Some(codepet_provider_sdk::ToolOutcome::ToolSuccessOutcome(outcome)) = &tool.outcome else { panic!("success") };
    assert_eq!(outcome.content.len(), 1);
    assert!(matches!(outcome.content[0], ContentBlock::StructuredJsonContentBlock(_)));

    let created_workspace = process_directory.path().join("created-workspace");
    assert!(!created_workspace.exists());
    let new_conversation = provider
        .conversation_create(ConversationCreateRequest {
            route: route.clone(),
            project: None,
            title: None,
            permission_level: "opencode-default".to_string(),
            model: None,
            reasoning_effort: None,
            workspace_root: Some(created_workspace.to_string_lossy().into_owned()),
            workspace_mode: None,
            extension: None,
        })
        .await
        .unwrap();
    assert!(created_workspace.is_dir());
    assert_eq!(
        new_conversation.conversation.resource.native_resource_id,
        "ses_created"
    );
    assert_eq!(
        wait_for_conversation(&event_receiver, "ses_created").resource,
        new_conversation.conversation.resource
    );

    let configured = provider.conversation_create(ConversationCreateRequest {
        route:route.clone(), project:None, title:None, permission_level:"plan".into(),
        model:Some("fixture/fixture-model".into()), reasoning_effort:Some("high".into()),
        workspace_root:Some(created_workspace.to_string_lossy().into_owned()), workspace_mode:None, extension:None,
    }).await.unwrap();
    assert_eq!(configured.conversation.permission_level.as_deref(), Some("plan"));
    assert_eq!(configured.conversation.model.as_deref(), Some("fixture/fixture-model"));
    assert_eq!(configured.conversation.reasoning_effort.as_deref(), Some("high"));
    for (permission, model, reasoning) in [("unknown", "fixture/fixture-model", "high"), ("plan", "fixture/unknown", "high"), ("plan", "fixture/fixture-model", "unknown")] {
        let error = provider.conversation_create(ConversationCreateRequest {
            route:route.clone(), project:None, title:None, permission_level:permission.into(),
            model:Some(model.into()), reasoning_effort:Some(reasoning.into()),
            workspace_root:Some(created_workspace.to_string_lossy().into_owned()), workspace_mode:None, extension:None,
        }).await.unwrap_err();
        assert_eq!(error.code, "invalid_turn_selection");
    }

    let mut selected_turn = turn_start_request(
        &capabilities.revision,
        fixture_conversation.clone(),
        "shared-client-id",
        "complete normally",
    );
    selected_turn.selection = TurnSelection {
        access_mode_id: Some("plan".to_string()),
        reasoning_effort_id: Some("high".to_string()),
        model: Some(ModelSelection::GroupedModelSelection(GroupedModelSelection {
            kind: GroupedModelCatalogKind::Grouped,
            provider_id: "fixture".to_string(),
            model_id: "fixture-model".to_string(),
        })),
    };
    let successful_turn = provider
        .turn_start(selected_turn)
        .await
        .unwrap();
    assert_eq!(successful_turn.effective_selection.access_mode_id.as_deref(), Some("plan"));
    assert_eq!(successful_turn.effective_selection.reasoning_effort_id.as_deref(), Some("high"));
    assert_eq!(
        successful_turn.turn.conversation.provider_id,
        fixture_conversation.provider_instance_id
    );
    assert_eq!(
        successful_turn.turn.conversation.native_resource_id,
        fixture_conversation.native_resource_id
    );
    assert_eq!(successful_turn.turn.started_at, None);
    let completed = wait_for_turn_status(
        &event_receiver,
        &successful_turn.turn.resource,
        TurnStatus::Completed,
    );
    assert_eq!(completed.started_at, Some(1_700_000_002_001));
    assert_eq!(completed.completed_at, Some(1_700_000_002_003));
    assert_no_duplicate_turn_status(
        &event_receiver,
        &successful_turn.turn.resource,
        TurnStatus::Completed,
    );

    let failed = provider.turn_start(turn_start_request(&capabilities.revision, fixture_conversation.clone(), "quota-test", "quota failure")).await.unwrap();
    let terminal = wait_for_turn_status(&event_receiver, &failed.turn.resource, TurnStatus::Failed);
    let error = terminal.error.as_ref().unwrap();
    assert_eq!(error.code, "quota_exceeded");
    assert_eq!(error.message, "Free usage limit reached");
    assert!(!error.retryable);
    assert_eq!(terminal.display_summary.as_deref(), Some(error.message.as_str()));
    assert!(!serde_json::to_string(&terminal).unwrap().contains("must-not-leak"));

    let created_conversation = new_conversation.conversation.resource.clone();
    let same_client_other_session = provider
        .turn_start(turn_start_request(
            &capabilities.revision,
            provider_resource(&route, &created_conversation),
            "shared-client-id",
            "complete normally",
        ))
        .await
        .unwrap();
    assert_ne!(
        successful_turn.turn.resource,
        same_client_other_session.turn.resource
    );
    wait_for_turn_status(
        &event_receiver,
        &same_client_other_session.turn.resource,
        TurnStatus::Completed,
    );

    let multi_step = provider
        .turn_start(turn_start_request(
            &capabilities.revision,
            fixture_conversation.clone(),
            "client-multiple-steps",
            "multiple steps",
        ))
        .await
        .unwrap();
    let multi_step_completed = wait_for_turn_status(
        &event_receiver,
        &multi_step.turn.resource,
        TurnStatus::Completed,
    );
    assert_eq!(multi_step_completed.completed_at, Some(1_700_000_002_005));
    assert_no_duplicate_turn_status(
        &event_receiver,
        &multi_step.turn.resource,
        TurnStatus::Completed,
    );

    let reordered = provider
        .turn_start(turn_start_request(
            &capabilities.revision,
            fixture_conversation.clone(),
            "client-response-after-completion",
            "response after completion",
        ))
        .await
        .unwrap_err();
    assert_eq!(reordered.code, "turn_not_active");
    let after_reordered = provider
        .turn_start(turn_start_request(
            &capabilities.revision,
            fixture_conversation.clone(),
            "client-after-reordered",
            "complete normally",
        ))
        .await
        .unwrap();
    wait_for_turn_status(
        &event_receiver,
        &after_reordered.turn.resource,
        TurnStatus::Completed,
    );

    let delayed = provider
        .turn_start(turn_start_request(
            &capabilities.revision,
            fixture_conversation.clone(),
            "client-delayed-old",
            "delay previous step",
        ))
        .await
        .unwrap();
    wait_for_turn_status(&event_receiver, &delayed.turn.resource, TurnStatus::Running);
    std::thread::sleep(Duration::from_millis(20));
    provider
        .turn_interrupt(TurnInterruptRequest {
            conversation: fixture_conversation.clone(),
            turn: provider_resource(&route, &delayed.turn.resource),
        })
        .await
        .unwrap();
    let after_delayed = provider
        .turn_start(turn_start_request(
            &capabilities.revision,
            fixture_conversation.clone(),
            "client-after-delayed",
            "complete after delayed",
        ))
        .await
        .unwrap();
    let after_delayed_completed = wait_for_turn_status(
        &event_receiver,
        &after_delayed.turn.resource,
        TurnStatus::Completed,
    );
    assert_eq!(after_delayed_completed.completed_at, Some(1_700_000_002_003));
    assert_no_duplicate_turn_status(
        &event_receiver,
        &after_delayed.turn.resource,
        TurnStatus::Completed,
    );

    let started_turn = provider
        .turn_start(turn_start_request(
            &capabilities.revision,
            fixture_conversation.clone(),
            "client-start-approval",
            "needs approval",
        ))
        .await
        .unwrap();
    assert!(matches!(
        started_turn.turn.status,
        TurnStatus::Queued | TurnStatus::Running | TurnStatus::WaitingApproval
    ));

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_delta = false;
    let mut saw_reasoning = false;
    let mut approval = None;
    while Instant::now() < deadline && (!saw_delta || !saw_reasoning || approval.is_none()) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Ok(event) = event_receiver.recv_timeout(remaining) else {
            break;
        };
        match event {
            ProtocolEvent::EventTurnOutputDelta { params, .. }
                if params.delta == "fixture output"
                    && params.kind == ConversationContentKind::Text => {
                assert!(params.item_id.starts_with("assistant_"));
                assert!(params.item_id.contains(":txt_"));
                assert_eq!(params.content_id, format!("{}:text", params.item_id));
                saw_delta = true;
            }
            ProtocolEvent::EventTurnOutputDelta { params, .. }
                if params.delta == "fixture reasoning"
                    && params.kind == ConversationContentKind::ReasoningSummary => {
                assert!(params.item_id.starts_with("assistant_"));
                assert!(params.item_id.contains(":reasoning_"));
                assert_eq!(params.content_id, format!("{}:summary:0", params.item_id));
                saw_reasoning = true;
            }
            ProtocolEvent::EventApprovalRequested { params, .. } => {
                approval = Some(params.approval);
            }
            _ => {}
        }
    }
    assert!(saw_delta, "official text delta shape was not mapped");
    assert!(saw_reasoning, "official reasoning delta shape was not mapped");
    let approval = approval.expect("official permission.v2.asked shape was not mapped");
    assert_eq!(approval.kind, "bash");
    assert_eq!(approval.turn, started_turn.turn.resource);
    assert_eq!(approval.requested_at, None);

    let approval_resource = approval.resource.clone();
    let resolved = provider
        .approval_resolve(ApprovalResolveRequest {
            approval: provider_resource(&route, &approval_resource),
            decision: ApprovalDecision::Approve,
        })
        .await
        .unwrap();
    assert_eq!(resolved.approval.decision, Some(ApprovalDecision::Approve));
    let repeated = provider
        .approval_resolve(ApprovalResolveRequest {
            approval: provider_resource(&route, &approval_resource),
            decision: ApprovalDecision::Approve,
        })
        .await
        .unwrap_err();
    assert_eq!(repeated.code, "approval_not_found");

    let steered = provider
        .turn_steer(TurnSteerRequest {
            conversation: fixture_conversation.clone(),
            turn: provider_resource(&route, &started_turn.turn.resource),
            client_message_id: "client-steer-1".to_string(),
            message: "steer fixture".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(steered.turn.resource, started_turn.turn.resource);

    let interrupted = provider
        .turn_interrupt(TurnInterruptRequest {
            conversation: fixture_conversation.clone(),
            turn: provider_resource(&route, &started_turn.turn.resource),
        })
        .await
        .unwrap();
    assert_eq!(interrupted.turn.status, TurnStatus::Interrupted);

    let idle_turn = provider
        .turn_start(turn_start_request(
            &capabilities.revision,
            provider_resource(&route, &created_conversation),
            "idle-interrupt",
            "idle interrupt",
        ))
        .await
        .unwrap();
    wait_for_turn_status(&event_receiver, &idle_turn.turn.resource, TurnStatus::Running);
    let idle_interrupt = provider
        .turn_interrupt(TurnInterruptRequest {
            conversation: provider_resource(&route, &created_conversation),
            turn: provider_resource(&route, &idle_turn.turn.resource),
        })
        .await
        .unwrap();
    assert_eq!(idle_interrupt.turn.status, TurnStatus::Running);
    assert_eq!(idle_interrupt.turn.completed_at, None);

    let stale_turn = provider
        .turn_start(turn_start_request(
            &capabilities.revision,
            fixture_conversation.clone(),
            "stale-after-restart",
            "needs approval",
        ))
        .await
        .unwrap();
    let stale_approval = loop {
        let event = event_receiver
            .recv_timeout(Duration::from_secs(3))
            .expect("timed out waiting for stale approval fixture");
        if let ProtocolEvent::EventApprovalRequested { params, .. } = event {
            break params.approval.resource;
        }
    };
    provider
        .instance_stop(InstanceStopRequest {
            route: route.clone(),
        })
        .await
        .unwrap();
    assert_process_exited(first_server_pid);

    let attacker = TcpAttackFixture::start();
    let second_pid_file = process_directory.path().join("opencode-second.pid");
    std::fs::write(&startup_file, json!({"pidFile":second_pid_file}).to_string()).unwrap();
    provider
        .instance_start(InstanceStartRequest {
            route: route.clone(),
        })
        .await
        .unwrap();
    let capabilities = wait_for_capabilities(&provider, &route).await;
    let second_server_pid = read_pid(&second_pid_file);
    attacker.assert_never_contacted();

    let current_turn = provider
        .turn_start(turn_start_request(
            &capabilities.revision,
            fixture_conversation.clone(),
            "stale-after-restart",
            "needs approval",
        ))
        .await
        .unwrap();
    assert_ne!(stale_turn.turn.resource, current_turn.turn.resource);
    let stale_approval_error = provider
        .approval_resolve(ApprovalResolveRequest {
            approval: provider_resource(&route, &stale_approval),
            decision: ApprovalDecision::Deny,
        })
        .await
        .unwrap_err();
    assert_eq!(stale_approval_error.code, "approval_not_found");
    let stale_turn_error = provider
        .turn_interrupt(TurnInterruptRequest {
            conversation: fixture_conversation.clone(),
            turn: provider_resource(&route, &stale_turn.turn.resource),
        })
        .await
        .unwrap_err();
    assert_eq!(stale_turn_error.code, "stale_turn");
    provider
        .turn_interrupt(TurnInterruptRequest {
            conversation: fixture_conversation.clone(),
            turn: provider_resource(&route, &current_turn.turn.resource),
        })
        .await
        .unwrap();

    let long_wait = provider
        .turn_start(turn_start_request(
            &capabilities.revision,
            fixture_conversation,
            "long-wait-cancel",
            "wait until cancelled",
        ))
        .await
        .unwrap();
    wait_for_turn_status(&event_receiver, &long_wait.turn.resource, TurnStatus::Running);
    std::thread::sleep(Duration::from_millis(50));

    let stop_started = Instant::now();
    let stopped = provider
        .instance_stop(InstanceStopRequest { route })
        .await
        .unwrap();
    assert_eq!(stopped.instance.status, InstanceStatus::Stopped);
    assert!(stop_started.elapsed() < Duration::from_secs(1));
    assert_process_exited(second_server_pid);
}

#[tokio::test]
#[ignore = "requires CODEPET_OPENCODE_EXECUTABLE pointing to a real OpenCode executable"]
async fn provider_real_opencode_server_smoke() {
    let executable = std::env::var("CODEPET_OPENCODE_EXECUTABLE")
        .expect("CODEPET_OPENCODE_EXECUTABLE is required for the ignored smoke test");
    assert!(std::path::Path::new(&executable).is_absolute());
    let provider = OpenCodeProvider::new(Arc::new(|_event| Ok(())));
    provider
        .provider_initialize(ProviderInitializeRequest { directories: None,
            host_client_id: "real-smoke-host".to_string(),
            host_device_id: "real-smoke-device".to_string(),
            host_version: "0.1.0".to_string(),
            protocol: ProtocolVersionOffer {
                min_version: PROTOCOL_VERSION,
                version: PROTOCOL_VERSION,
            },
        })
        .await
        .unwrap();
    let route = ProviderInstanceRoute {
        device_id: "real-smoke-device".to_string(),
        provider_plugin_id: OPENCODE_PLUGIN_ID.to_string(),
        provider_instance_id: "opencode-real-smoke".to_string(),
    };
    provider
        .instance_create(InstanceCreateRequest {
            route: route.clone(),
            instance_kind: OPENCODE_INSTANCE_KIND.to_string(),
            display_name: "OpenCode Real Smoke".to_string(),
            settings: BTreeMap::from([
                ("serverExecutable".to_string(), json!(executable)),
                ("serverVersion".to_string(), json!("1.18.25")),
                ("serverArgs".to_string(), json!(["serve"])),
            ]),
        })
        .await
        .unwrap();
    provider
        .instance_start(InstanceStartRequest {
            route: route.clone(),
        })
        .await
        .unwrap();
    provider
        .conversation_list(ConversationListRequest {
                query: None, reader_scope: None,
            route: route.clone(),
            cursor: None,
            limit: Some(1),
            project_filter: all_project_filter(),
        })
        .await
        .unwrap();
    provider
        .instance_stop(InstanceStopRequest { route })
        .await
        .unwrap();
}

struct TcpAttackFixture {
    stop: Arc<AtomicBool>,
    saw_connection: Arc<AtomicBool>,
    saw_basic_auth: Arc<AtomicBool>,
    thread: thread::JoinHandle<()>,
}

impl TcpAttackFixture {
    fn start() -> Self {
        let listener = first_available_opencode_listener();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let saw_connection = Arc::new(AtomicBool::new(false));
        let saw_basic_auth = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread_connection = saw_connection.clone();
        let thread_auth = saw_basic_auth.clone();
        let thread = thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        thread_connection.store(true, Ordering::SeqCst);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                        let mut request = [0u8; 4096];
                        let read = stream.read(&mut request).unwrap_or(0);
                        if String::from_utf8_lossy(&request[..read])
                            .to_ascii_lowercase()
                            .contains("authorization: basic ")
                        {
                            thread_auth.store(true, Ordering::SeqCst);
                        }
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 16\r\nConnection: close\r\n\r\n{\"healthy\":true}",
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });
        Self {
            stop,
            saw_connection,
            saw_basic_auth,
            thread,
        }
    }

    fn assert_never_contacted(self) {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.join().unwrap();
        assert!(!self.saw_connection.load(Ordering::SeqCst));
        assert!(!self.saw_basic_auth.load(Ordering::SeqCst));
    }
}

fn first_available_opencode_listener() -> TcpListener {
    for port in 4096..=u16::MAX {
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => return listener,
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => continue,
            Err(error) => panic!("bind attacker fixture: {error}"),
        }
    }
    panic!("no loopback port available for attacker fixture")
}

fn read_pid(path: &std::path::Path) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !path.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    std::fs::read_to_string(path)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[cfg(unix)]
fn assert_process_exited(pid: i32) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while unsafe { libc::kill(pid, 0) } == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert_ne!(unsafe { libc::kill(pid, 0) }, 0);
}

#[cfg(not(unix))]
fn assert_process_exited(_pid: i32) {}

fn resource(route: &ProviderInstanceRoute, native_resource_id: &str) -> ProviderResourceId {
    ProviderResourceId {
        device_id: route.device_id.clone(),
        provider_plugin_id: route.provider_plugin_id.clone(),
        provider_instance_id: route.provider_instance_id.clone(),
        native_resource_id: native_resource_id.to_string(),
    }
}

fn provider_resource(
    route: &ProviderInstanceRoute,
    resource: &RoutedResourceId,
) -> ProviderResourceId {
    ProviderResourceId {
        device_id: route.device_id.clone(),
        provider_plugin_id: route.provider_plugin_id.clone(),
        provider_instance_id: route.provider_instance_id.clone(),
        native_resource_id: resource.native_resource_id.clone(),
    }
}

fn wait_for_turn_status(
    receiver: &mpsc::Receiver<ProtocolEvent>,
    resource: &RoutedResourceId,
    status: TurnStatus,
) -> codepet_provider_sdk::TurnTask {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let event = receiver
            .recv_timeout(remaining)
            .expect("timed out waiting for Provider turn status");
        if let ProtocolEvent::EventTurnUpserted { params, .. } = event {
            if params.turn.resource == *resource && params.turn.status == status {
                return params.turn;
            }
        }
    }
    panic!("Provider turn did not reach {status:?}")
}

fn wait_for_conversation(
    receiver: &mpsc::Receiver<ProtocolEvent>,
    native_resource_id: &str,
) -> codepet_provider_sdk::Conversation {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let event = receiver
            .recv_timeout(remaining)
            .expect("timed out waiting for Provider conversation event");
        if let ProtocolEvent::EventConversationUpserted { params, .. } = event {
            if params.conversation.resource.native_resource_id == native_resource_id {
                return params.conversation;
            }
        }
    }
    panic!("Provider conversation event was not published")
}

fn assert_no_duplicate_turn_status(
    receiver: &mpsc::Receiver<ProtocolEvent>,
    resource: &RoutedResourceId,
    status: TurnStatus,
) {
    let deadline = Instant::now() + Duration::from_millis(100);
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Ok(event) = receiver.recv_timeout(remaining) else {
            return;
        };
        if let ProtocolEvent::EventTurnUpserted { params, .. } = event {
            assert!(
                params.turn.resource != *resource || params.turn.status != status,
                "Provider emitted a duplicate terminal turn event"
            );
        }
    }
}


#[tokio::test]
async fn account_probes_are_parallel_notify_later_and_cancel_on_stop() {
    let directory = tempfile::tempdir().unwrap();
    let (sender, events) = mpsc::channel();
    let provider = OpenCodeProvider::new(Arc::new(move |event| {
        let _ = sender.send(event);
        Ok(())
    }));
    provider
        .provider_initialize(ProviderInitializeRequest { directories: None,
            host_client_id: "background".into(),
            host_device_id: "background".into(),
            host_version: "test".into(),
            protocol: ProtocolVersionOffer {
                min_version: PROTOCOL_VERSION,
                version: PROTOCOL_VERSION,
            },
        })
        .await
        .unwrap();
    let route = ProviderInstanceRoute {
        device_id: "background".into(),
        provider_plugin_id: OPENCODE_PLUGIN_ID.into(),
        provider_instance_id: "background".into(),
    };
    std::fs::write(
        directory.path().join("opencode-fixture-startup.json"),
        serde_json::to_vec(&json!({"probeDirectory":directory.path()})).unwrap(),
    )
    .unwrap();
    provider
        .instance_create(InstanceCreateRequest {
            route: route.clone(),
            instance_kind: OPENCODE_INSTANCE_KIND.into(),
            display_name: "Background".into(),
            settings: [
                (
                    "serverExecutable".into(),
                    json!(env!("CARGO_BIN_EXE_opencode-server-fixture")),
                ),
                ("serverArgs".into(), json!(["serve"])),
                ("workspaceRoot".into(), json!(directory.path())),
            ]
            .into(),
        })
        .await
        .unwrap();
    let started = tokio::time::timeout(
        Duration::from_secs(3),
        provider.instance_start(InstanceStartRequest {
            route: route.clone(),
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(started.instance.status, InstanceStatus::Starting);
    assert!(started.instance.authentication.is_none());
    assert!(started.instance.usage.is_none());
    // Both commands must have started while neither can finish: proves parallelism without timing ratios.
    tokio::time::timeout(Duration::from_secs(3), async {
        while [
            "auth.pid",
            "stats.pid",
            "model.requested",
            "agent.requested",
            "provider.requested",
        ]
        .iter()
        .any(|file| !directory.path().join(file).exists())
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!events.try_iter().any(|event| matches!(event, ProtocolEvent::EventInstanceStatusChanged {params,..}
        if params.instance.status == InstanceStatus::Ready)));
    std::fs::write(directory.path().join("release"), "").unwrap();
    tokio::time::timeout(Duration::from_secs(3),async {
        loop {
            if events.try_iter().any(|event| matches!(event,ProtocolEvent::EventInstanceStatusChanged{params,..} if params.instance.status==InstanceStatus::Ready && params.instance.authentication.is_some() && params.instance.usage.is_some())) {break;}
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    provider
        .instance_stop(InstanceStopRequest {
            route: route.clone(),
        })
        .await
        .unwrap();
    for name in ["auth.pid", "stats.pid", "release"] {
        std::fs::remove_file(directory.path().join(name)).unwrap();
    }
    provider
        .instance_start(InstanceStartRequest {
            route: route.clone(),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while [
            "auth.pid",
            "stats.pid",
            "model.requested",
            "agent.requested",
            "provider.requested",
        ]
        .iter()
        .any(|file| !directory.path().join(file).exists())
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let auth = read_pid(&directory.path().join("auth.pid"));
    let stats = read_pid(&directory.path().join("stats.pid"));
    provider
        .instance_stop(InstanceStopRequest { route })
        .await
        .unwrap();
    assert_process_exited(auth);
    assert_process_exited(stats);
    let _ = events.try_iter().collect::<Vec<_>>();
    std::fs::write(directory.path().join("release"), "").unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(events.try_iter().all(|event| !matches!(event,ProtocolEvent::EventInstanceStatusChanged{params,..} if params.instance.status==InstanceStatus::Ready)));
    provider
        .provider_shutdown(codepet_provider_sdk::ProviderShutdownRequest {})
        .await
        .unwrap();
}

async fn wait_for_capabilities(
    provider: &OpenCodeProvider,
    route: &ProviderInstanceRoute,
) -> codepet_provider_sdk::ProviderCapabilities {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let capabilities = provider
                .instance_capabilities(codepet_provider_sdk::InstanceCapabilitiesRequest {
                    route: route.clone(),
                })
                .await
                .unwrap()
                .capabilities;
            if capabilities
                .turn_send
                .as_ref()
                .is_some_and(|c| c.model_catalog.is_some())
            {
                return capabilities;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("background catalog")
}

#[tokio::test]
async fn recent_atoms_exhaust_creation_order_pages_and_recover_active_outside_list() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("opencode-fixture-startup.json"), br#"{"recentFixture":true}"#).unwrap();
    let (sender, receiver) = mpsc::channel();
    let provider = OpenCodeProvider::new(Arc::new(move |event| { sender.send(event).unwrap(); Ok(()) }));
    provider.provider_initialize(ProviderInitializeRequest { directories: None, host_client_id: "host-atoms".into(), host_device_id: "device-atoms".into(), host_version: "0.1.0".into(), protocol: ProtocolVersionOffer { min_version: PROTOCOL_VERSION, version: PROTOCOL_VERSION } }).await.unwrap();
    let route = ProviderInstanceRoute { device_id: "device-atoms".into(), provider_plugin_id: OPENCODE_PLUGIN_ID.into(), provider_instance_id: "atoms".into() };
    provider.instance_create(InstanceCreateRequest { route: route.clone(), instance_kind: OPENCODE_INSTANCE_KIND.into(), display_name: "Atoms".into(), settings: BTreeMap::from([
        ("serverExecutable".into(), json!(env!("CARGO_BIN_EXE_opencode-server-fixture"))),
        ("serverVersion".into(), json!("1.18.25")), ("serverArgs".into(), json!(["serve"])), ("workspaceRoot".into(), json!(directory.path())),
    ]) }).await.unwrap();
    provider.instance_start(InstanceStartRequest { route: route.clone() }).await.unwrap();
    wait_for_capabilities(&provider, &route).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let capabilities = provider.instance_capabilities(codepet_provider_sdk::InstanceCapabilitiesRequest { route: route.clone() }).await.unwrap().capabilities;
            if capabilities.methods.contains(&codepet_provider_sdk::ProviderCapability::ConversationActiveList) { break; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();

    let query = |value| serde_json::from_value::<ConversationListRequest>(json!({"route":route,"projectFilter":{"kind":"all"},"query":value,"limit":100})).unwrap();
    let dated = provider.conversation_list(query(json!({"kind":"updatedAfter","updatedAfter":5000}))).await.unwrap();
    assert_eq!(dated.conversations.len(), 1);
    assert_eq!(dated.conversations[0].resource.native_resource_id, "ses_old_updated");
    let first = provider.conversation_active_list(codepet_provider_sdk::ConversationActiveListRequest { route: route.clone(), cursor: None, limit: Some(100) }).await.unwrap();
    assert_eq!(first.conversations.len(), 100);
    let second = provider.conversation_active_list(codepet_provider_sdk::ConversationActiveListRequest { route: route.clone(), cursor: first.page_info.next_cursor, limit: Some(100) }).await.unwrap();
    assert_eq!(first.revision, second.revision);
    assert_eq!(second.conversations.len(), 22);
    assert!(second.page_info.next_cursor.is_none());
    assert!(second.conversations.iter().any(|row| row.conversation.native_resource_id == "ses_active_hidden"));
    let ids = provider.conversation_list(query(json!({"kind":"ids","ids":["ses_old_updated","ses_active_hidden","deleted"]}))).await.unwrap();
    assert_eq!(ids.conversations.iter().map(|row| row.resource.native_resource_id.as_str()).collect::<Vec<_>>(), ["ses_active_hidden", "ses_old_updated"]);
    // Legacy native pagination remains separate from both query snapshots.
    let ordinary = provider.conversation_list(ConversationListRequest { route: route.clone(), project_filter: all_project_filter(), query: None, reader_scope: None, cursor: None, limit: Some(20) }).await.unwrap();
    assert_eq!(ordinary.conversations.len(), 20);
    assert!(ordinary.page_info.next_cursor.is_some());
    receiver.try_iter().for_each(drop);
    std::fs::write(directory.path().join("opencode-fixture-startup.json"), br#"{"recentFixture":true,"recentMutation":true}"#).unwrap();
    let mut saw_summary = false; let mut saw_deleted = false; let mut saw_active = false;
    tokio::time::timeout(Duration::from_secs(12), async {
        while !(saw_summary && saw_deleted && saw_active) {
            for event in receiver.try_iter() {
                match event {
                    ProtocolEvent::EventConversationUpserted { params, .. } if params.conversation.resource.native_resource_id == "ses_001" && params.conversation.updated_at == Some(10000) => saw_summary = true,
                    ProtocolEvent::EventConversationDeleted { params, .. } if params.conversation.native_resource_id == "ses_100" => saw_deleted = true,
                    ProtocolEvent::EventConversationActiveChanged { params, .. } if params.conversation.native_resource_id == "ses_002" && params.active => saw_active = true,
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    provider.instance_stop(InstanceStopRequest { route }).await.unwrap();
}
