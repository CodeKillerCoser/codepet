//! Ordered Provider events and process-state publication.
use super::*;

impl PluginManager {
    pub(super) async fn set_plugin_state(
        &self,
        plugin_id: &str,
        state: PluginRuntimeState,
        diagnostic: Option<HostError>,
    ) -> HostResult<()> {
        let update = {
            let mut plugins = self.inner.plugins.write().await;
            let entry = plugins
                .get_mut(plugin_id)
                .ok_or_else(|| unknown_plugin(plugin_id))?;
            let previous_state = entry.state;
            entry.state = state;
            entry.diagnostic = diagnostic;
            HostUpdate::PluginStateChanged {
                snapshot: entry.snapshot(),
                previous_state,
            }
        };
        self.send_update(update).await
    }

    pub(super) async fn publish_state(
        &self,
        plugin_id: &str,
        previous_state: PluginRuntimeState,
    ) -> HostResult<()> {
        let snapshot = self.snapshot(plugin_id).await?;
        self.send_update(HostUpdate::PluginStateChanged {
            snapshot,
            previous_state,
        })
        .await
    }

    pub(super) async fn send_update(&self, update: HostUpdate) -> HostResult<()> {
        diagnostics::record_update(&update);
        if matches!(
            &update,
            HostUpdate::PluginStateChanged { .. } | HostUpdate::InstanceChanged { .. }
        ) {
            self.inner
                .status_changes
                .send_modify(|version| *version = version.wrapping_add(1));
        }
        let plugin_id = match &update {
            HostUpdate::ProviderEvent { plugin_id, .. } => plugin_id,
            HostUpdate::InstanceChanged { snapshot, .. }
            | HostUpdate::PluginStateChanged { snapshot, .. } => &snapshot.catalog.plugin_id,
        }
        .clone();
        let permit = self.inner.update_slots.reserve(&plugin_id).await?;
        self.inner
            .updates
            .send(AdmittedUpdate {
                plugin_id,
                update,
                permit,
            })
            .await
            .map_err(|_| update_channel_error())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_process_tasks(
        &self,
        plugin_id: String,
        generation: u64,
        process_identity: usize,
        process: std::sync::Weak<PluginProcess>,
        mut inbound: mpsc::Receiver<crate::providers::process::ProviderInboundMessage>,
        mut exit: tokio::sync::watch::Receiver<Option<PluginProcessExit>>,
        diagnostics: Arc<StdMutex<VecDeque<StderrDiagnostic>>>,
    ) {
        let manager = Arc::downgrade(&self.inner);
        let event_plugin_id = plugin_id.clone();
        let reverse_requests = Arc::new(tokio::sync::Semaphore::new(16));
        tokio::spawn(async move {
            while let Some(inbound) = inbound.recv().await {
                let crate::providers::process::ProviderInboundMessage {
                    message,
                    permit,
                    reply,
                } = inbound;
                if let Some(reply) = reply {
                    let Some(inner) = manager.upgrade() else {
                        return;
                    };
                    let manager = PluginManager { inner };
                    let plugin = event_plugin_id.clone();
                    if let ProviderWireMessage::Request(request) = message {
                        match request {
                            codepet_provider_sdk::JsonRpcInboundRequest::Typed(request) => {
                                if let Ok(slot) = reverse_requests.clone().try_acquire_owned() {
                                    tokio::spawn(async move {
                                        let response = manager
                                            .notice_request(
                                                &plugin,
                                                generation,
                                                process_identity,
                                                request,
                                            )
                                            .await;
                                        let _ = reply.send(response);
                                        drop((slot, permit));
                                    });
                                } else {
                                    let _ = reply.send(notices::rpc_error(
                                        Some(request.id().clone()),
                                        -32000,
                                        "Provider request concurrency limit reached",
                                    ));
                                }
                            }
                            codepet_provider_sdk::JsonRpcInboundRequest::Rejected(rejection) => {
                                let _ = reply.send(codepet_provider_sdk::JsonRpcResponse {
                                    jsonrpc: "2.0".into(),
                                    id: Some(rejection.id),
                                    response: codepet_provider_sdk::JsonRpcResponsePayload::Error {
                                        error: rejection.error,
                                    },
                                });
                            }
                        }
                    }
                    continue;
                }
                let ProviderWireMessage::Event(event) = message else {
                    continue;
                };
                let Some(manager) = manager.upgrade() else {
                    return;
                };
                let manager = PluginManager { inner: manager };
                if !manager
                    .is_current_process(&event_plugin_id, generation, process_identity)
                    .await
                {
                    return;
                }
                if let Err(error) = manager
                    .accept_provider_event(&event_plugin_id, generation, event, permit)
                    .await
                {
                    let _ = manager
                        .set_plugin_state(
                            &event_plugin_id,
                            PluginRuntimeState::Crashed,
                            Some(error.clone()),
                        )
                        .await;
                    if let Some(process) = process.upgrade() {
                        let _ = process
                            .force_kill(format!("invalid Provider event: {}", error.message))
                            .await;
                    }
                    return;
                }
            }
        });

        let manager = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            loop {
                if exit.changed().await.is_err() {
                    return;
                }
                let Some(process_exit) = exit.borrow().clone() else {
                    continue;
                };
                let Some(manager) = manager.upgrade() else {
                    return;
                };
                let manager = PluginManager { inner: manager };
                let stderr_diagnostics = diagnostics
                    .lock()
                    .map(|diagnostics| diagnostics.iter().cloned().collect())
                    .unwrap_or_default();
                let update = {
                    let mut plugins = manager.inner.plugins.write().await;
                    let Some(entry) = plugins.get_mut(&plugin_id) else {
                        return;
                    };
                    if entry.generation != generation {
                        return;
                    }
                    let previous_state = entry.state;
                    entry.process_exit = Some(process_exit.clone());
                    entry.process = None;
                    entry.stderr_diagnostics = stderr_diagnostics;
                    if entry.state == PluginRuntimeState::Stopped {
                        None
                    } else if entry.state == PluginRuntimeState::Crashed {
                        None
                    } else {
                        entry.state = PluginRuntimeState::Crashed;
                        entry.diagnostic = Some(
                            HostError::new(
                                "provider_process_crashed",
                                process_exit.reason.clone().unwrap_or_else(|| {
                                    "Provider process exited unexpectedly".to_string()
                                }),
                            )
                            .retryable(true),
                        );
                        Some(HostUpdate::PluginStateChanged {
                            snapshot: entry.snapshot(),
                            previous_state,
                        })
                    }
                };
                if let Some(update) = update {
                    if let Err(error) = manager.send_update(update).await {
                        eprintln!("Provider Host failed to publish process exit: {error}");
                    }
                }
                return;
            }
        });
    }

    pub(super) async fn is_current_process(
        &self,
        plugin_id: &str,
        generation: u64,
        process_identity: usize,
    ) -> bool {
        let plugins = self.inner.plugins.read().await;
        plugins.get(plugin_id).is_some_and(|entry| {
            entry.generation == generation
                && entry.state == PluginRuntimeState::Ready
                && entry
                    .process
                    .as_ref()
                    .is_some_and(|current| Arc::as_ptr(current) as usize == process_identity)
        })
    }
}

