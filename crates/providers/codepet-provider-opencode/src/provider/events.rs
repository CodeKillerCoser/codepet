use super::*;

impl OpenCodeInstanceRuntime {
    pub(super) fn map_event(
        self: &Arc<Self>,
        generation: &str,
        event: OpenCodeEvent,
    ) -> Result<Vec<ProtocolEvent>, ProtocolError> {
        match event.kind.as_str() {
            "model.updated" | "provider.updated" | "agent.updated" | "config.updated"
            | "models-dev.refreshed" | "credential.updated" | "credential.switched"
            | "integration.updated" | "plugin.updated" => {
                let mutable = lock(&self.mutable);
                if mutable.session_generation.as_deref() == Some(generation) {
                    if let Some(refresh) = &mutable.catalog_refresh { refresh.send_replace(()); }
                }
                Ok(Vec::new())
            }

            "session.next.prompted" => {
                // 1.x's prompted event, not prompt.admitted, is the durable
                // boundary that appends the user message to native history.
                let data: NativePrompted = decode_event(&event)?;
                let turn = lock(&self.mutable).active_turns.get(&data.session_id)
                    .map(|a| a.turn.clone());
                let conversation = self.mapper.resource(data.session_id);
                let item = turn.map(|turn| self.mapper.user_message_item(
                    &conversation, &turn, data.message_id, data.prompt.text));
                Ok(vec![ProtocolEvent::EventConversationItemUpserted {
                    jsonrpc: "2.0".into(),
                    params: codepet_provider_sdk::ConversationItemUpsertedEvent {
                        conversation: Some(conversation), update_id: Some(event.id), item,
                    },
                }])
            }
            "session.inbox.enqueued" => {
                let data: NativeInboxEnqueued = decode_event(&event)?;
                if data.item.kind == "user" {
                    let text = data.item.payload.get("text").and_then(Value::as_str)
                        .ok_or_else(|| event_shape_error(&event, "user inbox payload has no text"))?;
                    let mut mutable = lock(&self.mutable);
                    if mutable.pending_native_inputs.len() >= 1024 {
                        return Err(event_shape_error(&event, "pending native input limit exceeded"));
                    }
                    mutable.pending_native_inputs.insert((data.session_id, data.inbox_id), text.to_string());
                }
                Ok(Vec::new())
            }
            "session.inbox.cancelled" | "session.inbox.delivered" => {
                let data: NativeInboxRef = decode_event(&event)?;
                let mut mutable = lock(&self.mutable);
                let text = mutable.pending_native_inputs.remove(&(data.session_id.clone(), data.inbox_id.clone()));
                if event.kind == "session.inbox.cancelled" { return Ok(Vec::new()); }
                let turn = mutable.active_turns.get(&data.session_id).map(|a| a.turn.clone());
                drop(mutable);
                let conversation = self.mapper.resource(data.session_id);
                let item = match (text, turn) {
                    (Some(text), Some(turn)) => Some(self.mapper.user_message_item(
                        &conversation, &turn, data.inbox_id, text)),
                    // A delivered item outside an owned turn, or one admitted
                    // before subscription, invalidates history without inventing
                    // its text or native turn identity.
                    _ => None,
                };
                Ok(vec![ProtocolEvent::EventConversationItemUpserted {
                    jsonrpc: "2.0".into(),
                    params: codepet_provider_sdk::ConversationItemUpsertedEvent {
                        conversation: Some(conversation), update_id: Some(event.id), item,
                    },
                }])
            }
            "session.next.prompt.admitted" => {
                let data: OpenCodePromptAdmittedEventData = decode_event(&event)?;
                if data.delivery != "queue" && data.delivery != "steer" {
                    return Err(event_shape_error(&event, "unknown prompt delivery"));
                }
                if data.delivery == "steer" {
                    return Ok(Vec::new());
                }
                let turn = {
                    let mut mutable = lock(&self.mutable);
                    let Some(active) = mutable.active_turns.get_mut(&data.session_id) else {
                        return Ok(Vec::new());
                    };
                    if active.prompt_message_id != data.message_id {
                        return Ok(Vec::new());
                    }
                    active.turn.updated_at = Some(data.timestamp);
                    active.turn.clone()
                };
                Ok(vec![self.mapper.turn_event(turn)])
            }
            "session.next.step.started" => {
                let data: OpenCodeStepStartedEventData = decode_event(&event)?;
                let turn = {
                    let mut mutable = lock(&self.mutable);
                    let Some(active) = mutable.active_turns.get_mut(&data.session_id) else {
                        return Ok(Vec::new());
                    };
                    if active
                        .assistant_message_id
                        .as_ref()
                        .is_some_and(|assistant| assistant != &data.assistant_message_id)
                    {
                        return Ok(Vec::new());
                    }
                    active.assistant_message_id = Some(data.assistant_message_id);
                    active.turn.status = TurnStatus::Running;
                    active.turn.started_at = active.turn.started_at.or(Some(data.timestamp));
                    active.turn.updated_at = Some(data.timestamp);
                    active.turn.clone()
                };
                Ok(vec![self.mapper.turn_event(turn)])
            }
            "session.next.text.delta" | "session.next.reasoning.delta" => {
                let data: OpenCodeDeltaEventData = decode_event(&event)?;
                let turn = lock(&self.mutable).active_turns.get(&data.session_id).and_then(
                    |active| {
                        (active.assistant_message_id.as_deref()
                            == Some(data.assistant_message_id.as_str()))
                        .then(|| active.turn.clone())
                    },
                );
                let Some(turn) = turn else {
                    return Ok(Vec::new());
                };
                let (item_id, content_suffix, kind) = if event.kind == "session.next.text.delta" {
                    (data.text_id, "text", ConversationContentKind::Text)
                } else {
                    (
                        data.reasoning_id,
                        "summary:0",
                        ConversationContentKind::ReasoningSummary,
                    )
                };
                let native_item_id = item_id.ok_or_else(|| {
                    event_shape_error(&event, "delta event is missing its item identifier")
                })?;
                let item_id = format!("{}:{native_item_id}", data.assistant_message_id);
                let content_id = format!("{item_id}:{content_suffix}");
                Ok(vec![self.mapper.delta_event(
                    &turn,
                    item_id,
                    content_id,
                    kind,
                    data.delta,
                )])
            }
            "session.text.ended" => {
                #[derive(Deserialize)]
                struct TextEnded {
                    #[serde(rename = "sessionID")]
                    session: String,
                    #[serde(rename = "assistantMessageID")]
                    assistant: String,
                    ordinal: u64,
                    text: String,
                }
                let data: TextEnded = decode_event(&event)?;
                let turn = lock(&self.mutable).active_turns.get(&data.session)
                    .filter(|active| active.assistant_message_id.as_deref() == Some(&data.assistant))
                    .map(|active| active.turn.clone());
                let Some(turn) = turn else { return Ok(Vec::new()) };
                let item = self.mapper.finished_text(&turn, &data.assistant, data.ordinal, data.text);
                Ok(vec![ProtocolEvent::EventConversationItemUpserted {
                    jsonrpc: "2.0".into(),
                    params: codepet_provider_sdk::ConversationItemUpsertedEvent {
                        conversation: Some(turn.conversation), item: Some(item), update_id: Some(event.id),
                    },
                }])
            }
            "session.next.step.ended" => {
                let data: OpenCodeStepEndedEventData = decode_event(&event)?;
                let (turn, should_start_waiter, should_finish, epoch) = {
                    let mut mutable = lock(&self.mutable);
                    let Some(active) = mutable.active_turns.get_mut(&data.session_id) else {
                        return Ok(Vec::new());
                    };
                    if active.assistant_message_id.as_deref()
                        != Some(data.assistant_message_id.as_str())
                    {
                        return Ok(Vec::new());
                    }
                    active.assistant_message_id = None;
                    active.turn.updated_at = Some(data.timestamp);
                    active.latest_step_ended_at = Some(data.timestamp);
                    let terminal_step = data.finish != "tool-calls";
                    let should_finish = terminal_step && active.wait_confirmed;
                    let should_start_waiter = terminal_step
                        && !active.wait_started
                        && !should_finish;
                    if should_start_waiter {
                        active.wait_started = true;
                    }
                    (
                        active.turn.clone(),
                        should_start_waiter,
                        should_finish,
                        active.epoch,
                    )
                };
                let turn_resource_id = turn.resource.native_resource_id.clone();
                if should_finish {
                    let events = self.finish_turn(
                        &data.session_id,
                        &turn_resource_id,
                        epoch,
                        TurnStatus::Completed,
                        Some(data.timestamp),
                        None,
                    );
                    return Ok(events);
                } else if should_start_waiter {
                    self.start_completion_waiter(
                        generation.to_string(),
                        data.session_id,
                        turn_resource_id,
                        epoch,
                    )?;
                }
                Ok(vec![self.mapper.turn_event(turn)])
            }
            "session.next.step.failed" => {
                let data: OpenCodeStepFailedEventData = decode_event(&event)?;
                let expected = lock(&self.mutable)
                    .active_turns
                    .get(&data.session_id)
                    .and_then(|active| {
                        (active.assistant_message_id.as_deref()
                            == Some(data.assistant_message_id.as_str()))
                        .then(|| (active.turn.resource.native_resource_id.clone(), active.epoch,
                            active.interrupted.pending.load(Ordering::SeqCst) > 0))
                    });
                let Some((turn_resource_id, epoch, requested_interrupt)) = expected else {
                    return Ok(Vec::new());
                };
                let aborted = requested_interrupt && data.error.get("type").and_then(Value::as_str) == Some("aborted");
                Ok(self.finish_turn(
                    &data.session_id,
                    &turn_resource_id,
                    epoch,
                    if aborted { TurnStatus::Interrupted } else { TurnStatus::Failed },
                    Some(data.timestamp),
                    (!aborted).then(|| OpenCodeProtocolMapper::execution_error(&data.error)),
                ))
            }
            "permission.v2.asked" => {
                let data: OpenCodePermissionAskedEventData = decode_event(&event)?;
                if data
                    .source
                    .as_ref()
                    .is_some_and(|source| source.kind != "tool")
                {
                    return Err(event_shape_error(
                        &event,
                        "permission source type is not the official tool variant",
                    ));
                }
                let turn = {
                    let mut mutable = lock(&self.mutable);
                    if let Some(active) = mutable.active_turns.get_mut(&data.session_id) {
                        active.turn.status = TurnStatus::WaitingApproval;
                        Some(active.turn.clone())
                    } else {
                        None
                    }
                };
                let Some(turn) = turn else {
                    let client = self.ready_session()?.client();
                    client
                        .reply_permission(
                            &data.session_id,
                            &data.id,
                            OpenCodePermissionReply::Reject,
                        )
                        .map_err(OpenCodeProtocolMapper::error)?;
                    eprintln!(
                        "OpenCode Provider rejected unroutable permission request {}",
                        data.id
                    );
                    return Ok(Vec::new());
                };
                let native_approval_id = approval_resource_id(
                    generation,
                    &data.session_id,
                    &data.id,
                );
                let approval = self.mapper.approval(
                    &data,
                    &turn,
                    native_approval_id.clone(),
                );
                lock(&self.mutable).pending_approvals.insert(
                    native_approval_id,
                    PendingApproval {
                        session_generation: generation.to_string(),
                        session_id: data.session_id,
                        request_id: data.id,
                        approval: approval.clone(),
                    },
                );
                Ok(vec![
                    self.mapper.turn_event(turn),
                    self.mapper.approval_requested_event(approval),
                ])
            }
            "permission.v2.replied" => {
                let data: OpenCodePermissionRepliedEventData = decode_event(&event)?;
                let native_approval_id = approval_resource_id(
                    generation,
                    &data.session_id,
                    &data.request_id,
                );
                let pending = lock(&self.mutable)
                    .pending_approvals
                    .remove(&native_approval_id);
                let Some(pending) = pending else {
                    return Ok(Vec::new());
                };
                if pending.session_id != data.session_id {
                    return Err(event_shape_error(
                        &event,
                        "permission reply sessionID does not match the pending request",
                    ));
                }
                let decision = match data.reply.as_str() {
                    "once" | "always" => ApprovalDecision::Approve,
                    "reject" => ApprovalDecision::Deny,
                    _ => return Err(event_shape_error(&event, "unknown permission reply")),
                };
                let (approval, approval_event) = self.mapper.resolve_approval(
                    pending.approval,
                    decision,
                    None,
                );
                let mut events = vec![approval_event];
                let turn = {
                    let mut mutable = lock(&self.mutable);
                    let still_waiting = has_pending_approval(
                        &mutable.pending_approvals,
                        &data.session_id,
                    );
                    mutable.active_turns.get_mut(&data.session_id).map(|active| {
                        if !still_waiting {
                            active.turn.status = TurnStatus::Running;
                        }
                        if approval.resolved_at.is_some() {
                            active.turn.updated_at = approval.resolved_at;
                        }
                        active.turn.clone()
                    })
                };
                if let Some(turn) = turn {
                    events.push(self.mapper.turn_event(turn));
                }
                Ok(events)
            }
            _ => Ok(Vec::new()),
        }
    }

