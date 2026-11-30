//! Plugin process startup, explicit restart and shutdown.
use super::*;

impl PluginManager {
    pub async fn restart_plugin(&self, plugin_id: &str) -> HostResult<()> {
        self.record_lifecycle_request(plugin_id, "explicit_restart")
            .await;
        let operation = self.plugin_operation(plugin_id)?;
        let _operation = operation.lock().await;
        self.restart_plugin_locked(plugin_id).await
    }

    pub(super) async fn restart_plugin_locked(&self, plugin_id: &str) -> HostResult<()> {
        let stop_error = self.stop_plugin(plugin_id).await.err();
        if let Some(error) = stop_error.as_ref() {
            let terminated = self
                .inner
                .plugins
                .read()
                .await
                .get(plugin_id)
                .is_some_and(|entry| entry.process.is_none());
            if !terminated {
                return Err(error.clone());
            }
            eprintln!(
                "Provider {plugin_id} graceful stop failed before restart; the old process was force-terminated: {error}"
            );
        }
        if let Err(error) = self.start_plugin(plugin_id).await {
            return Err(with_restart_stop_diagnostic(error, stop_error.as_ref()));
        }
        self.start_manifest_instances(plugin_id)
            .await
            .map_err(|error| with_restart_stop_diagnostic(error, stop_error.as_ref()))
    }

    pub(super) fn plugin_operation(&self, plugin_id: &str) -> HostResult<Arc<Mutex<()>>> {
        self.inner
            .plugin_operations
            .lock()
            .map_err(|_| update_channel_error())?
            .get(plugin_id)
            .cloned()
            .ok_or_else(|| unknown_plugin(plugin_id))
    }