#[derive(Default)]
pub(super) struct UpdateSlots(StdMutex<BTreeMap<String, std::sync::Weak<tokio::sync::Semaphore>>>);

impl UpdateSlots {
    async fn reserve(&self, plugin_id: &str) -> HostResult<tokio::sync::OwnedSemaphorePermit> {
        let slots = {
            let mut map = self.0.lock().map_err(|_| update_channel_error())?;
            map.retain(|_, weak| weak.strong_count() != 0);
            let weak = map.entry(plugin_id.to_owned()).or_default();
            weak.upgrade().unwrap_or_else(|| {
                let slots = Arc::new(tokio::sync::Semaphore::new(UPDATE_CAPACITY));
                *weak = Arc::downgrade(&slots);
                slots
            })
        };
        let start = std::time::Instant::now();
        let permit = slots
            .acquire_owned()
            .await
            .map_err(|_| update_channel_error())?;
        if start.elapsed() >= Duration::from_millis(250) {
            crate::provider_diagnostics::emit(
                "gateway.update_admission_delayed",
                serde_json::json!({
                    "pluginId": plugin_id, "capacity": UPDATE_CAPACITY, "waitMs": start.elapsed().as_millis(),
                }),
            );
        }
        Ok(permit)
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    #[tokio::test]
    async fn saturated_provider_waits_without_blocking_another_plugin_or_dropping_its_update() {
        let slots = UpdateSlots::default();
        let mut held = Vec::new();
        for _ in 0..UPDATE_CAPACITY {
            held.push(slots.reserve("slow").await.unwrap());
        }
        let waiting = slots.reserve("slow");
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut waiting)
                .await
                .is_err()
        );
        let _healthy = tokio::time::timeout(Duration::from_secs(1), slots.reserve("healthy"))
            .await
            .unwrap()
            .unwrap();
        held.pop();
        assert!(tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .is_ok());
    }
}