    fn start_completion_waiter(
        self: &Arc<Self>,
        generation: String,
        session_id: String,
        turn_resource_id: String,
        epoch: u64,
    ) -> Result<(), ProtocolError> {
        let client = self.ready_session()?.client();
        let runtime = Arc::downgrade(self);
        thread::spawn(move || {
            let result = client.wait_session(&session_id, || {
                runtime.upgrade().is_some_and(|runtime| {
                    let mutable = lock(&runtime.mutable);
                    mutable.session_generation.as_deref() == Some(generation.as_str())
                        && mutable.active_turns.get(&session_id).is_some_and(|active|
                            active.epoch == epoch && active.turn.resource.native_resource_id == turn_resource_id)
                })
            });
            let Some(runtime) = runtime.upgrade() else {
                return;
            };
            match result {
                Ok(()) => {
                    let completed_at = {
                        let mut mutable = lock(&runtime.mutable);
                        if mutable.session_generation.as_deref() != Some(generation.as_str()) {
                            return;
                        }
                        let Some(active) = mutable.active_turns.get_mut(&session_id) else {
                            return;
                        };
                        if active.epoch != epoch
                            || active.turn.resource.native_resource_id != turn_resource_id
                            || !active.wait_started
                        {
                            return;
                        }
                        if active.assistant_message_id.is_some() {
                            active.wait_confirmed = true;
                            return;
                        }
                        active.latest_step_ended_at
                    };
                    let events = runtime.finish_turn(
                        &session_id,
                        &turn_resource_id,
                        epoch,
                        TurnStatus::Completed,
                        completed_at,
                        None,
                    );
                    for event in events {
                        if let Err(error) = runtime.events.publish(event) {
                            runtime.fail_from_event_forwarder(&generation, error);
                            return;
                        }
                    }
                }
                Err(error) => {
                    let current = {
                        let mutable = lock(&runtime.mutable);
                        mutable.session_generation.as_deref() == Some(generation.as_str())
                            && mutable.active_turns.get(&session_id).is_some_and(|active| {
                                active.epoch == epoch
                                    && active.turn.resource.native_resource_id == turn_resource_id
                            })
                    };
                    if current {
                        runtime.fail_from_event_forwarder(
                            &generation,
                            OpenCodeProtocolMapper::error(error),
                        );
                    }
                }
            }
        });
        Ok(())
    }