    pub(super) async fn start_manifest_instances(&self, plugin_id: &str) -> HostResult<()> {
        let mut first_error = None;
        for record in self
            .inner
            .instances
            .list_for_plugin(plugin_id)?
            .into_iter()
            .filter(|record| record.enabled)
        {
            // Process startup is an explicit Host operation, never a heartbeat side effect.
            let result = self.recover_instance_record(&record).await;
            if first_error.is_none() {
                first_error = result
                    .err()
                    .filter(|error| error.code != "runtime_scanning");
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub async fn start_plugin(&self, plugin_id: &str) -> HostResult<()> {
        let provider_directories = self.provider_directories(plugin_id)?;
        let preparation = {
            let mut plugins = self.inner.plugins.write().await;
            if self.inner.shutting_down.load(Ordering::SeqCst) {
                return Err(HostError::new(
                    "provider_manager_shutting_down",
                    "Provider Manager is shutting down",
                )
                .retryable(true));
            }
            let entry = plugins
                .get_mut(plugin_id)
                .ok_or_else(|| unknown_plugin(plugin_id))?;
            if !entry.catalog.enabled {
                return Err(HostError::new(
                    "provider_plugin_disabled",
                    format!("Provider plugin is disabled: {plugin_id}"),
                ));
            }
            if entry.state == PluginRuntimeState::Ready && entry.process.is_some() {
                return Ok(());
            }
            if entry.process.is_some() {
                return Err(HostError::new(
                    "provider_plugin_starting",
                    format!("Provider plugin already has a live process: {plugin_id}"),
                )
                .retryable(true));
            }
            let previous_state = entry.state;
            entry.generation = entry.generation.saturating_add(1);
            entry.runtime_inventory = None;
            entry.runtime_inventory_diagnostic = None;
            entry.runtime_inventory_revision = entry.runtime_inventory_revision.wrapping_add(1);
            entry.state = PluginRuntimeState::Starting;
            entry.connection_status = codepet_provider_sdk::ConnectionStatus::Connecting;
            entry.diagnostic = None;
            entry.process_exit = None;
            entry.stderr_diagnostics.clear();
            for instance in entry.instances.values_mut() {
                instance.instance = None;
            }
            let mut descriptor = entry.catalog.clone();
            if let Some(dirs) = &provider_directories {
                descriptor
                    .env
                    .insert("CODEPET_PROVIDER_LOG_DIRECTORY".into(), dirs.logs.clone());
            }
            if let Some(path) = self
                .inner
                .conversation_state_path
                .lock()
                .map_err(|_| {
                    HostError::new(
                        "conversation_state_unavailable",
                        "Shared state configuration lock is poisoned",
                    )
                })?
                .as_ref()
            {
                let path = path.to_str().ok_or_else(|| {
                    HostError::new(
                        "conversation_state_unavailable",
                        "Shared state path must be UTF-8",
                    )
                })?;
                descriptor.env.insert(
                    "CODEPET_CONVERSATION_STATE_DATABASE".into(),
                    path.to_owned(),
                );
            }
            descriptor.env.insert(
                "CODEPET_APP_STATE_DATABASE".into(),
                self.inner
                    .instances
                    .database_path()
                    .to_string_lossy()
                    .into_owned(),
            );
            if provider_directories.is_some() {
                descriptor.env.insert(
                    "CODEPET_CONVERSATION_STATE_DATABASE".into(),
                    self.inner
                        .instances
                        .database_path()
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            match PluginProcess::spawn(&descriptor, self.inner.config.process.clone()) {
                Ok(process) => {
                    let process = Arc::new(process);
                    crate::provider_diagnostics::emit(
                        "plugin.process_bound",
                        serde_json::json!({
                        "pluginId":plugin_id,"generation":entry.generation,"pid":process.process_id()}),
                    );
                    entry.process = Some(process.clone());
                    Ok((
                        descriptor,
                        entry.generation,
                        process,
                        HostUpdate::PluginStateChanged {
                            snapshot: entry.snapshot(),
                            previous_state,
                        },
                    ))
                }
                Err(error) => {
                    entry.state = PluginRuntimeState::Crashed;
                    entry.diagnostic = Some(error.clone());
                    Err((
                        error,
                        HostUpdate::PluginStateChanged {
                            snapshot: entry.snapshot(),
                            previous_state,
                        },
                    ))
                }
            }
        };
        let (descriptor, generation, process, starting_update) = match preparation {
            Ok(prepared) => prepared,
            Err((error, update)) => {
                if let Err(publish_error) = self.send_update(update).await {
                    eprintln!("Provider Host failed to publish spawn failure: {publish_error}");
                }
                return Err(error);
            }
        };
        if let Err(error) = self.send_update(starting_update).await {
            self.fail_started_process(plugin_id, generation, process, error.clone())
                .await;
            return Err(error);
        }

        let initialization = process
            .client()
            .provider_initialize(ProviderInitializeRequest {
                directories: provider_directories,
                host_client_id: self.inner.config.host_client_id.clone(),
                host_device_id: self.inner.device.identity().device_id.clone(),
                host_version: self.inner.config.host_version.clone(),
                protocol: self.inner.config.protocol.clone(),
            })
            .await
            .map_err(HostError::from)
            .and_then(|response| {
                validate_negotiated_descriptor(
                    &descriptor,
                    &self.inner.config.protocol,
                    &response.protocol,
                    &response.plugin,
                )?;
                Ok(response.plugin)
            });
        let initialized_descriptor = match initialization {
            Ok(descriptor) => descriptor,
            Err(error) => {
                self.fail_started_process(plugin_id, generation, process, error.clone())
                    .await;
                return Err(error);
            }
        };
        if !self
            .startup_is_current(plugin_id, generation, &process)
            .await
        {
            let error = start_cancelled();
            self.fail_started_process(plugin_id, generation, process, error.clone())
                .await;
            return Err(error);
        }
        let described = process
            .client()
            .provider_describe(ProviderDescribeRequest {})
            .await
            .map_err(HostError::from)
            .and_then(|response| {
                validate_describe_descriptor(&initialized_descriptor, &response.plugin)?;
                Ok(response.plugin)
            });
        let reported = match described {
            Ok(reported) => reported,
            Err(error) => {
                self.fail_started_process(plugin_id, generation, process, error.clone())
                    .await;
                return Err(error);
            }
        };
        let inbound = match process.take_inbound().await {
            Ok(inbound) => inbound,
            Err(error) => {
                self.fail_started_process(plugin_id, generation, process, error.clone())
                    .await;
                return Err(error);
            }
        };
        let exit = process.exit_receiver();
        let diagnostics = process.diagnostics_handle();
        let process_identity = Arc::as_ptr(&process) as usize;

        let previous_state = {
            let mut plugins = self.inner.plugins.write().await;
            let entry = plugins
                .get_mut(plugin_id)
                .ok_or_else(|| unknown_plugin(plugin_id))?;
            if self.inner.shutting_down.load(Ordering::SeqCst)
                || entry.generation != generation
                || !entry
                    .process
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &process))
            {
                drop(plugins);
                let error = start_cancelled();
                self.fail_started_process(plugin_id, generation, process, error.clone())
                    .await;
                return Err(error);
            }
            let previous_state = entry.state;
            entry.reported = Some(reported);
            entry.process = Some(process.clone());
            entry.state = PluginRuntimeState::Ready;
            entry.runtime_inventory = None;
            entry.diagnostic = None;
            previous_state
        };
        if let Err(error) = self.publish_state(plugin_id, previous_state).await {
            self.fail_started_process(plugin_id, generation, process, error.clone())
                .await;
            return Err(error);
        }
        self.spawn_process_tasks(
            plugin_id.to_string(),
            generation,
            process_identity,
            Arc::downgrade(&process),
            inbound,
            exit,
            diagnostics,
        );
        self.spawn_release_control(plugin_id.to_string(), generation, Arc::downgrade(&process));
        if self.inner.heartbeat_enabled.load(Ordering::SeqCst) {
            self.spawn_heartbeat(plugin_id.to_string(), generation, Arc::downgrade(&process));
        }
        Ok(())
    }

    pub async fn stop_plugin(&self, plugin_id: &str) -> HostResult<()> {
        self.record_lifecycle_request(plugin_id, "stop_plugin")
            .await;
        let (process, previous_state) = {
            let mut plugins = self.inner.plugins.write().await;
            let entry = plugins
                .get_mut(plugin_id)
                .ok_or_else(|| unknown_plugin(plugin_id))?;
            if entry.state == PluginRuntimeState::Stopped && entry.process.is_none() {
                return Ok(());
            }
            let previous_state = entry.state;
            entry.generation = entry.generation.saturating_add(1);
            entry.state = PluginRuntimeState::Stopped;
            (entry.process.clone(), previous_state)
        };
        self.publish_state(plugin_id, previous_state).await?;
        if let Some(process) = process {
            let outcome = process.shutdown().await;
            let stderr_diagnostics = process.stderr_diagnostics();
            match outcome {
                Ok(exit) => {
                    let mut plugins = self.inner.plugins.write().await;
                    if let Some(entry) = plugins.get_mut(plugin_id) {
                        entry.process = None;
                        entry.process_exit = Some(exit);
                        entry.stderr_diagnostics = stderr_diagnostics;
                    }
                }
                Err(error) => {
                    let forced = process
                        .force_kill("Provider graceful shutdown failed")
                        .await;
                    let mut plugins = self.inner.plugins.write().await;
                    if let Some(entry) = plugins.get_mut(plugin_id) {
                        if let Ok(exit) = forced.as_ref() {
                            if entry
                                .process
                                .as_ref()
                                .is_some_and(|current| Arc::ptr_eq(current, &process))
                            {
                                entry.process = None;
                            }
                            entry.process_exit = Some(exit.clone());
                        }
                        entry.stderr_diagnostics = stderr_diagnostics;
                    }
                    drop(plugins);
                    let diagnostic = match forced {
                        Ok(_) => error.clone(),
                        Err(kill_error) => HostError::new(
                            "provider_force_kill_failed",
                            "Provider graceful shutdown and forced termination both failed",
                        )
                        .retryable(true)
                        .with_detail("gracefulStopCode", error.code.clone())
                        .with_detail("gracefulStopMessage", error.message.clone())
                        .with_detail("forceKillCode", kill_error.code.clone())
                        .with_detail("forceKillMessage", kill_error.message.clone()),
                    };
                    self.set_plugin_state(
                        plugin_id,
                        PluginRuntimeState::Crashed,
                        Some(diagnostic.clone()),
                    )
                    .await?;
                    return Err(diagnostic);
                }
            }
        }
        Ok(())
    }

    pub async fn shutdown(&self) -> Vec<(String, HostResult<()>)> {
        let plugin_ids = {
            let plugins = self.inner.plugins.write().await;
            self.inner.shutting_down.store(true, Ordering::SeqCst);
            plugins.keys().cloned().collect::<Vec<_>>()
        };
        futures_util::future::join_all(plugin_ids.into_iter().map(|plugin_id| async move {
            self.record_lifecycle_request(&plugin_id, "host_shutdown")
                .await;
            let outcome = self.stop_plugin(&plugin_id).await;
            (plugin_id, outcome)
        }))
        .await
    }

    pub async fn force_kill_all(
        &self,
        reason: &str,
    ) -> Vec<(String, HostResult<PluginProcessExit>)> {
        let processes = {
            let mut plugins = self.inner.plugins.write().await;
            self.inner.shutting_down.store(true, Ordering::SeqCst);
            plugins
                .iter_mut()
                .filter_map(|(plugin_id, entry)| {
                    entry.process.clone().map(|process| {
                        let previous_state = entry.state;
                        entry.generation = entry.generation.saturating_add(1);
                        entry.state = PluginRuntimeState::Stopped;
                        let update = (previous_state != PluginRuntimeState::Stopped).then(|| {
                            HostUpdate::PluginStateChanged {
                                snapshot: entry.snapshot(),
                                previous_state,
                            }
                        });
                        (plugin_id.clone(), process, update)
                    })
                })
                .collect::<Vec<_>>()
        };
        let mut outcomes = Vec::new();
        for (plugin_id, process, update) in processes {
            if let Some(update) = update {
                if let Err(error) = self.send_update(update).await {
                    eprintln!("Provider Host failed to publish forced stop: {error}");
                }
            }
            self.record_lifecycle_request(&plugin_id, "force_kill_all")
                .await;
            let outcome = process.force_kill(format!("{reason}: {plugin_id}")).await;
            let stderr_diagnostics = process.stderr_diagnostics();
            let mut plugins = self.inner.plugins.write().await;
            if let Some(entry) = plugins.get_mut(&plugin_id) {
                if entry
                    .process
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &process))
                {
                    entry.process = None;
                }
                entry.stderr_diagnostics = stderr_diagnostics;
                match &outcome {
                    Ok(exit) => entry.process_exit = Some(exit.clone()),
                    Err(error) => {
                        entry.state = PluginRuntimeState::Crashed;
                        entry.diagnostic = Some(error.clone());
                    }
                }
            }
            outcomes.push((plugin_id, outcome));
        }
        outcomes
    }
}
