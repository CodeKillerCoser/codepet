use super::*;

impl Provider for OpenCodeProvider {
    fn notice_observe<'a>(&'a self,request:codepet_provider_sdk::NoticeObserveRequest)->codepet_provider_sdk::ProtocolFuture<'a,codepet_provider_sdk::NoticeObserveResponse>{Box::pin(async move{self.observation.observe(request.enabled).await})}

    fn provider_initialize<'a>(
        &'a self,
        request: ProviderInitializeRequest,
    ) -> ProtocolFuture<'a, ProviderInitializeResponse> {
        Box::pin(async move {
            let protocol = ProtocolVersionOffer { version: PROTOCOL_VERSION, min_version: codepet_provider_sdk::MIN_PROTOCOL_VERSION }
                .negotiate(&request.protocol)?;
            if request.host_client_id.trim().is_empty()
                || request.host_device_id.trim().is_empty()
                || request.host_version.trim().is_empty()
            {
                return Err(protocol_error(
                    "invalid_host_identity",
                    "Host client, device, and version must not be empty".to_string(),
                    false,
                ));
            }
            let mut state = lock(&self.state);
            if let Some(device_id) = state.host_device_id.as_ref() {
                if device_id != &request.host_device_id
                    || state.initialized_client_id.as_ref() != Some(&request.host_client_id)
                {
                    return Err(protocol_error(
                        "provider_already_initialized",
                        "Provider process is already bound to another Host identity".to_string(),
                        false,
                    ));
                }
            } else {
                state.host_device_id = Some(request.host_device_id);
                state.initialized_client_id = Some(request.host_client_id);
            }
            drop(state);
            self.data.initialize(request.directories.as_ref())?;
            self.scanner.set_selection_storage(self.data.clone());
            self.data.start_collection()?;
            eprintln!("provider.initialize completed; business storage configured={}", self.data.configured());
            self.scanner.start_cancellable("opencode", "opencode-ai", || discover_path_candidates("opencode"), inspect_runtime_candidate);
            Ok(ProviderInitializeResponse {
                protocol,
                plugin: Self::descriptor(),
            })
        })
    }

    fn usage_query<'a>(&'a self, request: codepet_provider_sdk::UsageQueryRequest) -> ProtocolFuture<'a, codepet_provider_sdk::UsageQueryResponse> {
        Box::pin(async move {
            let _runtime = self.instance(&request.route)?;
            let data=self.data.clone();
            let result=tokio::task::spawn_blocking(move || data.query_observed(&request.route.provider_instance_id, request.query)).await.map_err(|e|codepet_provider_data::error("usage_query_failed",e))??;
            Ok(codepet_provider_sdk::UsageQueryResponse { result })
        })
    }

    fn provider_describe<'a>(
        &'a self,
        _request: ProviderDescribeRequest,
    ) -> ProtocolFuture<'a, ProviderDescribeResponse> {
        Box::pin(async move {
            Ok(ProviderDescribeResponse {
                plugin: Self::descriptor(),
            })
        })
    }

    fn runtime_get_installed<'a>(&'a self, request: RuntimeGetInstalledRequest) -> ProtocolFuture<'a, RuntimeGetInstalledResponse> {
        Box::pin(async move {
            if request.refresh == Some(true) && self.scanner.snapshot().scanning != Some(true) {
                self.scanner.stop();
                self.scanner.start_cancellable("opencode", "opencode-ai", || discover_path_candidates("opencode"), inspect_runtime_candidate);
            }
            if request.refresh == Some(true) {
                let instances = lock(&self.state).instances.values().cloned().collect::<Vec<_>>();
                for instance in instances { instance.refresh_metadata(true); }
            }
            Ok(self.scanner.snapshot())
        })
    }
    fn runtime_select<'a>(&'a self, request: RuntimeSelectRequest) -> ProtocolFuture<'a, RuntimeSelectResponse> {
        Box::pin(async move {
            let mut candidate = request.candidate;
            candidate.executable_path = local_runtime::resolve_executable(std::path::Path::new(&candidate.executable_path), "opencode", "opencode-ai")
                .map_err(|error| protocol_error("invalid_runtime_selection", error, false))?.to_string_lossy().into_owned();
            let selected=self.scanner.select(&candidate)?;
            Ok(RuntimeSelectResponse {
                pending: selected.version.is_empty().then(|| RuntimeCandidate { executable_path: selected.executable_path.clone(), source: selected.source.clone() }),
                selected: (!selected.version.is_empty()).then_some(selected),
            })
        })
    }

    fn instance_create<'a>(
        &'a self,
        mut request: InstanceCreateRequest,
    ) -> ProtocolFuture<'a, InstanceCreateResponse> {
        Box::pin(async move {
            Self::descriptor().validate_instance_kind(&request.instance_kind)?;
            validate_route(&request.route)?;
            if request.display_name.trim().is_empty() {
                return Err(protocol_error(
                    "invalid_provider_instance",
                    "Provider instance display name must not be empty".to_string(),
                    false,
                ));
            }
            if std::env::var("CODEPET_RUNTIME_MIN_VERSION").is_ok_and(|value| !value.is_empty()) {
                if let Some(path) = request.settings.get("serverExecutable").and_then(Value::as_str) {
                    let runtime = self.scanner.inspect(RuntimeCandidate {
                        executable_path: path.to_string(),
                        source: codepet_provider_sdk::RuntimeCandidateSource::Configured,
                    }).await?;
                    if runtime.version.is_empty() {
                        return Err(protocol_error("runtime_scanning", "Runtime version validation is still in progress".into(), true));
                    }
                    local_runtime::require_compatible_runtime(&local_runtime::apply_runtime_requirement(runtime))?;
                }
            }
            let selected = if request.settings.contains_key("serverExecutable") { None } else {
                let inventory = self.scanner.snapshot();
                if inventory.scanning == Some(true) {
                    return Err(protocol_error("runtime_scanning", "Runtime discovery is still in progress".into(), true));
                }
                let installation = inventory.selected;
                Some(installation.ok_or_else(|| protocol_error("provider_unavailable", "OpenCode Provider did not find a local runtime".to_string(), true))?)
            };
            if let Some(selected) = selected.as_ref() {
                if selected.version.is_empty() {
                    return Err(protocol_error("runtime_scanning", "Runtime version validation is still in progress".into(), true));
                }
                local_runtime::require_compatible_runtime(&local_runtime::apply_runtime_requirement(selected.clone()))?;
                request.settings.insert("serverExecutable".to_string(), json!(selected.executable_path.clone()));
                request.settings.insert("serverVersion".to_string(), json!(selected.version.clone()));
            }
            let settings = decode_settings(request.settings.clone())?;
            let mut state = lock(&self.state);
            let host_device = state.host_device_id.as_deref().ok_or_else(|| {
                protocol_error(
                    "provider_not_initialized",
                    "Provider must be initialized before creating instances".to_string(),
                    false,
                )
            })?;
            if request.route.device_id != host_device {
                return Err(protocol_error(
                    "wrong_device_route",
                    "Provider instance targets a different Host device".to_string(),
                    false,
                ));
            }
            if let Some(existing) = state.instances.get(&request.route.provider_instance_id) {
                if existing.route != request.route
                    || existing.instance_kind != request.instance_kind
                    || existing.display_name != request.display_name
                    || existing.settings != settings
                {
                    return Err(protocol_error(
                        "provider_instance_conflict",
                        "Provider instance id was reused with different configuration".to_string(),
                        false,
                    ));
                }
                return Ok(InstanceCreateResponse {
                    instance: existing.snapshot(),
                });
            }
            let runtime = Arc::new(OpenCodeInstanceRuntime::new(
                request,
                settings,
                self.boot_id.clone(),
                self.events.clone(),
            ));
            let instance = runtime.snapshot();
            state
                .instances
                .insert(runtime.route.provider_instance_id.clone(), runtime.clone());
            Ok(InstanceCreateResponse { instance })
        })
    }

    fn instance_start<'a>(
        &'a self,
        request: InstanceStartRequest,
    ) -> ProtocolFuture<'a, InstanceStartResponse> {
        Box::pin(async move {
            let runtime = self.instance(&request.route)?;
            let (attempt, previous_status) = {
                let mut mutable = lock(&runtime.mutable);
                if matches!(mutable.status.clone(), InstanceStatus::Ready | InstanceStatus::Starting) {
                    drop(mutable);
                    return Ok(InstanceStartResponse { instance: runtime.snapshot() });
                }
                if mutable.status == InstanceStatus::Stopping {
                    return Err(protocol_error("provider_instance_starting", "OpenCode lifecycle transition is in progress".into(), true));
                }
                let previous = mutable.status.clone();
                mutable.status = InstanceStatus::Starting;
                mutable.generation_counter = mutable.generation_counter.saturating_add(1);
                (mutable.generation_counter, previous)
            };
            runtime.events.publish(ProtocolEvent::EventInstanceStatusChanged {
                jsonrpc: "2.0".into(), params: InstanceStatusChangedEvent {
                    instance: runtime.snapshot(), previous_status: Some(previous_status),
                },
            })?;
            let executable = runtime.settings.server_executable.clone();
            let version = runtime.settings.server_version.clone();
            let args = runtime.settings.server_args.clone();
            let working_directory = runtime
                .settings
                .workspace_root
                .clone()
                .or_else(default_server_working_directory);
            let generation = format!("{}:{attempt}", runtime.boot_id);
            let session_generation = generation.clone();
            let owner = runtime.clone();
            let session = tokio::task::spawn_blocking(move || {
                let session = OpenCodeServerSession::spawn_while_current(
                    &executable,
                    &args,
                    &version,
                    session_generation,
                    working_directory.as_deref(),
                    owner.settings.data_directory.as_deref(),
                    || owner.starting_is_current(attempt),
                )?;
                // Register before returning from the blocking task. Dropping the
                // awaiting future must not orphan a successfully spawned child.
                let mut mutable = lock(&owner.mutable);
                if mutable.status.clone() != InstanceStatus::Starting || mutable.generation_counter != attempt {
                    drop(mutable);
                    let _ = session.shutdown();
                    return Err(OpenCodeServerError::Protocol("Server startup cancelled".into()));
                }
                mutable.session = Some(session.clone());
                mutable.session_generation = Some(session.generation().to_string());
                Ok(session)
            })
            .await
            .map_err(provider_task_error)?;
            let session = match session {
                Ok(session) => session,
                Err(error) => {
                    let _ = runtime.set_start_status(attempt, InstanceStatus::Error);
                    return Err(OpenCodeProtocolMapper::error(error));
                }
            };
            let incoming = match session.subscribe() {
                Ok(incoming) => incoming,
                Err(error) => {
                    let _ = session.shutdown();
                    let _ = runtime.set_start_status(attempt, InstanceStatus::Error);
                    return Err(OpenCodeProtocolMapper::error(error));
                }
            };
            let generation = session.generation().to_string();
            {
                let mut mutable = lock(&runtime.mutable);
                if mutable.status.clone() != InstanceStatus::Starting || mutable.generation_counter != attempt {
                    drop(mutable);
                    let _ = session.shutdown();
                    return Err(protocol_error("provider_start_cancelled", "Server startup cancelled".into(), true));
                }
                *lock(&runtime.capabilities) = OpenCodeProtocolMapper::base_capabilities();
                mutable.session = Some(session.clone());
                mutable.session_generation = Some(generation.clone());
                mutable.sessions.clear();
                mutable.active_turns.clear();
                mutable.pending_native_inputs.clear();
                mutable.pending_approvals.clear();

            }
            let instance = runtime.snapshot();
            runtime.start_atomic_poll(generation.clone());
            runtime.start_event_forwarder(generation, incoming);
            runtime.refresh_metadata(false);
            Ok(InstanceStartResponse { instance })
        })
    }

    fn instance_stop<'a>(
        &'a self,
        request: InstanceStopRequest,
    ) -> ProtocolFuture<'a, InstanceStopResponse> {
        Box::pin(async move {
            let runtime = self.instance(&request.route)?;
            if matches!(runtime.status(), InstanceStatus::Created | InstanceStatus::Stopped) {
                return Ok(InstanceStopResponse {
                    instance: runtime.set_status(InstanceStatus::Stopped)?,
                });
            }
            runtime.set_status(InstanceStatus::Stopping)?;
            let session = {
                let mut mutable = lock(&runtime.mutable);
                mutable.generation_counter = mutable.generation_counter.saturating_add(1);
                mutable.session_generation = None;
                mutable.atomic_facts_ready = false;
                if let Some(task) = mutable.atomic_task.take() { task.abort(); }
                mutable.active_turns.clear();
                mutable.pending_native_inputs.clear();
                mutable.pending_approvals.clear();
                mutable.session.take()
            };
            if let Some(session) = session {
                tokio::task::spawn_blocking(move || session.shutdown())
                    .await
                    .map_err(provider_task_error)?
                    .map_err(OpenCodeProtocolMapper::error)?;
            }
            Ok(InstanceStopResponse {
                instance: runtime.set_status(InstanceStatus::Stopped)?,
            })
        })
    }

    fn instance_destroy<'a>(
        &'a self,
        request: InstanceDestroyRequest,
    ) -> ProtocolFuture<'a, InstanceDestroyResponse> {
        Box::pin(async move {
            let runtime = self.instance(&request.route)?;
            if matches!(
                runtime.status(),
                InstanceStatus::Ready | InstanceStatus::Starting | InstanceStatus::Stopping
            ) {
                return Err(protocol_error(
                    "provider_instance_running",
                    "Stop the OpenCode Provider instance before destroying it".to_string(),
                    false,
                ));
            }
            lock(&self.state)
                .instances
                .remove(&request.route.provider_instance_id);
            Ok(InstanceDestroyResponse { destroyed: true })
        })
    }

    fn instance_capabilities<'a>(
        &'a self,
        request: InstanceCapabilitiesRequest,
    ) -> ProtocolFuture<'a, InstanceCapabilitiesResponse> {
        Box::pin(async move {
            let runtime = self.instance(&request.route)?;
            let capabilities = runtime.snapshot().capabilities;
            Ok(InstanceCapabilitiesResponse {
                capabilities,
            })
        })
    }

    fn conversation_active_list<'a>(&'a self, request: codepet_provider_sdk::ConversationActiveListRequest) -> ProtocolFuture<'a, codepet_provider_sdk::ConversationActiveListResponse> {
        Box::pin(async move {
            let runtime = self.instance(&request.route)?;
            if !lock(&runtime.mutable).atomic_facts_ready { return Err(protocol_error("unsupported", "complete native activity observation is not ready".into(), true)); }
            let generation = runtime.query_generation()?;
            if let Some(page) = runtime.atoms.active_cached(&generation, &request)? { return Ok(page); }
            let event_epoch = runtime.atoms.event_epoch();
            let rows = self.complete_conversation_summaries(&request.route).await?;
            if generation != runtime.query_generation()? || event_epoch != runtime.atoms.event_epoch() { return Err(conversation_atoms::generation_changed()); }
            runtime.atoms.active(&generation, &request, rows)
        })
    }

    fn conversation_unread_list<'a>(&'a self, request: codepet_provider_sdk::ConversationUnreadListRequest) -> ProtocolFuture<'a, codepet_provider_sdk::ConversationUnreadListResponse> {
        Box::pin(async move {
            let runtime = self.instance(&request.route)?;
            runtime.atoms.unread(&runtime.query_generation()?, &request)
        })
    }

    fn conversation_mark_read<'a>(&'a self, request: codepet_provider_sdk::ConversationMarkReadRequest) -> ProtocolFuture<'a, codepet_provider_sdk::ConversationMarkReadResponse> {
        Box::pin(async move {
            let runtime = self.instance(&conversation_atoms::resource_route(&request.conversation))?;
            runtime.query_generation()?;
            runtime.atoms.mark_read(&request, runtime.events.as_ref())
        })
    }

    fn conversation_list<'a>(
        &'a self,
        request: ConversationListRequest,
    ) -> ProtocolFuture<'a, ConversationListResponse> {
        Box::pin(async move {
            if request.query.is_some() {
                let runtime = self.instance(&request.route)?;
                let generation = runtime.query_generation()?;
                if let Some(page) = runtime.atoms.list_cached(&generation, &request)? { return Ok(page); }
                let event_epoch = runtime.atoms.event_epoch();
                let mut rows = self.complete_conversation_summaries(&request.route).await?;
                if let Some(codepet_provider_sdk::ConversationListQuery::ConversationIdsQuery(query)) = &request.query {
                    self.complete_requested_summaries(&request.route, &query.ids, &mut rows).await?;
                }
                if generation != runtime.query_generation()? || event_epoch != runtime.atoms.event_epoch() { return Err(conversation_atoms::generation_changed()); }
                return runtime.atoms.list(&generation, &request, rows);
            }
            if let Some(scope) = request.reader_scope.clone() {
                let mut native_request = request;
                native_request.reader_scope = None;
                let mut response = self.conversation_list(native_request).await?;
                codepet_provider_data::conversation_state::SharedConversationStateStore::from_env()?.decorate_many(&scope, &mut response.conversations)?;
                return Ok(response);
            }

            if request.limit == Some(0) {
                return Err(protocol_error(
                    "invalid_request",
                    "conversation list limit must be greater than zero".to_string(),
                    false,
                ));
            }
            let runtime = self.instance(&request.route)?;
            let session = runtime.ready_session()?;
            let client = session.client();
            let cursor = request.cursor;
            let limit = request.limit;
            let (page, active) = tokio::task::spawn_blocking(move || {
                let page = client.list_sessions(cursor.as_deref(), limit)?;
                let active = client.active_sessions()?;
                Ok::<_, OpenCodeServerError>((page, active))
            })
            .await
            .map_err(provider_task_error)?
            .map_err(OpenCodeProtocolMapper::error)?;
            for session in page.data.iter() {
                validate_opencode_session(session)?;
            }
            if active.keys().any(|session_id| session_id.trim().is_empty()) {
                return Err(protocol_error(
                    "opencode_protocol_error",
                    "OpenCode active session map contains an empty session id".to_string(),
                    false,
                ));
            }
            let conversations = {
                let mut mutable = lock(&runtime.mutable);
                for session in page.data.iter() {
                    mutable.sessions.insert(session.id.clone(), session.clone());
                }
                page.data
                    .iter()
                    .map(|session| {
                        let turn = mutable
                            .active_turns
                            .get(&session.id)
                            .map(|active| active.turn.clone());
                        let waiting = has_pending_approval(
                            &mutable.pending_approvals,
                            &session.id,
                        );
                        runtime.mapper.conversation(
                            session,
                            active.contains_key(&session.id),
                            turn,
                            waiting,
                        )
                    })
                    .collect::<Vec<_>>()
            };
            Ok(ConversationListResponse {
                conversations,
                page_info: PageInfo {
                    next_cursor: page.cursor.next,
                },
            })
        })
    }

    fn conversation_get<'a>(
        &'a self,
        request: ConversationGetRequest,
    ) -> ProtocolFuture<'a, ConversationGetResponse> {
        Box::pin(async move {
            let runtime = self.resource_instance(&request.conversation)?;
            let conversation_id = request.conversation.native_resource_id;
            let cursor = request.cursor;
            let limit = conversation_get_limit(request.limit)?;
            let session = runtime.ready_session()?;
            let client = session.client();
            let requested_id = conversation_id.clone();
            let (session, active, message_page) = tokio::task::spawn_blocking(move || {
                let session = client.get_session(&requested_id)?;
                let active = client.active_sessions()?.contains_key(&requested_id);
                let page = client.list_messages(&requested_id, cursor.as_deref(), limit)?;
                validate_conversation_message_page(&page, cursor.as_deref(), limit)?;
                Ok::<_, OpenCodeServerError>((session, active, page))
            })
            .await
            .map_err(provider_task_error)?
            .map_err(OpenCodeProtocolMapper::error)?;
            if session.id != conversation_id {
                return Err(protocol_error(
                    "opencode_protocol_error",
                    "OpenCode session response id does not match the requested id".to_string(),
                    false,
                ));
            }
            validate_opencode_session(&session)?;
            let conversation = {
                let mut mutable = lock(&runtime.mutable);
                mutable.sessions.insert(session.id.clone(), session.clone());
                let turn = mutable
                    .active_turns
                    .get(&session.id)
                    .map(|active| active.turn.clone());
                let waiting = has_pending_approval(&mutable.pending_approvals, &session.id);
                runtime
                    .mapper
                    .conversation(&session, active, turn, waiting)
            };
            let items = runtime
                .mapper
                .conversation_items(&conversation.resource, &message_page.data);
            Ok(ConversationGetResponse {
                conversation,
                items,
                page_info: Some(PageInfo {
                    next_cursor: message_page.cursor.next,
                }),
            })
        })
    }

    fn conversation_release_interaction<'a>(&'a self, _request: codepet_provider_sdk::ConversationReleaseInteractionRequest)
        -> ProtocolFuture<'a, codepet_provider_sdk::ConversationReleaseInteractionResponse> {
        Box::pin(async { Err(protocol_error("capability_unsupported", "Immediate interaction release is only supported by Codex".into(), false)) })
    }

    fn conversation_acquire_interaction<'a>(
        &'a self,
        request: ConversationAcquireInteractionRequest,
    ) -> ProtocolFuture<'a, ConversationAcquireInteractionResponse> {
        Box::pin(async move {
            if request.force.unwrap_or(false) {
                return Err(protocol_error("capability_unsupported", "Forced desktop takeover is only supported by Codex".to_string(), false));
            }
            self.resource_instance(&request.conversation)?;
            Ok(ConversationAcquireInteractionResponse {
                selection: TurnSelection {
                    access_mode_id: None,
                    reasoning_effort_id: None,
                    model: None,
                },
                lease_expires_at: None,
            })
        })
    }

    fn conversation_create<'a>(
        &'a self,
        request: ConversationCreateRequest,
    ) -> ProtocolFuture<'a, ConversationCreateResponse> {
        Box::pin(async move {
            if request.project.is_some() {
                return Err(capability_unsupported(
                    "OpenCode Provider does not support project-owned conversations",
                ));
            }
            if request.title.is_some() {
                return Err(capability_unsupported(
                    "OpenCode V2 session.create does not support setting a title",
                ));
            }
            if request.extension.is_some() {
                return Err(capability_unsupported(
                    "OpenCode Provider does not define conversation.create extensions",
                ));
            }
            if request.workspace_mode.as_deref().unwrap_or("main") != "main" {
                return Err(protocol_error(
                    "unsupported_workspace_mode",
                    "OpenCode Provider only supports main workspace mode".to_string(),
                    false,
                ));
            }
            let runtime = self.instance(&request.route)?;
            let (agent, model) = resolve_create_selection(
                &lock(&runtime.capabilities), &request.permission_level,
                request.model, request.reasoning_effort,
            )?;
            let workspace_root = request
                .workspace_root
                .map(PathBuf::from)
                .or_else(|| runtime.settings.workspace_root.clone())
                .ok_or_else(|| {
                    protocol_error(
                        "workspace_required",
                        "OpenCode session.create requires an absolute workspaceRoot".to_string(),
                        false,
                    )
                })?;
            let workspace_root = ensure_opencode_workspace(workspace_root)?;
            let directory = workspace_root.to_string_lossy().to_string();
            let session = runtime.ready_session()?;
            let client = session.client();
            let created = tokio::task::spawn_blocking(move || {
                client.create_session(&OpenCodeSessionCreate {
                    agent,
                    model,
                    location: OpenCodeLocationRef {
                        directory,
                        workspace_id: None,
                    },
                })
            })
            .await
            .map_err(provider_task_error)?
            .map_err(OpenCodeProtocolMapper::error)?;
            validate_opencode_session(&created)?;
            let conversation = runtime
                .mapper
                .conversation(&created, false, None, false);
            lock(&runtime.mutable)
                .sessions
                .insert(created.id.clone(), created);
            runtime
                .events
                .publish(ProtocolEvent::EventConversationUpserted {
                    jsonrpc: "2.0".to_string(),
                    params: ConversationUpsertedEvent {
                        conversation: conversation.clone(),
                    },
                })?;
            Ok(ConversationCreateResponse { conversation })
        })
    }

    fn turn_start<'a>(
        &'a self,
        request: TurnStartRequest,
    ) -> ProtocolFuture<'a, TurnStartResponse> {
        Box::pin(async move {
            if request.input.text.is_empty() {
                return Err(protocol_error(
                    "invalid_request",
                    "turn.start message must not be empty".to_string(),
                    false,
                ));
            }
            let runtime = self.resource_instance(&request.conversation)?;
            let base_revision = lock(&runtime.capabilities).revision.clone();
            if request.capability_revision != base_revision && request.capability_revision != runtime.snapshot().capabilities.revision {
                return Err(protocol_error(
                    "stale_capability_revision",
                    "turn.start capabilityRevision no longer matches the Provider instance"
                        .to_string(),
                    true,
                ));
            }
            let requested_selection = request.selection;
            let input_text = request.input.text;
            let client_request_id = request.client_request_id;
            let conversation_resource = runtime
                .mapper
                .resource(request.conversation.native_resource_id.clone());
            let conversation_id = request.conversation.native_resource_id;
            let session = runtime.ready_session()?;
            let generation = session.generation().to_string();
            let client = session.client();
            let active_client = client.clone();
            let active_conversation_id = conversation_id.clone();
            let server_active = tokio::task::spawn_blocking(move || {
                active_client
                    .active_sessions()
                    .map(|active| active.contains_key(&active_conversation_id))
            })
            .await
            .map_err(provider_task_error)?
            .map_err(OpenCodeProtocolMapper::error)?;
            if server_active {
                return Err(protocol_error(
                    "turn_already_active",
                    "OpenCode session already has active execution".to_string(),
                    false,
                ));
            }
            let configuration_client = client.clone();
            let configuration_conversation_id = conversation_id.clone();
            let current_session = tokio::task::spawn_blocking(move || {
                configuration_client.get_session(&configuration_conversation_id)
            })
            .await
            .map_err(provider_task_error)?
            .map_err(OpenCodeProtocolMapper::error)?;
            let effective_selection = resolve_opencode_selection(
                &lock(&runtime.capabilities),
                requested_selection,
                &current_session,
            )?;
            let selected_agent = effective_selection
                .access_mode_id
                .clone()
                .ok_or_else(|| protocol_error(
                    "provider_capability_invalid",
                    "OpenCode access mode has no selection".to_string(),
                    false,
                ))?;
            let selected_model = selected_opencode_model(&effective_selection)?;
            let switch_client = client.clone();
            let switch_conversation_id = conversation_id.clone();
            let configured_session = tokio::task::spawn_blocking(move || {
                let mut configured = current_session;
                if configured.agent.as_deref() != Some(selected_agent.as_str()) {
                    switch_client.switch_agent(
                        &switch_conversation_id,
                        selected_agent.clone(),
                    )?;
                    configured.agent = Some(selected_agent);
                }
                if configured.model.as_ref() != Some(&selected_model) {
                    switch_client.switch_model(
                        &switch_conversation_id,
                        selected_model.clone(),
                    )?;
                    configured.model = Some(selected_model);
                }
                Ok::<_, OpenCodeServerError>(configured)
            })
            .await
            .map_err(provider_task_error)?
            .map_err(OpenCodeProtocolMapper::error)?;
            let (epoch, turn_resource_id, message_id) = {
                let mut mutable = lock(&runtime.mutable);
                if mutable.session_generation.as_deref() != Some(generation.as_str()) {
                    return Err(protocol_error(
                        "provider_unavailable",
                        "OpenCode Server session changed while starting a turn".to_string(),
                        true,
                    ));
                }
                if mutable.active_turns.contains_key(&conversation_id) {
                    return Err(protocol_error(
                        "turn_already_active",
                        "OpenCode session already has active execution".to_string(),
                        false,
                    ));
                }
                mutable
                    .sessions
                    .insert(conversation_id.clone(), configured_session);
                mutable.next_turn_epoch = mutable.next_turn_epoch.saturating_add(1);
                let epoch = mutable.next_turn_epoch;
                let turn_resource_id = turn_resource_id(
                    &generation,
                    epoch,
                    &conversation_id,
                    &client_request_id,
                );
                let message_id = message_id(
                    "start",
                    &generation,
                    epoch,
                    &conversation_id,
                    &client_request_id,
                );
                let provisional = runtime.mapper.turn(
                    &conversation_id,
                    &turn_resource_id,
                    TurnStatus::Queued,
                    None,
                    None,
                    None,
                );
                mutable.active_turns.insert(
                    conversation_id.clone(),
                    ActiveTurnState {
                        epoch,
                        turn: provisional.clone(),
                        interrupted: Arc::default(),
                        prompt_message_id: message_id.clone(),
                        assistant_message_id: None,
                        wait_started: false,
                        wait_confirmed: false,
                        latest_step_ended_at: None,
                    },
                );
                (epoch, turn_resource_id, message_id)
            };
            let native_conversation_id = conversation_id.clone();
            let sent_message_id = message_id.clone();
            let sent_text = input_text.clone();
            let admission = tokio::task::spawn_blocking(move || {
                client.prompt(
                    &native_conversation_id,
                    &OpenCodePromptRequest {
                        id: sent_message_id,
                        prompt: OpenCodePrompt {
                            text: sent_text,
                        },
                        delivery: OpenCodeDelivery::Queue,
                    },
                )
            })
            .await
            .map_err(provider_task_error)?;
            let admission = match admission {
                Ok(admission) => admission,
                Err(error) => {
                    let mut mutable = lock(&runtime.mutable);
                    if mutable.active_turns.get(&conversation_id).is_some_and(|active| {
                        active.epoch == epoch
                            && active.turn.resource.native_resource_id == turn_resource_id
                    }) {
                        mutable.active_turns.remove(&conversation_id);
                    }
                    return Err(OpenCodeProtocolMapper::error(error));
                }
            };
            if let Err(error) = validate_admission(
                &admission,
                &conversation_id,
                &message_id,
                "queue",
            ) {
                let mut mutable = lock(&runtime.mutable);
                if mutable.active_turns.get(&conversation_id).is_some_and(|active| {
                    active.epoch == epoch
                        && active.turn.resource.native_resource_id == turn_resource_id
                }) {
                    mutable.active_turns.remove(&conversation_id);
                }
                return Err(error);
            }
            let turn = {
                let mut mutable = lock(&runtime.mutable);
                let active = mutable
                    .active_turns
                    .get_mut(&conversation_id)
                    .filter(|active| {
                        active.epoch == epoch
                            && active.turn.resource.native_resource_id == turn_resource_id
                            && active.prompt_message_id == message_id
                    })
                    .ok_or_else(|| {
                        protocol_error(
                            "turn_not_active",
                            "OpenCode turn completed while the prompt response was in flight"
                                .to_string(),
                            false,
                        )
                    })?;
                active.turn.updated_at = Some(
                    active
                        .turn
                        .updated_at
                        .unwrap_or(0)
                        .max(admission.time_created),
                );
                active.turn.clone()
            };
            let user_item = runtime.mapper.user_message_item(
                &conversation_resource,
                &turn,
                message_id,
                input_text,
            );
            Ok(TurnStartResponse {
                accepted: true,
                turn,
                user_item: Some(user_item),
                effective_selection,
            })
        })
    }

    fn turn_steer<'a>(
        &'a self,
        request: TurnSteerRequest,
    ) -> ProtocolFuture<'a, TurnSteerResponse> {
        Box::pin(async move {
            validate_same_resource_route(&request.conversation, &request.turn)?;
            if request.message.is_empty() {
                return Err(protocol_error(
                    "invalid_request",
                    "turn.steer message must not be empty".to_string(),
                    false,
                ));
            }
            let runtime = self.resource_instance(&request.conversation)?;
            let conversation_id = request.conversation.native_resource_id;
            let expected_active = {
                let mutable = lock(&runtime.mutable);
                mutable.active_turns.get(&conversation_id).cloned()
            }
            .ok_or_else(|| {
                protocol_error(
                    "turn_not_active",
                    "OpenCode session has no active Provider turn to steer".to_string(),
                    false,
                )
            })?;
            if expected_active.turn.resource.native_resource_id
                != request.turn.native_resource_id
            {
                return Err(protocol_error(
                    "stale_turn",
                    "turn.steer targets a stale OpenCode Provider turn".to_string(),
                    false,
                ));
            }
            let session = runtime.ready_session()?;
            let generation = session.generation().to_string();
            let client = session.client();
            let message_id = message_id(
                "steer",
                &generation,
                expected_active.epoch,
                &conversation_id,
                &request.client_message_id,
            );
            let native_conversation_id = conversation_id.clone();
            let sent_message_id = message_id.clone();
            let admission = tokio::task::spawn_blocking(move || {
                client.prompt(
                    &native_conversation_id,
                    &OpenCodePromptRequest {
                        id: sent_message_id,
                        prompt: OpenCodePrompt {
                            text: request.message,
                        },
                        delivery: OpenCodeDelivery::Steer,
                    },
                )
            })
            .await
            .map_err(provider_task_error)?
            .map_err(OpenCodeProtocolMapper::error)?;
            validate_admission(&admission, &conversation_id, &message_id, "steer")?;
            let turn = {
                let mut mutable = lock(&runtime.mutable);
                let active = mutable
                    .active_turns
                    .get_mut(&conversation_id)
                    .filter(|active| {
                        active.epoch == expected_active.epoch
                            && active.turn.resource.native_resource_id
                                == request.turn.native_resource_id
                    })
                    .ok_or_else(|| {
                        protocol_error(
                            "turn_not_active",
                            "OpenCode turn completed while the steer request was in flight"
                                .to_string(),
                            false,
                        )
                    })?;
                active.turn.updated_at = Some(
                    active
                        .turn
                        .updated_at
                        .unwrap_or(0)
                        .max(admission.time_created),
                );
                active.turn.clone()
            };
            Ok(TurnSteerResponse { turn })
        })
    }

    fn turn_interrupt<'a>(
        &'a self,
        request: TurnInterruptRequest,
    ) -> ProtocolFuture<'a, TurnInterruptResponse> {
        Box::pin(async move {
            validate_same_resource_route(&request.conversation, &request.turn)?;
            let runtime = self.resource_instance(&request.conversation)?;
            let conversation_id = request.conversation.native_resource_id;
            let active = lock(&runtime.mutable)
                .active_turns
                .get(&conversation_id)
                .cloned()
                .ok_or_else(|| {
                    protocol_error(
                        "turn_not_active",
                        "OpenCode session has no active Provider turn to interrupt".to_string(),
                        false,
                    )
                })?;
            if active.turn.resource.native_resource_id != request.turn.native_resource_id {
                return Err(protocol_error(
                    "stale_turn",
                    "turn.interrupt targets a stale OpenCode Provider turn".to_string(),
                    false,
                ));
            }
            let session = runtime.ready_session()?;
            let client = session.client();
            let native_conversation_id = conversation_id.clone();
            let interrupt_state = Arc::clone(&active.interrupted);
            let interrupted = tokio::task::spawn_blocking(move || {
                let pending = PendingInterrupt::new(&interrupt_state);
                let stopped = client.interrupt(&native_conversation_id)?;
                Ok::<_, OpenCodeServerError>((stopped, pending))
            })
            .await
            .map_err(provider_task_error)?
            .map_err(OpenCodeProtocolMapper::error)?;
            let (stopped, _pending) = interrupted;
            if stopped {
                for event in runtime.finish_turn(&conversation_id, &request.turn.native_resource_id,
                        active.epoch, TurnStatus::Interrupted, Some(now_ms()), None) {
                    runtime.events.publish(event)?;
                }
            }
            let mutable = lock(&runtime.mutable);
            // A durable aborted event can finish the turn before HTTP returns.
            // Share that exact receipt with this request, scoped to its epoch.
            let turn = active.interrupted.completed.get().cloned().or_else(|| {
                mutable.active_turns.get(&conversation_id)
                    .filter(|current| current.epoch == active.epoch)
                    .map(|current| current.turn.clone())
            }).ok_or_else(|| protocol_error("turn_not_active",
                "OpenCode turn completed while the interrupt request was in flight".into(), false))?;
            Ok(TurnInterruptResponse { turn })
        })
    }

    fn approval_resolve<'a>(
        &'a self,
        request: ApprovalResolveRequest,
    ) -> ProtocolFuture<'a, ApprovalResolveResponse> {
        Box::pin(async move {
            let runtime = self.resource_instance(&request.approval)?;
            let native_approval_id = request.approval.native_resource_id.clone();
            let pending = lock(&runtime.mutable)
                .pending_approvals
                .remove(&native_approval_id)
                .ok_or_else(|| {
                    protocol_error(
                        "approval_not_found",
                        format!(
                            "approval {native_approval_id} is not pending in this Provider instance"
                        ),
                        false,
                    )
                })?;
            if pending.approval.resource.native_resource_id
                != request.approval.native_resource_id
            {
                return Err(protocol_error(
                    "stale_approval_session",
                    "approval route does not match the pending OpenCode permission".to_string(),
                    false,
                ));
            }
            let session = runtime.ready_session()?;
            if pending.session_generation != session.generation() {
                return Err(protocol_error(
                    "stale_approval_session",
                    "approval belongs to a previous OpenCode Server session".to_string(),
                    false,
                ));
            }
            let reply = match request.decision {
                ApprovalDecision::Approve => OpenCodePermissionReply::Once,
                ApprovalDecision::Deny => OpenCodePermissionReply::Reject,
                ApprovalDecision::Unrecognized(_) => return Err(protocol_error("unsupported_approval_decision", "Unknown approval decision".into(), false)),
            };
            let client = session.client();
            let session_id = pending.session_id.clone();
            let request_id = pending.request_id.clone();
            let reply_result = tokio::task::spawn_blocking(move || {
                client.reply_permission(&session_id, &request_id, reply)
            })
            .await
            .map_err(provider_task_error)?;
            if let Err(error) = reply_result {
                let mut mutable = lock(&runtime.mutable);
                if mutable.session_generation.as_deref() == Some(pending.session_generation.as_str()) {
                    mutable
                        .pending_approvals
                        .entry(native_approval_id)
                        .or_insert(pending);
                }
                return Err(OpenCodeProtocolMapper::error(error));
            }
            let (approval, event) = runtime.mapper.resolve_approval(
                pending.approval,
                request.decision,
                Some(now_ms()),
            );
            let turn = {
                let mut mutable = lock(&runtime.mutable);
                let still_waiting = has_pending_approval(
                    &mutable.pending_approvals,
                    &pending.session_id,
                );
                mutable.active_turns.get_mut(&pending.session_id).map(|active| {
                    if !still_waiting {
                        active.turn.status = TurnStatus::Running;
                    }
                    if approval.resolved_at.is_some() {
                        active.turn.updated_at = approval.resolved_at;
                    }
                    active.turn.clone()
                })
            };
            runtime.events.publish(event)?;
            if let Some(turn) = turn {
                runtime.events.publish(runtime.mapper.turn_event(turn))?;
            }
            Ok(ApprovalResolveResponse { approval })
        })
    }

    fn provider_shutdown<'a>(
        &'a self,
        _request: ProviderShutdownRequest,
    ) -> ProtocolFuture<'a, ProviderShutdownResponse> {
        Box::pin(async move {
            self.scanner.stop();
            self.observation.shutdown().await;
            if self.shutdown.swap(true, Ordering::SeqCst) {
                return Ok(ProviderShutdownResponse { accepted: true });
            }
            let instances = lock(&self.state)
                .instances
                .values()
                .cloned()
                .collect::<Vec<_>>();
            let mut cleanup_error = None;
            for runtime in instances {
                let session = {
                    let mut mutable = lock(&runtime.mutable);
                    OpenCodeInstanceRuntime::cancel_metadata(&mut mutable);
                    mutable.status = InstanceStatus::Stopping;
                    mutable.generation_counter = mutable.generation_counter.saturating_add(1);
                    mutable.session_generation = None;
                mutable.atomic_facts_ready = false;
                if let Some(task) = mutable.atomic_task.take() { task.abort(); }
                    mutable.active_turns.clear();
                mutable.pending_native_inputs.clear();
                    mutable.pending_approvals.clear();
                    mutable.session.take()
                };
                if let Some(session) = session {
                    let result = match tokio::task::spawn_blocking(move || session.shutdown()).await {
                        Ok(result) => result.map_err(OpenCodeProtocolMapper::error),
                        Err(error) => Err(provider_task_error(error)),
                    };
                    if cleanup_error.is_none() {
                        cleanup_error = result.err();
                    }
                }
                lock(&runtime.mutable).status = InstanceStatus::Stopped;
            }
            if let Some(error) = cleanup_error {
                Err(error)
            } else {
                Ok(ProviderShutdownResponse { accepted: true })
            }
        })
    }
}