    pub(super) fn finish_turn(
        &self,
        session_id: &str,
        expected_turn_resource_id: &str,
        expected_epoch: u64,
        status: TurnStatus,
        completed_at: Option<u64>,
        error: Option<ProtocolError>,
    ) -> Vec<ProtocolEvent> {
        let (turn, approvals) = {
            let mut mutable = lock(&self.mutable);
            if mutable.active_turns.get(session_id).is_none_or(|active| {
                active.epoch != expected_epoch
                    || active.turn.resource.native_resource_id != expected_turn_resource_id
            }) {
                return Vec::new();
            }
            let turn = mutable.active_turns.remove(session_id).map(|active| {
                let mut turn = active.turn;
                turn.status = status;
                turn.display_summary = error.as_ref().map(|error| error.message.clone());
                turn.error = error;
                if completed_at.is_some() {
                    turn.updated_at = completed_at;
                }
                turn.completed_at = completed_at;
                if turn.status == TurnStatus::Interrupted {
                    let _ = active.interrupted.completed.set(turn.clone());
                }
                turn
            });
            let mut approvals = Vec::new();
            mutable.pending_approvals.retain(|_, pending| {
                if pending.session_id == session_id {
                    approvals.push(pending.approval.clone());
                    false
                } else {
                    true
                }
            });
            (turn, approvals)
        };
        let mut events = turn
            .into_iter()
            .map(|turn| self.mapper.turn_event(turn))
            .collect::<Vec<_>>();
        events.extend(approvals.into_iter().map(|approval| {
            self.mapper.expire_approval(approval, completed_at).1
        }));
        events
    }
}
